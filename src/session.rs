use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ringbuf::traits::{Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use tracing::{debug, error, info, warn};

use crate::jitter::{JitterBuffer, PopAction};
use crate::opus::{
    frame_duration_from_samples, OpusDecoder, CHANNELS, DEFAULT_FRAME_SAMPLES, MAX_FRAME_PCM_LEN,
    SAMPLE_RATE,
};
use crate::pipewire_out::{AudioMetrics, PipeWireOutput};
use crate::rtp::{
    encode_bye, parse_rtp_packet, RtcpHandshake, OPUS_PAYLOAD_TYPE, ROKU_RTCP_PORT, RTCP_RECV_PORT,
    RTP_PORT,
};

const UDP_POLL_TIMEOUT: Duration = Duration::from_millis(5);
const DEFAULT_RTP_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_RTP_STALL_RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_HANDSHAKE_START_DELAY: Duration = Duration::from_secs(1);
const DEBUG_STATS_INTERVAL: Duration = Duration::from_secs(2);
const BYE_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

pub struct SessionConfig {
    pub roku_ip: IpAddr,
    pub rtp_port: u16,
    pub rtcp_recv_port: u16,
    pub roku_rtcp_port: u16,
    pub sync_delay_ms: u32,
    pub jitter_ms: u32,
    pub target_object: Option<String>,
    pub debug_stats: bool,
    pub rtp_idle_timeout: Duration,
    /// If RTP remains silent for this long after tearing down PipeWire while the ECP-2 WebSocket
    /// stays open, request an ECP-2 reconnect to re-negotiate `set-audio-output`.
    pub rtp_stall_reconnect_timeout: Option<Duration>,
    pub handshake_start_delay: Duration,
}

impl SessionConfig {
    pub fn new(
        roku_ip: IpAddr,
        sync_delay_ms: u32,
        jitter_ms: u32,
        target_object: Option<String>,
        debug_stats: bool,
    ) -> Self {
        Self {
            roku_ip,
            rtp_port: RTP_PORT,
            rtcp_recv_port: RTCP_RECV_PORT,
            roku_rtcp_port: ROKU_RTCP_PORT,
            sync_delay_ms,
            jitter_ms,
            target_object,
            debug_stats,
            rtp_idle_timeout: DEFAULT_RTP_IDLE_TIMEOUT,
            rtp_stall_reconnect_timeout: Some(DEFAULT_RTP_STALL_RECONNECT_TIMEOUT),
            handshake_start_delay: DEFAULT_HANDSHAKE_START_DELAY,
        }
    }
}

struct PrimingBuffer {
    prod: HeapProd<f32>,
    cons: HeapCons<f32>,
    metrics: Arc<AudioMetrics>,
}

struct ActiveStream<O> {
    prod: HeapProd<f32>,
    _output: O,
    metrics: Arc<AudioMetrics>,
}

/// Runs the UDP RTP/RTCP receiver, RTCP handshake, jitter buffer, Opus decoder,
/// and on-demand PipeWire playback stream until `session_stop` or `shutdown` is set.
pub fn run_audio_session(
    cfg: SessionConfig,
    session_stop: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    reconnect_requested: Arc<AtomicBool>,
) -> io::Result<()> {
    run_audio_session_with_output(
        cfg,
        session_stop,
        shutdown,
        reconnect_requested,
        |cons, target_frames, target_object, metrics| {
            PipeWireOutput::start(cons, target_frames, target_object, metrics)
        },
    )
}

/// Generic version of [`run_audio_session`] allowing tests to inject a lightweight audio sink
/// in place of a live PipeWire daemon while exercising the full UDP/RTP/RTCP/Opus/jitter/ringbuf pipeline.
pub fn run_audio_session_with_output<O, F>(
    cfg: SessionConfig,
    session_stop: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    reconnect_requested: Arc<AtomicBool>,
    mut start_output: F,
) -> io::Result<()>
where
    F: FnMut(HeapCons<f32>, usize, Option<String>, Arc<AudioMetrics>) -> Result<O, String>,
{
    let rtp_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, cfg.rtp_port))?;
    rtp_sock.set_read_timeout(Some(UDP_POLL_TIMEOUT))?;
    rtp_sock.set_write_timeout(Some(BYE_WRITE_TIMEOUT))?;

    let rtcp_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, cfg.rtcp_recv_port))?;
    rtcp_sock.set_nonblocking(true)?;

    let roku_rtcp_dest = SocketAddr::new(cfg.roku_ip, cfg.roku_rtcp_port);
    info!(
        "Listening for RTP on 0.0.0.0:{}, RTCP on 0.0.0.0:{} (sending RTCP from :{} -> {roku_rtcp_dest})",
        cfg.rtp_port, cfg.rtcp_recv_port, cfg.rtp_port
    );

    let mut decoder = OpusDecoder::new(SAMPLE_RATE, CHANNELS)
        .map_err(|e| io::Error::other(format!("failed to initialize libopus decoder: {e}")))?;
    let mut jitter = JitterBuffer::new(cfg.jitter_ms);
    let mut handshake =
        RtcpHandshake::with_start_delay(cfg.sync_delay_ms, cfg.handshake_start_delay);

    let target_frames =
        ((cfg.jitter_ms as usize) * (SAMPLE_RATE as usize) / 1000).max(DEFAULT_FRAME_SAMPLES);
    let ring_capacity_frames = (target_frames * 4).max(SAMPLE_RATE as usize);
    let ring_capacity_samples = ring_capacity_frames * CHANNELS;
    // Cap ring buffer latency at target + 120ms so post-stall bursts never leave audio
    // hundreds of milliseconds behind video waiting minutes for ±500ppm rate-match to drain.
    let max_ring_frames = target_frames + ((SAMPLE_RATE as usize) * 120 / 1000);

    let mut priming: Option<PrimingBuffer> = None;
    let mut active: Option<ActiveStream<O>> = None;
    let mut last_rtp_at: Option<Instant> = None;
    let mut stalled_since: Option<Instant> = None;
    let mut last_stats_at = Instant::now();
    let mut current_ssrc: Option<u32> = None;
    let mut frame_samples = DEFAULT_FRAME_SAMPLES;

    let mut rtp_buf = [0u8; 2048];
    let mut rtcp_buf = [0u8; 2048];
    let mut pcm_buf = vec![0.0_f32; MAX_FRAME_PCM_LEN];

    while !session_stop.load(Ordering::Relaxed) && !shutdown.load(Ordering::Relaxed) {
        // 1. Receive RTP packet(s) on rtp_port: wait up to 5ms for the first packet, then drain
        //    any remaining queued burst packets from the kernel socket buffer before popping the
        //    jitter buffer so reordered burst packets are never prematurely marked lost.
        let mut got_packet = false;
        match rtp_sock.recv_from(&mut rtp_buf) {
            Ok((n, src)) => {
                got_packet = true;
                let now = Instant::now();
                ingest_rtp_datagram(
                    &rtp_buf[..n],
                    src,
                    now,
                    &mut current_ssrc,
                    &mut last_rtp_at,
                    &mut stalled_since,
                    &mut handshake,
                    &mut jitter,
                );
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => {
                warn!("RTP recv error: {e}");
            }
        }

        if got_packet && rtp_sock.set_nonblocking(true).is_ok() {
            while let Ok((n, src)) = rtp_sock.recv_from(&mut rtp_buf) {
                let now = Instant::now();
                ingest_rtp_datagram(
                    &rtp_buf[..n],
                    src,
                    now,
                    &mut current_ssrc,
                    &mut last_rtp_at,
                    &mut stalled_since,
                    &mut handshake,
                    &mut jitter,
                );
            }
            let _ = rtp_sock.set_nonblocking(false);
        }

        let now = Instant::now();

        // 2. Drain any incoming RTCP packets on rtcp_recv_port.
        loop {
            match rtcp_sock.recv_from(&mut rtcp_buf) {
                Ok((n, _src)) => {
                    if let Some(reply) = handshake.on_rtcp(&rtcp_buf[..n], now) {
                        send_rtcp(&rtp_sock, roku_rtcp_dest, &reply);
                    }
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    warn!("RTCP recv error: {e}");
                    break;
                }
            }
        }

        // 3. Advance RTCP handshake / periodic RR timer (sent from rtp_port -> <roku_ip>:5150).
        if let Some(pkt) = handshake.poll(now) {
            send_rtcp(&rtp_sock, roku_rtcp_dest, &pkt);
        }

        // 4. Tear down audio output if RTP has gone idle so the DAC suspends.
        //    If RTP stays silent for `rtp_stall_reconnect_timeout` while the ECP-2 WebSocket
        //    remains open, request a reconnect to re-negotiate `set-audio-output`.
        if let Some(last) = last_rtp_at {
            if now.duration_since(last) >= cfg.rtp_idle_timeout {
                if active.is_some() || priming.is_some() {
                    info!(
                        "No RTP packets for {}ms while ECP-2 is open; tearing down audio output so DAC can idle",
                        cfg.rtp_idle_timeout.as_millis()
                    );
                    active = None;
                    priming = None;
                }
                jitter.reset();
                handshake.reset();
                current_ssrc = None;
                last_rtp_at = None;
                stalled_since = Some(now);
                continue;
            }
        } else {
            if let (Some(since), Some(stall_timeout)) =
                (stalled_since, cfg.rtp_stall_reconnect_timeout)
            {
                if now.duration_since(since) >= stall_timeout {
                    warn!(
                        "RTP remained silent for {}ms after idle teardown while ECP-2 stayed open; requesting ECP-2 reconnect",
                        stall_timeout.as_millis()
                    );
                    reconnect_requested.store(true, Ordering::Relaxed);
                    break;
                }
            }
            continue;
        }

        // 5. Ensure a ring buffer exists once RTP is flowing.
        if active.is_none() && priming.is_none() {
            let rb = HeapRb::<f32>::new(ring_capacity_samples);
            let (prod, cons) = rb.split();
            priming = Some(PrimingBuffer {
                prod,
                cons,
                metrics: Arc::new(AudioMetrics::new()),
            });
        }

        // 6. If a Wi-Fi stall burst dumped a large backlog into the jitter buffer, trim the
        //    oldest stale packets BEFORE decoding so we snap back to fresh live audio at
        //    target_frames instead of filling the ring buffer to ceiling with stale audio.
        let occupied_frames_now = match (&active, &priming) {
            (Some(a), _) => a.prod.occupied_len() / CHANNELS,
            (None, Some(p)) => p.prod.occupied_len() / CHANNELS,
            (None, None) => 0,
        };
        let queued_frames_est = jitter.buffered_packets().saturating_mul(frame_samples);
        // Trigger burst trim only on genuine post-stall backlogs (> target + 100ms),
        // leaving plenty of headroom for normal PipeWire quantum + Wi-Fi jitter swings.
        let burst_high_water = target_frames + ((SAMPLE_RATE as usize) * 100 / 1000);
        if jitter.buffered_packets() > 1 && occupied_frames_now + queued_frames_est > burst_high_water {
            let room_frames = target_frames.saturating_sub(occupied_frames_now);
            let keep_packets = (room_frames / frame_samples.max(1)).max(1);
            let trimmed = jitter.trim_to_latest(keep_packets);
            if trimmed > 0 {
                debug!(
                    "Trimmed {trimmed} stale burst packet(s) to recover live sync (ring={:.1}ms, keeping {keep_packets} pkts)",
                    occupied_frames_now as f64 * 1000.0 / SAMPLE_RATE as f64
                );
            }
        }

        // Drain jitter buffer -> Opus decode (normal / FEC / PLC) -> SPSC ringbuf.
        // Only force empty-buffer PLC when < 1 frame remains in the ring buffer (right before
        // PipeWire would underrun), so Wi-Fi jitter bursts don't prematurely advance next_seq.
        let force_conceal = match &active {
            Some(a) => (a.prod.occupied_len() / CHANNELS) < frame_samples,
            None => false,
        };

        while let Some(action) = jitter.pop(now, force_conceal) {
            let decoded_frames = match action {
                PopAction::Packet { payload, .. } => {
                    let res = decoder.decode_packet(&payload, &mut pcm_buf);
                    if let Ok(n_frames) = res {
                        if n_frames > 0 && n_frames != frame_samples {
                            frame_samples = n_frames;
                            let dur = frame_duration_from_samples(n_frames);
                            jitter.set_frame_duration(dur);
                            debug!(
                                "Detected Opus frame size: {n_frames} samples/ch ({:.1} ms)",
                                dur.as_secs_f64() * 1000.0
                            );
                        }
                    }
                    res
                }
                PopAction::Fec { next_payload, .. } => {
                    decoder.decode_fec(&next_payload, frame_samples, &mut pcm_buf)
                }
                PopAction::Plc { .. } => decoder.decode_plc(frame_samples, &mut pcm_buf),
            };

            match decoded_frames {
                Ok(n_frames) => {
                    let samples = &pcm_buf[..n_frames * CHANNELS];
                    let prod = match (&mut active, &mut priming) {
                        (Some(a), _) => &mut a.prod,
                        (None, Some(p)) => &mut p.prod,
                        (None, None) => break,
                    };

                    let occupied_frames = prod.occupied_len() / CHANNELS;
                    if occupied_frames + n_frames <= max_ring_frames {
                        let pushed = prod.push_slice(samples);
                        if pushed < samples.len() {
                            warn!(
                                "SPSC ring buffer overflow: dropped {} samples",
                                samples.len() - pushed
                            );
                        }
                    } else {
                        debug!("Ring buffer above ceiling ({occupied_frames} frames); dropping excess frame");
                    }
                }
                Err(e) => {
                    warn!("Opus decode error: {e}");
                }
            }
        }

        // 7. Once primed to jitter_ms midpoint, connect the audio output stream.
        if active.is_none() {
            let ready = priming
                .as_ref()
                .map(|p| (p.prod.occupied_len() / CHANNELS) >= target_frames)
                .unwrap_or(false);
            if ready {
                let p = priming.take().unwrap();
                match start_output(
                    p.cons,
                    target_frames,
                    cfg.target_object.clone(),
                    Arc::clone(&p.metrics),
                ) {
                    Ok(output) => {
                        active = Some(ActiveStream {
                            prod: p.prod,
                            _output: output,
                            metrics: p.metrics,
                        });
                    }
                    Err(e) => {
                        error!("Failed to start audio stream: {e}");
                        jitter.reset();
                    }
                }
            }
        }

        // 8. Periodic --debug telemetry logging.
        if cfg.debug_stats && last_stats_at.elapsed() >= DEBUG_STATS_INTERVAL {
            last_stats_at = now;
            let jst = jitter.stats();
            let pkt_depth_ms = jitter.buffered_ms();
            if let Some(ref a) = active {
                let ring_ms = a.metrics.ringbuf_frames() as f64 * 1000.0 / SAMPLE_RATE as f64;
                debug!(
                    "stats: depth={:.1}ms (ring={:.1}ms + jb={:.1}ms) frame={}samp rx={} reordered={} late={} lost={} fec={} plc={} underruns={} rr={} rate={:+.1}ppm",
                    ring_ms + pkt_depth_ms,
                    ring_ms,
                    pkt_depth_ms,
                    frame_samples,
                    jst.received,
                    jst.reordered,
                    jst.late_dropped,
                    jst.lost,
                    jst.fec,
                    jst.plc,
                    a.metrics.underruns(),
                    handshake.rr_sent(),
                    a.metrics.rate_ppm(),
                );
            } else if let Some(ref p) = priming {
                let ring_ms = (p.prod.occupied_len() / CHANNELS) as f64 * 1000.0 / SAMPLE_RATE as f64;
                debug!(
                    "stats (priming): depth={:.1}ms frame={}samp rx={} lost={} fec={} plc={}",
                    ring_ms + pkt_depth_ms,
                    frame_samples,
                    jst.received,
                    jst.lost,
                    jst.fec,
                    jst.plc,
                );
            }
        }
    }

    // Tear down audio output first so DAC idles immediately.
    drop(active);
    drop(priming);

    // Send RTCP BYE (PT=203) from rtp_port -> <roku_ip>:roku_rtcp_port with bounded timeout.
    if shutdown.load(Ordering::Relaxed) || current_ssrc.is_some() {
        let bye = encode_bye();
        let start = Instant::now();
        match rtp_sock.send_to(&bye, roku_rtcp_dest) {
            Ok(_) => info!(
                "Sent RTCP BYE to {roku_rtcp_dest} in {}ms",
                start.elapsed().as_millis()
            ),
            Err(e) => debug!("RTCP BYE send failed (Roku may already be off): {e}"),
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ingest_rtp_datagram(
    data: &[u8],
    src: SocketAddr,
    now: Instant,
    current_ssrc: &mut Option<u32>,
    last_rtp_at: &mut Option<Instant>,
    stalled_since: &mut Option<Instant>,
    handshake: &mut RtcpHandshake,
    jitter: &mut JitterBuffer,
) {
    if let Some(pkt) = parse_rtp_packet(data) {
        if pkt.payload_type == OPUS_PAYLOAD_TYPE && !pkt.payload.is_empty() {
            if *current_ssrc != Some(pkt.ssrc) {
                if let Some(prev) = *current_ssrc {
                    info!(
                        "RTP SSRC changed (0x{prev:08x} -> 0x{:08x}); resetting jitter buffer",
                        pkt.ssrc
                    );
                    jitter.reset();
                }
                *current_ssrc = Some(pkt.ssrc);
            }
            *last_rtp_at = Some(now);
            *stalled_since = None;
            handshake.on_rtp(pkt.ssrc, pkt.sequence_number, pkt.timestamp, now);
            jitter.push(pkt.sequence_number, pkt.payload.to_vec(), now);
        } else {
            debug!(
                "Ignoring RTP packet from {src} with PT={} len={}",
                pkt.payload_type,
                pkt.payload.len()
            );
        }
    }
}

fn send_rtcp(sock: &UdpSocket, dest: SocketAddr, payload: &[u8]) {
    if let Err(e) = sock.send_to(payload, dest) {
        debug!("Failed to send RTCP packet to {dest}: {e}");
    }
}
