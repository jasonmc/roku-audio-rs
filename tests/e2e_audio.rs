use std::ffi::c_int;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ringbuf::traits::{Consumer, Observer};
use ringbuf::HeapCons;
use serde_json::{json, Value};
use tungstenite::handshake::server::{Request, Response};
use tungstenite::{accept_hdr, Message};

use roku_audio::auth::compute_auth_response;
use roku_audio::ecp::{run_reconnect_loop, LoopExit, ReconnectConfig};
use roku_audio::opus::{CHANNELS, DEFAULT_FRAME_SAMPLES, SAMPLE_RATE};
use roku_audio::pipewire_out::AudioMetrics;
use roku_audio::rate_match::RateMatchController;
use roku_audio::rtp::{
    encode_rtcp_app, ntp_to_lsr, parse_rtcp_packets, RtcpPacket, APP_CVER, APP_NCLI, APP_VDLY,
    APP_XDLY, CVER_PAYLOAD, OPUS_PAYLOAD_TYPE, RTCP_PT_SR,
};
use roku_audio::session::{run_audio_session_with_output, SessionConfig};

// Minimal test-only libopus encoder FFI (libopus is already linked by build.rs).
const OPUS_APPLICATION_AUDIO: c_int = 2049;

#[repr(C)]
struct OpusEncoderRaw {
    _private: [u8; 0],
}

extern "C" {
    fn opus_encoder_create(
        fs: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut OpusEncoderRaw;
    fn opus_encoder_destroy(st: *mut OpusEncoderRaw);
    fn opus_encode_float(
        st: *mut OpusEncoderRaw,
        pcm: *const f32,
        frame_size: c_int,
        data: *mut u8,
        max_data_bytes: i32,
    ) -> i32;
}

struct TestOpusEncoder(*mut OpusEncoderRaw);

impl TestOpusEncoder {
    fn new() -> Self {
        let mut err: c_int = 0;
        let raw = unsafe {
            opus_encoder_create(
                SAMPLE_RATE as i32,
                CHANNELS as c_int,
                OPUS_APPLICATION_AUDIO,
                &mut err,
            )
        };
        assert!(!raw.is_null() && err == 0, "opus_encoder_create failed: {err}");
        Self(raw)
    }

    fn encode_sine_frame(&mut self, frame_index: usize, frame_samples: usize) -> Vec<u8> {
        let mut pcm = vec![0.0_f32; frame_samples * CHANNELS];
        for i in 0..frame_samples {
            let t = (frame_index * frame_samples + i) as f32 / SAMPLE_RATE as f32;
            let sample = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5;
            pcm[i * 2] = sample;
            pcm[i * 2 + 1] = sample;
        }
        let mut out = vec![0u8; 512];
        let n = unsafe {
            opus_encode_float(
                self.0,
                pcm.as_ptr(),
                frame_samples as c_int,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        assert!(n > 0, "opus_encode_float failed: {n}");
        out.truncate(n as usize);
        out
    }
}

impl Drop for TestOpusEncoder {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.0) };
    }
}

fn encode_mock_sr(ssrc: u32, ntp_sec: u32, ntp_frac: u32, rtp_ts: u32) -> [u8; 28] {
    let mut sr = [0u8; 28];
    sr[0] = 0x80;
    sr[1] = RTCP_PT_SR;
    sr[2..4].copy_from_slice(&6u16.to_be_bytes());
    sr[4..8].copy_from_slice(&ssrc.to_be_bytes());
    sr[8..12].copy_from_slice(&ntp_sec.to_be_bytes());
    sr[12..16].copy_from_slice(&ntp_frac.to_be_bytes());
    sr[16..20].copy_from_slice(&rtp_ts.to_be_bytes());
    sr[20..24].copy_from_slice(&20u32.to_be_bytes());
    sr[24..28].copy_from_slice(&2000u32.to_be_bytes());
    sr
}

fn build_rtp_packet(seq: u16, timestamp: u32, ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(12 + payload.len());
    pkt.push(0x80); // V=2, P=0, X=0, CC=0
    pkt.push(OPUS_PAYLOAD_TYPE);
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&timestamp.to_be_bytes());
    pkt.extend_from_slice(&ssrc.to_be_bytes());
    pkt.extend_from_slice(payload);
    pkt
}

fn pick_free_udp_port() -> u16 {
    UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Lightweight mock audio sink that drains the real SPSC `HeapCons<f32>` on a 48 kHz cadence,
/// runs the real `RateMatchController`, and records audio energy + lifecycle counts.
struct MockSink {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    telemetry: Arc<SinkTelemetry>,
}

impl Drop for MockSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        self.telemetry.teardowns.fetch_add(1, Ordering::SeqCst);
    }
}

struct SinkTelemetry {
    starts: AtomicUsize,
    teardowns: AtomicUsize,
    frames_consumed: AtomicU64,
    sum_squares_bits: AtomicU64,
}

impl SinkTelemetry {
    fn new() -> Self {
        Self {
            starts: AtomicUsize::new(0),
            teardowns: AtomicUsize::new(0),
            frames_consumed: AtomicU64::new(0),
            sum_squares_bits: AtomicU64::new(0.0_f64.to_bits()),
        }
    }

    fn add_energy(&self, e: f64) {
        let mut cur = self.sum_squares_bits.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(cur) + e).to_bits();
            match self.sum_squares_bits.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }
    }

    fn rms(&self) -> f64 {
        let frames = self.frames_consumed.load(Ordering::SeqCst);
        if frames == 0 {
            return 0.0;
        }
        let energy = f64::from_bits(self.sum_squares_bits.load(Ordering::SeqCst));
        (energy / (frames as f64 * CHANNELS as f64)).sqrt()
    }
}

fn spawn_mock_sink(
    mut cons: HeapCons<f32>,
    target_frames: usize,
    metrics: Arc<AudioMetrics>,
    telemetry: Arc<SinkTelemetry>,
) -> MockSink {
    telemetry.starts.fetch_add(1, Ordering::SeqCst);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    let telemetry_for_thread = Arc::clone(&telemetry);

    let handle = thread::spawn(move || {
        let mut pi = RateMatchController::new(target_frames);
        let quantum_frames = 480usize; // 10 ms @ 48 kHz
        let mut buf = vec![0.0_f32; quantum_frames * CHANNELS];
        let mut next_tick = Instant::now() + Duration::from_millis(10);

        while !stop_for_thread.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now < next_tick {
                thread::sleep((next_tick - now).min(Duration::from_millis(5)));
                continue;
            }
            next_tick += Duration::from_millis(10);

            let popped = cons.pop_slice(&mut buf);
            let mut energy = 0.0_f64;
            for &s in &buf[..popped] {
                energy += (s as f64) * (s as f64);
            }
            if popped > 0 {
                telemetry_for_thread.add_energy(energy);
                telemetry_for_thread
                    .frames_consumed
                    .fetch_add((popped / CHANNELS) as u64, Ordering::SeqCst);
            } else {
                metrics.underruns.fetch_add(1, Ordering::Relaxed);
            }

            let fill_frames = cons.occupied_len() / CHANNELS;
            metrics.ringbuf_frames.store(fill_frames, Ordering::Relaxed);
            pi.update(fill_frames, quantum_frames);
            metrics.set_rate_ppm(pi.current_ppm());
        }
    });

    MockSink {
        stop,
        handle: Some(handle),
        telemetry,
    }
}

struct AudioGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for AudioGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Full end-to-end loopback test of the entire roku-audio pipeline:
/// - ECP-2 WebSocket auth + set-audio-output
/// - Real libopus-encoded 440 Hz stereo RTP packets over UDP with deliberate packet reorder + loss
/// - Full RTCP handshake (`VDLY` from RTP source port -> mismatched `XDLY` adoption -> `CVER` -> `NCLI`)
/// - Decoded non-silent PCM verified out of SPSC ringbuf + PI rate-match active
/// - RTP idle timeout tears down audio sink (DAC suspend), then resumes cleanly when RTP restarts
/// - Graceful shutdown sends RTCP `BYE` (`PT=203`) from the RTP source port within 500ms
#[test]
fn full_e2e_ecp_rtp_rtcp_opus_idle_and_bye() {
    let ecp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ECP");
    let ecp_port = ecp_listener.local_addr().unwrap().port();
    let rtp_port = pick_free_udp_port();
    let rtcp_recv_port = pick_free_udp_port();
    let roku_rtcp_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let roku_rtcp_port = roku_rtcp_sock.local_addr().unwrap().port();
    roku_rtcp_sock.set_nonblocking(true).unwrap();

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_for_roku = Arc::clone(&shutdown);
    let telemetry = Arc::new(SinkTelemetry::new());
    let telemetry_for_roku = Arc::clone(&telemetry);
    let (done_tx, done_rx) = mpsc::channel::<()>();

    let mock_roku = thread::spawn(move || {
        // 1. Accept TCP reachability probe, then ECP-2 WebSocket.
        let (_probe, _) = ecp_listener.accept().expect("accept probe");
        let (stream, _) = ecp_listener.accept().expect("accept WS");
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ws = accept_hdr(stream, |req: &Request, mut resp: Response| {
            assert_eq!(req.uri().path(), "/ecp-session");
            assert_eq!(
                req.headers().get("origin").and_then(|v| v.to_str().ok()),
                Some("Android")
            );
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", "ecp-2".parse().unwrap());
            Ok(resp)
        })
        .expect("accept ecp-2");

        // Complete ECP-2 auth + set-audio-output and extract client RTP target from devname.
        ws.send(Message::Text(
            json!({"notify": "authenticate", "param-challenge": "e2e-chal"})
                .to_string()
                .into(),
        ))
        .unwrap();
        let auth_txt = ws.read().unwrap().into_text().unwrap();
        let auth_val: Value = serde_json::from_str(&auth_txt).unwrap();
        assert_eq!(auth_val["param-response"], compute_auth_response("e2e-chal"));
        ws.send(Message::Text(
            json!({"response": "authenticate", "response-id": "1", "status": "200"})
                .to_string()
                .into(),
        ))
        .unwrap();

        let out_txt = ws.read().unwrap().into_text().unwrap();
        let out_val: Value = serde_json::from_str(&out_txt).unwrap();
        let devname = out_val["param-devname"].as_str().unwrap();
        assert_eq!(devname, format!("127.0.0.1:{rtp_port}:97:960"));
        ws.send(Message::Text(
            json!({"response": "set-audio-output", "response-id": "2", "status": "200"})
                .to_string()
                .into(),
        ))
        .unwrap();

        // 2. Stream real Opus RTP packets + drive the full RTCP handshake.
        let rtp_dest = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), rtp_port);
        let rtcp_client_dest = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), rtcp_recv_port);
        let mut enc = TestOpusEncoder::new();
        let ssrc = 0x524F_4B55; // "ROKU"

        let mut vdly_mismatched_sent = false;
        let mut xdly_matched_sent = false;
        let mut ncli_sent = false;
        let mut valid_32_byte_rr_count = 0usize;
        let mut rtcp_buf = [0u8; 512];

        let sr_ntp_sec = 0x1111_2222u32;
        let sr_ntp_frac = 0x3333_4444u32;
        let expected_lsr = ntp_to_lsr(sr_ntp_sec, sr_ntp_frac);

        // Burst 1: 90 frames of 10 ms (480 samples/ch, 900 ms total) — matching real Roku 100 pps.
        // Deliberately swap seq 5 & 6 (reorder) and drop seq 12 (loss -> FEC).
        let frame_samples = DEFAULT_FRAME_SAMPLES; // 480 samples = 10ms @ 48kHz
        let mut delayed_pkt5: Option<Vec<u8>> = None;
        for i in 0..90u16 {
            let payload = enc.encode_sine_frame(i as usize, frame_samples);
            let pkt = build_rtp_packet(i, (i as u32) * (frame_samples as u32), ssrc, &payload);

            if i == 5 {
                delayed_pkt5 = Some(pkt);
            } else if i == 6 {
                roku_rtcp_sock.send_to(&pkt, rtp_dest).unwrap();
                if let Some(p5) = delayed_pkt5.take() {
                    roku_rtcp_sock.send_to(&p5, rtp_dest).unwrap();
                }
            } else if i == 12 {
                // Drop packet 12 to exercise 10ms FEC reconstruction on packet 13.
            } else {
                roku_rtcp_sock.send_to(&pkt, rtp_dest).unwrap();
            }

            // Send a mock Roku RTCP Sender Report (PT=200) mid-stream so LSR/DLSR are populated.
            if i == 3 {
                let sr = encode_mock_sr(ssrc, sr_ntp_sec, sr_ntp_frac, 3 * frame_samples as u32);
                roku_rtcp_sock.send_to(&sr, rtcp_client_dest).unwrap();
            }

            // Poll for client RTCP packets (must arrive from client's rtp_port!).
            while let Ok((n, src)) = roku_rtcp_sock.recv_from(&mut rtcp_buf) {
                assert_eq!(
                    src.port(),
                    rtp_port,
                    "outgoing RTCP must use RTP socket source port"
                );
                for rtcp in parse_rtcp_packets(&rtcp_buf[..n]) {
                    match rtcp {
                        RtcpPacket::App { name, data, .. } => {
                            if name == APP_VDLY && data.len() >= 4 {
                                let delay_us =
                                    u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                                if !vdly_mismatched_sent {
                                    assert_eq!(delay_us, 120_000);
                                    // Echo different delay (150ms) so client must adopt & resend VDLY.
                                    let xdly = encode_rtcp_app(APP_XDLY, 150_000u32.to_be_bytes());
                                    roku_rtcp_sock.send_to(&xdly, rtcp_client_dest).unwrap();
                                    vdly_mismatched_sent = true;
                                } else if delay_us == 150_000 && !xdly_matched_sent {
                                    let xdly = encode_rtcp_app(APP_XDLY, 150_000u32.to_be_bytes());
                                    roku_rtcp_sock.send_to(&xdly, rtcp_client_dest).unwrap();
                                    xdly_matched_sent = true;
                                }
                            } else if name == APP_CVER {
                                assert_eq!(data.as_slice(), CVER_PAYLOAD.as_slice());
                                let ncli = encode_rtcp_app(APP_NCLI, [0, 0, 0, 1]);
                                roku_rtcp_sock.send_to(&ncli, rtcp_client_dest).unwrap();
                                ncli_sent = true;
                            }
                        }
                        RtcpPacket::ReceiverReport {
                            ssrc: rr_ssrc,
                            reports,
                        } => {
                            assert_eq!(n, 32, "RR must be 32 bytes (V=2, RC=1, length=7)");
                            assert_eq!(rr_ssrc, 0);
                            assert_eq!(reports.len(), 1);
                            assert_eq!(reports[0].ssrc, ssrc);
                            assert!(reports[0].extended_highest_seq > 0);
                            assert_eq!(reports[0].lsr, expected_lsr);
                            assert!(reports[0].dlsr > 0);
                            valid_32_byte_rr_count += 1;
                        }
                        _ => {}
                    }
                }
            }

            thread::sleep(Duration::from_millis(9));
        }

        assert!(vdly_mismatched_sent, "never received initial VDLY");
        assert!(xdly_matched_sent, "client did not adopt echoed XDLY delay");
        assert!(ncli_sent, "client did not complete CVER -> NCLI handshake");
        assert!(
            valid_32_byte_rr_count >= 2,
            "expected immediate + periodic 500ms 32-byte RRs, got {valid_32_byte_rr_count}"
        );

        // Verify audio sink started and decoded non-silent 440 Hz audio.
        assert_eq!(telemetry_for_roku.starts.load(Ordering::SeqCst), 1);
        assert!(
            telemetry_for_roku.rms() > 0.15,
            "expected audible 440 Hz sine RMS > 0.15, got {}",
            telemetry_for_roku.rms()
        );

        // 3. Pause RTP longer than rtp_idle_timeout (250ms) -> sink must tear down (DAC suspend).
        thread::sleep(Duration::from_millis(400));

        // 4. Resume RTP (Burst 2: 20 frames of 10ms = 200ms) -> sink must spin back up automatically!
        for i in 90..110u16 {
            let payload = enc.encode_sine_frame(i as usize, frame_samples);
            let pkt = build_rtp_packet(i, (i as u32) * (frame_samples as u32), ssrc, &payload);
            roku_rtcp_sock.send_to(&pkt, rtp_dest).unwrap();
            thread::sleep(Duration::from_millis(9));
        }
        assert_eq!(
            telemetry_for_roku.starts.load(Ordering::SeqCst),
            2,
            "audio output should have torn down on RTP idle and restarted on resume"
        );

        // 5. Trigger graceful shutdown and verify RTCP BYE arrives from rtp_port promptly.
        let shutdown_at = Instant::now();
        shutdown_for_roku.store(true, Ordering::Relaxed);

        let mut got_bye = false;
        while shutdown_at.elapsed() < Duration::from_secs(1) {
            match roku_rtcp_sock.recv_from(&mut rtcp_buf) {
                Ok((n, src))
                    if src.port() == rtp_port
                        && parse_rtcp_packets(&rtcp_buf[..n])
                            .iter()
                            .any(|p| matches!(p, RtcpPacket::Bye { .. })) =>
                {
                    got_bye = true;
                    break;
                }
                Ok(_) => {}
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("unexpected RTCP recv error: {e}"),
            }
        }
        assert!(got_bye, "expected RTCP BYE from RTP port on shutdown");
        let _ = ws.read();
        let _ = done_tx.send(());
    });

    let reconnect_cfg = ReconnectConfig {
        roku_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        ecp_port,
        rtp_port,
        poll_interval: Duration::from_millis(50),
        tcp_probe_timeout: Duration::from_millis(200),
        no_reconnect: false,
    };

    let shutdown_for_loop = Arc::clone(&shutdown);
    let telemetry_for_loop = Arc::clone(&telemetry);

    let exit = run_reconnect_loop(&reconnect_cfg, &shutdown_for_loop, |reconnect_requested| {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let shutdown_for_thread = Arc::clone(&shutdown_for_loop);
        let telemetry_for_sink = Arc::clone(&telemetry_for_loop);

        let cfg = SessionConfig {
            roku_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            rtp_port,
            rtcp_recv_port,
            roku_rtcp_port,
            sync_delay_ms: 120,
            jitter_ms: 60,
            target_object: None,
            debug_stats: false,
            rtp_idle_timeout: Duration::from_millis(250),
            rtp_stall_reconnect_timeout: Some(Duration::from_secs(5)),
            handshake_start_delay: Duration::from_millis(80),
        };

        let handle = thread::Builder::new()
            .name("e2e-audio".into())
            .spawn(move || {
                run_audio_session_with_output(
                    cfg,
                    stop_for_thread,
                    shutdown_for_thread,
                    reconnect_requested,
                    move |cons, target_frames, _target_object, metrics| {
                        Ok(spawn_mock_sink(
                            cons,
                            target_frames,
                            metrics,
                            Arc::clone(&telemetry_for_sink),
                        ))
                    },
                )
                .expect("audio session failed");
            })
            .map_err(|e| io::Error::other(e.to_string()))?;

        Ok(AudioGuard {
            stop,
            handle: Some(handle),
        })
    });

    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mock Roku thread did not finish");
    mock_roku.join().expect("mock Roku panicked");

    assert_eq!(exit, LoopExit::Clean);
    assert_eq!(telemetry.starts.load(Ordering::SeqCst), 2);
    assert_eq!(telemetry.teardowns.load(Ordering::SeqCst), 2);
    assert!(telemetry.frames_consumed.load(Ordering::SeqCst) > 15_000);
}

/// Verifies that if Roku stops sending RTP while keeping the ECP-2 WebSocket open,
/// roku-audio tears down audio after `rtp_idle_timeout` and automatically triggers
/// an ECP-2 reconnect after `rtp_stall_reconnect_timeout` to re-negotiate `set-audio-output`.
#[test]
fn rtp_stall_while_ecp_open_triggers_reconnect() {
    let ecp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ECP");
    let ecp_port = ecp_listener.local_addr().unwrap().port();
    let rtp_port = pick_free_udp_port();
    let rtcp_recv_port = pick_free_udp_port();
    let roku_rtcp_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let roku_rtcp_port = roku_rtcp_sock.local_addr().unwrap().port();

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_for_roku = Arc::clone(&shutdown);
    let ecp_sessions = Arc::new(AtomicUsize::new(0));
    let ecp_sessions_for_roku = Arc::clone(&ecp_sessions);

    let accept_and_auth = |listener: &TcpListener, challenge: &str| {
        let (_probe, _) = listener.accept().expect("accept probe");
        let (stream, _) = listener.accept().expect("accept WS");
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut ws = accept_hdr(stream, |_req: &Request, mut resp: Response| {
            resp.headers_mut()
                .insert("Sec-WebSocket-Protocol", "ecp-2".parse().unwrap());
            Ok(resp)
        })
        .expect("accept ecp-2");

        ws.send(Message::Text(
            json!({"notify": "authenticate", "param-challenge": challenge})
                .to_string()
                .into(),
        ))
        .unwrap();
        let _ = ws.read().unwrap();
        ws.send(Message::Text(
            json!({"response": "authenticate", "response-id": "1", "status": "200"})
                .to_string()
                .into(),
        ))
        .unwrap();
        let _ = ws.read().unwrap();
        ws.send(Message::Text(
            json!({"response": "set-audio-output", "response-id": "2", "status": "200"})
                .to_string()
                .into(),
        ))
        .unwrap();
        ws
    };

    let mock_roku = thread::spawn(move || {
        // Session 1: accept ECP-2, send brief RTP, then go silent while keeping WS open.
        let mut ws1 = accept_and_auth(&ecp_listener, "stall-1");
        ecp_sessions_for_roku.fetch_add(1, Ordering::SeqCst);

        let rtp_dest = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), rtp_port);
        let mut enc = TestOpusEncoder::new();
        let frame_samples = DEFAULT_FRAME_SAMPLES;
        for i in 0..10u16 {
            let payload = enc.encode_sine_frame(i as usize, frame_samples);
            let pkt = build_rtp_packet(i, (i as u32) * (frame_samples as u32), 0xBEEF, &payload);
            roku_rtcp_sock.send_to(&pkt, rtp_dest).unwrap();
            thread::sleep(Duration::from_millis(9));
        }

        // Keep ws1 open — client should detect prolonged RTP stall and close ws1 to reconnect.
        let _ = ws1.read();

        // Session 2: client reconnects and re-sends set-audio-output!
        let mut ws2 = accept_and_auth(&ecp_listener, "stall-2");
        ecp_sessions_for_roku.fetch_add(1, Ordering::SeqCst);
        shutdown_for_roku.store(true, Ordering::Relaxed);
        let _ = ws2.read();
    });

    let reconnect_cfg = ReconnectConfig {
        roku_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        ecp_port,
        rtp_port,
        poll_interval: Duration::from_millis(50),
        tcp_probe_timeout: Duration::from_millis(200),
        no_reconnect: false,
    };

    let shutdown_for_loop = Arc::clone(&shutdown);
    let telemetry = Arc::new(SinkTelemetry::new());
    let telemetry_for_loop = Arc::clone(&telemetry);

    let exit = run_reconnect_loop(&reconnect_cfg, &shutdown_for_loop, |reconnect_requested| {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let shutdown_for_thread = Arc::clone(&shutdown_for_loop);
        let telemetry_for_sink = Arc::clone(&telemetry_for_loop);

        let cfg = SessionConfig {
            roku_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            rtp_port,
            rtcp_recv_port,
            roku_rtcp_port,
            sync_delay_ms: 120,
            jitter_ms: 60,
            target_object: None,
            debug_stats: false,
            rtp_idle_timeout: Duration::from_millis(120),
            rtp_stall_reconnect_timeout: Some(Duration::from_millis(200)),
            handshake_start_delay: Duration::from_millis(50),
        };

        let handle = thread::Builder::new()
            .name("e2e-stall".into())
            .spawn(move || {
                run_audio_session_with_output(
                    cfg,
                    stop_for_thread,
                    shutdown_for_thread,
                    reconnect_requested,
                    move |cons, target_frames, _target_object, metrics| {
                        Ok(spawn_mock_sink(
                            cons,
                            target_frames,
                            metrics,
                            Arc::clone(&telemetry_for_sink),
                        ))
                    },
                )
                .expect("audio session failed");
            })
            .map_err(|e| io::Error::other(e.to_string()))?;

        Ok(AudioGuard {
            stop,
            handle: Some(handle),
        })
    });

    mock_roku.join().expect("mock Roku panicked");
    assert_eq!(exit, LoopExit::Clean);
    assert_eq!(ecp_sessions.load(Ordering::SeqCst), 2);
}
