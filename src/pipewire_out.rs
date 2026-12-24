use std::cell::Cell;
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use pw::spa::pod::Pod;
use pw::stream::{StreamFlags, StreamState};
use ringbuf::traits::{Consumer, Observer};
use ringbuf::HeapCons;
use tracing::{debug, error, info, trace, warn};

use crate::opus::{CHANNELS, SAMPLE_RATE};
use crate::rate_match::RateMatchController;

const RATE_CONTROL_INTERVAL: Duration = Duration::from_millis(100);
const RATE_UPDATE_EPSILON: f64 = 0.5e-6; // 0.5 ppm threshold before issuing set_control

/// Lock-free telemetry shared between the PipeWire RT callback and the logging thread.
#[derive(Debug, Default)]
pub struct AudioMetrics {
    pub underruns: AtomicU64,
    pub ringbuf_frames: AtomicUsize,
    rate_ppm_bits: AtomicU64,
}

impl AudioMetrics {
    pub fn new() -> Self {
        Self {
            underruns: AtomicU64::new(0),
            ringbuf_frames: AtomicUsize::new(0),
            rate_ppm_bits: AtomicU64::new(0.0_f64.to_bits()),
        }
    }

    pub fn set_rate_ppm(&self, ppm: f64) {
        self.rate_ppm_bits.store(ppm.to_bits(), Ordering::Relaxed);
    }

    pub fn rate_ppm(&self) -> f64 {
        f64::from_bits(self.rate_ppm_bits.load(Ordering::Relaxed))
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn ringbuf_frames(&self) -> usize {
        self.ringbuf_frames.load(Ordering::Relaxed)
    }
}

enum PwCommand {
    Stop,
}

/// Owns a running PipeWire playback stream thread.
/// Created only while RTP audio is actively flowing, and dropped/stopped when RTP idles
/// or the ECP-2 session disconnects so the DAC can suspend.
pub struct PipeWireOutput {
    tx: pw::channel::Sender<PwCommand>,
    thread: Option<JoinHandle<()>>,
}

struct RtState {
    consumer: HeapCons<f32>,
    pi: RateMatchController,
    metrics: Arc<AudioMetrics>,
    io_rate_match: *mut spa::sys::spa_io_rate_match,
    target_frames: usize,
    started: bool,
}

impl PipeWireOutput {
    pub fn start(
        consumer: HeapCons<f32>,
        target_frames: usize,
        target_object: Option<String>,
        metrics: Arc<AudioMetrics>,
    ) -> Result<Self, String> {
        pw::init();

        let (tx, rx) = pw::channel::channel::<PwCommand>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let thread = thread::Builder::new()
            .name("roku-audio-pw".into())
            .spawn(move || {
                run_pw_loop(consumer, target_frames, target_object, metrics, rx, ready_tx);
            })
            .map_err(|e| format!("failed to spawn PipeWire thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err("PipeWire thread exited before initializing stream".into())
            }
        }
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = self.tx.send(PwCommand::Stop);
            let _ = handle.join();
        }
    }
}

impl Drop for PipeWireOutput {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run_pw_loop(
    consumer: HeapCons<f32>,
    target_frames: usize,
    target_object: Option<String>,
    metrics: Arc<AudioMetrics>,
    rx: pw::channel::Receiver<PwCommand>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) {
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire MainLoopRc::new failed: {e}")));
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire ContextRc::new failed: {e}")));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(core) => core,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire core connect failed: {e}")));
            return;
        }
    };

    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::APP_NAME => "roku-audio",
        *pw::keys::NODE_NAME => "roku-audio",
        *pw::keys::AUDIO_RATE => "48000",
        *pw::keys::AUDIO_CHANNELS => "2",
    };
    if let Some(ref target) = target_object {
        props.insert(*pw::keys::TARGET_OBJECT, target.as_str());
    }

    let stream = match pw::stream::StreamRc::new(core, "roku-audio", props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire StreamRc::new failed: {e}")));
            return;
        }
    };

    let rt_state = RtState {
        consumer,
        pi: RateMatchController::new(target_frames),
        metrics: Arc::clone(&metrics),
        io_rate_match: ptr::null_mut(),
        target_frames,
        started: false,
    };

    let _listener = match stream
        .add_local_listener_with_user_data(rt_state)
        .state_changed(|_stream, _data, old, new| {
            debug!("PipeWire stream state: {old:?} -> {new:?}");
            if let StreamState::Error(ref msg) = new {
                error!("PipeWire stream entered error state: {msg}");
            }
        })
        .io_changed(|_stream, data, id, area, size| {
            if id == spa::sys::SPA_IO_RateMatch {
                if !area.is_null() && (size as usize) >= mem::size_of::<spa::sys::spa_io_rate_match>() {
                    data.io_rate_match = area.cast::<spa::sys::spa_io_rate_match>();
                    debug!("PipeWire SPA_IO_RateMatch area attached");
                } else {
                    data.io_rate_match = ptr::null_mut();
                }
            }
        })
        .process(|stream, data| {
            // --- STRICTLY REAL-TIME SAFE CALLBACK ---
            // No heap allocations, no mutexes, no blocking syscalls, no logging.
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };

            let requested = buffer.requested() as usize;
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }

            let stride = mem::size_of::<f32>() * CHANNELS;
            let d = &mut datas[0];
            let Some(slice) = d.data() else {
                return;
            };

            let max_frames = slice.len() / stride;
            if max_frames == 0 {
                return;
            }

            let rate_match_size = if !data.io_rate_match.is_null() {
                unsafe { (*data.io_rate_match).size as usize }
            } else {
                0
            };

            let target_n_frames = if requested > 0 {
                requested.min(max_frames)
            } else if rate_match_size > 0 {
                rate_match_size.min(max_frames)
            } else {
                max_frames
            };

            // On the very first RT cycle, discard any excess audio that accumulated while
            // PipeWire was transitioning Connecting -> Streaming so latency starts at
            // target_frames instead of overshooting and winding up the PI controller.
            if !data.started {
                data.started = true;
                let avail_frames = data.consumer.occupied_len() / CHANNELS;
                let desired_start = data.target_frames.saturating_add(target_n_frames);
                if avail_frames > desired_start {
                    data.consumer.skip((avail_frames - desired_start) * CHANNELS);
                }
            }

            let total_samples = target_n_frames * CHANNELS;
            let mut copied_samples = 0usize;
            let mut scratch = [0.0_f32; 512];

            while copied_samples < total_samples {
                let chunk_len = (total_samples - copied_samples).min(scratch.len());
                let popped = data.consumer.pop_slice(&mut scratch[..chunk_len]);
                if popped == 0 {
                    break;
                }
                for (i, &sample) in scratch[..popped].iter().enumerate() {
                    let byte_off = (copied_samples + i) * mem::size_of::<f32>();
                    slice[byte_off..byte_off + 4].copy_from_slice(&sample.to_ne_bytes());
                }
                copied_samples += popped;
            }

            if copied_samples < total_samples {
                let silence_start = copied_samples * mem::size_of::<f32>();
                let silence_end = total_samples * mem::size_of::<f32>();
                slice[silence_start..silence_end].fill(0);
                data.metrics.underruns.fetch_add(1, Ordering::Relaxed);
            }

            let chunk = d.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (target_n_frames * stride) as u32;

            // Update PI rate-matching controller based on remaining ring buffer fill level.
            let fill_frames = data.consumer.occupied_len() / CHANNELS;
            data.metrics
                .ringbuf_frames
                .store(fill_frames, Ordering::Relaxed);
            let _rate = data.pi.update(fill_frames, target_n_frames);
            data.metrics.set_rate_ppm(data.pi.current_ppm());
        })
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("PipeWire stream listener register failed: {e}")));
            return;
        }
    };

    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    audio_info.set_rate(SAMPLE_RATE);
    audio_info.set_channels(CHANNELS as u32);
    let mut position = [0u32; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    audio_info.set_position(position);

    let pod_bytes: Vec<u8> = match spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: audio_info.into(),
        }),
    ) {
        Ok((cursor, _)) => cursor.into_inner(),
        Err(e) => {
            let _ = ready_tx.send(Err(format!("failed to serialize SPA AudioInfoRaw: {e:?}")));
            return;
        }
    };

    let pod = match Pod::from_bytes(&pod_bytes) {
        Some(p) => p,
        None => {
            let _ = ready_tx.send(Err("invalid serialized SPA pod".into()));
            return;
        }
    };
    let mut params = [pod];

    if let Err(e) = stream.connect(
        spa::utils::Direction::Output,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("PipeWire stream.connect failed: {e}")));
        return;
    }

    // Apply PI rate-match updates via SPA_PROP_rate on the non-RT PipeWire main loop thread.
    let last_applied_rate = Cell::new(1.0_f64);
    let logged_rate_ok = Cell::new(false);
    let stream_for_timer = stream.clone();
    let metrics_for_timer = Arc::clone(&metrics);
    let rate_timer = mainloop.loop_().add_timer(move |_| {
        if stream_for_timer.state() != StreamState::Streaming {
            return;
        }
        let target_rate = 1.0 + metrics_for_timer.rate_ppm() * 1e-6;
        if (target_rate - last_applied_rate.get()).abs() >= RATE_UPDATE_EPSILON {
            let val = target_rate as f32;
            match stream_for_timer.set_control(spa::sys::SPA_PROP_rate, &[val]) {
                Ok(()) => {
                    last_applied_rate.set(target_rate);
                    if !logged_rate_ok.replace(true) {
                        debug!(
                            "PipeWire SPA_PROP_rate control active (initial rate={target_rate:.7}, {:+.1} ppm)",
                            metrics_for_timer.rate_ppm()
                        );
                    } else {
                        trace!(
                            "Applied PipeWire SPA_PROP_rate={target_rate:.7} ({:+.1} ppm)",
                            metrics_for_timer.rate_ppm()
                        );
                    }
                }
                Err(e) => {
                    debug!("SPA_PROP_rate set_control error: {e}");
                }
            }
        }
    });
    if let Err(e) = rate_timer
        .update_timer(Some(RATE_CONTROL_INTERVAL), Some(RATE_CONTROL_INTERVAL))
        .into_result()
    {
        warn!("Failed to arm PipeWire rate-match timer: {e}");
    }

    let mainloop_for_rx = mainloop.clone();
    let stream_for_rx = stream.clone();
    let _rx_guard = rx.attach(mainloop.loop_(), move |cmd| match cmd {
        PwCommand::Stop => {
            let _ = stream_for_rx.disconnect();
            mainloop_for_rx.quit();
        }
    });

    info!(
        "PipeWire stream 'roku-audio' started (48 kHz F32LE stereo, target={})",
        target_object.as_deref().unwrap_or("<default>")
    );
    let _ = ready_tx.send(Ok(()));

    mainloop.run();
    info!("PipeWire stream 'roku-audio' stopped (DAC can suspend)");
}
