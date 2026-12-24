use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tracing::{debug, info, warn};
use tungstenite::handshake::client::generate_key;
use tungstenite::http::Request;
use tungstenite::{Message, WebSocket};

use crate::auth::compute_auth_response;

pub const ECP_PORT: u16 = 8060;
const OPUS_PAYLOAD_TYPE: u8 = 97;
const OPUS_FRAME_SAMPLES: u32 = 960;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const READ_POLL_TIMEOUT: Duration = Duration::from_millis(500);
const PING_INTERVAL: Duration = Duration::from_secs(15);
const PONG_TIMEOUT: Duration = Duration::from_secs(35);

#[derive(Debug)]
pub enum EcpError {
    Io(io::Error),
    WebSocket(Box<tungstenite::Error>),
    Protocol(String),
    Shutdown,
}

impl fmt::Display for EcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::WebSocket(e) => write!(f, "WebSocket error: {e}"),
            Self::Protocol(msg) => write!(f, "ECP-2 protocol error: {msg}"),
            Self::Shutdown => write!(f, "shutdown requested"),
        }
    }
}

impl std::error::Error for EcpError {}

impl From<io::Error> for EcpError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<tungstenite::Error> for EcpError {
    fn from(e: tungstenite::Error) -> Self {
        Self::WebSocket(Box::new(e))
    }
}

/// Probe whether `<roku_ip>:<port>` accepts TCP connections.
pub fn probe_tcp_port(roku_ip: IpAddr, port: u16, timeout: Duration) -> bool {
    let addr = SocketAddr::new(roku_ip, port);
    TcpStream::connect_timeout(&addr, timeout).is_ok()
}

/// Probe whether `<roku_ip>:8060` accepts TCP connections (used in reconnect loop).
pub fn probe_tcp(roku_ip: IpAddr, timeout: Duration) -> bool {
    probe_tcp_port(roku_ip, ECP_PORT, timeout)
}

/// Configuration for the ECP-2 connection & reconnect supervisor loop.
#[derive(Debug, Clone)]
pub struct ReconnectConfig {
    pub roku_ip: IpAddr,
    pub ecp_port: u16,
    pub rtp_port: u16,
    pub poll_interval: Duration,
    pub tcp_probe_timeout: Duration,
    pub no_reconnect: bool,
}

/// Outcome of [`run_reconnect_loop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopExit {
    /// Exited cleanly due to shutdown signal or clean remote close under `--no-reconnect`.
    Clean,
    /// Exited due to an error or unexpected disconnect under `--no-reconnect`.
    Error,
}

/// Supervises the ECP-2 WebSocket lifecycle and reconnect loop:
/// 1. Polls TCP `<roku_ip>:<ecp_port>` until reachable.
/// 2. Calls `start_session(reconnect_trigger)` before opening ECP-2 so UDP listeners are ready.
///    The audio session may set `reconnect_trigger` to `true` if RTP stalls while the WebSocket
///    remains open, forcing a clean teardown and re-negotiation of `set-audio-output`.
/// 3. Connects ECP-2, authenticates, requests datagram audio, and runs until disconnect.
/// 4. Drops the session guard immediately on disconnect (tearing down PipeWire so DAC idles).
/// 5. Unless `no_reconnect` is true, polls every `poll_interval` and reconnects cleanly.
pub fn run_reconnect_loop<G, F>(
    cfg: &ReconnectConfig,
    shutdown: &AtomicBool,
    mut start_session: F,
) -> LoopExit
where
    F: FnMut(Arc<AtomicBool>) -> io::Result<G>,
{
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return LoopExit::Clean;
        }

        if !probe_tcp_port(cfg.roku_ip, cfg.ecp_port, cfg.tcp_probe_timeout) {
            if cfg.no_reconnect {
                warn!(
                    "Roku at {}:{} is unreachable (--no-reconnect set)",
                    cfg.roku_ip, cfg.ecp_port
                );
                return LoopExit::Error;
            }
            info!(
                "Roku at {}:{} is not reachable; retrying in {}s...",
                cfg.roku_ip,
                cfg.ecp_port,
                cfg.poll_interval.as_secs()
            );
            if !sleep_interruptible(cfg.poll_interval, shutdown) {
                return LoopExit::Clean;
            }
            continue;
        }

        let reconnect_trigger = Arc::new(AtomicBool::new(false));
        let session_guard = match start_session(Arc::clone(&reconnect_trigger)) {
            Ok(g) => g,
            Err(e) => {
                warn!("Failed to start audio session: {e}");
                return LoopExit::Error;
            }
        };

        let mut clean_remote_close = false;
        match EcpConnection::connect_and_start_audio_on_port(
            cfg.roku_ip,
            cfg.ecp_port,
            cfg.rtp_port,
            shutdown,
        ) {
            Ok(mut conn) => {
                match conn.run_until_disconnect_or_reconnect(shutdown, &reconnect_trigger) {
                    Ok(()) => {
                        clean_remote_close = true;
                    }
                    Err(EcpError::Shutdown) => {}
                    Err(e) => {
                        warn!("ECP-2 session ended: {e}");
                    }
                }
            }
            Err(EcpError::Shutdown) => {}
            Err(e) => {
                warn!("ECP-2 connection/handshake failed: {e}");
            }
        }

        // Tear down UDP/PipeWire audio session immediately so the DAC idles.
        drop(session_guard);

        if shutdown.load(Ordering::Relaxed) {
            return LoopExit::Clean;
        }

        if cfg.no_reconnect {
            return if clean_remote_close {
                LoopExit::Clean
            } else {
                LoopExit::Error
            };
        }

        // If the audio session requested a reconnect due to an RTP stall while the TV is still
        // reachable, reconnect promptly instead of waiting the full offline poll interval.
        let wait_duration = if reconnect_trigger.load(Ordering::Relaxed) {
            Duration::from_millis(250).min(cfg.poll_interval)
        } else {
            info!(
                "Session disconnected; polling {}:{} every {}s to reconnect...",
                cfg.roku_ip,
                cfg.ecp_port,
                cfg.poll_interval.as_secs()
            );
            cfg.poll_interval
        };

        if !sleep_interruptible(wait_duration, shutdown) {
            return LoopExit::Clean;
        }
    }
}

/// Sleep for `duration`, waking promptly if `shutdown` becomes true.
/// Returns `true` if the full duration elapsed, `false` if interrupted by shutdown.
pub fn sleep_interruptible(duration: Duration, shutdown: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if shutdown.load(Ordering::Relaxed) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
    !shutdown.load(Ordering::Relaxed)
}

pub struct EcpConnection {
    ws: WebSocket<TcpStream>,
    local_ip: IpAddr,
}

impl EcpConnection {
    /// Connect directly to `ws://<roku_ip>:8060/ecp-session` (bypassing any HTTP proxy),
    /// complete ECP-2 challenge/response authentication, and request datagram Opus audio output.
    pub fn connect_and_start_audio(
        roku_ip: IpAddr,
        rtp_port: u16,
        shutdown: &AtomicBool,
    ) -> Result<Self, EcpError> {
        Self::connect_and_start_audio_on_port(roku_ip, ECP_PORT, rtp_port, shutdown)
    }

    /// Connect to `ws://<roku_ip>:<ecp_port>/ecp-session` and complete ECP-2 auth + datagram setup.
    pub fn connect_and_start_audio_on_port(
        roku_ip: IpAddr,
        ecp_port: u16,
        rtp_port: u16,
        shutdown: &AtomicBool,
    ) -> Result<Self, EcpError> {
        let addr = SocketAddr::new(roku_ip, ecp_port);
        info!("Connecting to Roku ECP-2 at ws://{addr}/ecp-session");

        let tcp = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        let local_ip = tcp.local_addr()?.ip();
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(READ_POLL_TIMEOUT))?;
        tcp.set_write_timeout(Some(CONNECT_TIMEOUT))?;

        let host_header = format!("{roku_ip}:{ecp_port}");
        let uri = format!("ws://{host_header}/ecp-session");
        let request = Request::builder()
            .method("GET")
            .uri(&uri)
            .header("Host", &host_header)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", generate_key())
            .header("Origin", "Android")
            .header("Sec-WebSocket-Protocol", "ecp-2")
            .body(())
            .map_err(|e| EcpError::Protocol(format!("failed to build upgrade request: {e}")))?;

        let (mut ws, response) = tungstenite::client(request, tcp).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(err) => EcpError::from(err),
            tungstenite::HandshakeError::Interrupted(_) => {
                EcpError::Protocol("WebSocket handshake interrupted".into())
            }
        })?;
        debug!(
            "ECP-2 WebSocket connected (HTTP {}, local_ip={local_ip})",
            response.status()
        );

        let mut request_id: u64 = 0;

        // 1. Wait for challenge notification with "param-challenge".
        let challenge = wait_for_challenge(&mut ws, HANDSHAKE_TIMEOUT, shutdown)?;
        debug!("Received ECP-2 auth challenge");

        // 2. Send authenticate request.
        request_id += 1;
        let auth_response = compute_auth_response(&challenge);
        let auth_msg = json!({
            "request": "authenticate",
            "param-response": auth_response,
            "param-client-friendly-name": "Wireless Speaker",
            "param-has-microphone": "false",
            "param-microphone-sample-rates": "1600",
            "request-id": request_id.to_string(),
        });
        debug!("Sending authenticate request (id={request_id})");
        ws.send(Message::Text(auth_msg.to_string().into()))?;

        // 3. Wait for authenticate 200 response.
        wait_for_response(&mut ws, "authenticate", HANDSHAKE_TIMEOUT, shutdown)?;
        info!("ECP-2 authentication succeeded");

        // 4. Send set-audio-output request.
        request_id += 1;
        let devname = format!("{local_ip}:{rtp_port}:{OPUS_PAYLOAD_TYPE}:{OPUS_FRAME_SAMPLES}");
        let audio_msg = json!({
            "request": "set-audio-output",
            "param-audio-output": "datagram",
            "param-devname": devname,
            "request-id": request_id.to_string(),
        });
        info!("Requesting Roku audio output -> {devname}");
        ws.send(Message::Text(audio_msg.to_string().into()))?;

        // Wait for set-audio-output response.
        wait_for_response(&mut ws, "set-audio-output", HANDSHAKE_TIMEOUT, shutdown)?;
        info!("Roku accepted datagram audio output");

        Ok(Self { ws, local_ip })
    }

    pub fn local_ip(&self) -> IpAddr {
        self.local_ip
    }

    /// Run the WebSocket control read/keepalive loop until disconnect, error, or shutdown.
    pub fn run_until_disconnect(&mut self, shutdown: &AtomicBool) -> Result<(), EcpError> {
        let never_reconnect = AtomicBool::new(false);
        self.run_until_disconnect_or_reconnect(shutdown, &never_reconnect)
    }

    /// Run the WebSocket control read/keepalive loop until disconnect, error, shutdown,
    /// or `reconnect` is signaled by the audio session (e.g. prolonged RTP stall).
    pub fn run_until_disconnect_or_reconnect(
        &mut self,
        shutdown: &AtomicBool,
        reconnect: &AtomicBool,
    ) -> Result<(), EcpError> {
        let mut last_activity = Instant::now();
        let mut last_ping = Instant::now();

        loop {
            if shutdown.load(Ordering::Relaxed) {
                self.close_best_effort();
                return Err(EcpError::Shutdown);
            }

            if reconnect.load(Ordering::Relaxed) {
                self.close_best_effort();
                return Err(EcpError::Protocol(
                    "RTP stream stalled while ECP-2 stayed open; reconnecting".into(),
                ));
            }

            if last_activity.elapsed() > PONG_TIMEOUT {
                return Err(EcpError::Protocol(
                    "ECP-2 keepalive timeout (no response from Roku)".into(),
                ));
            }

            if last_ping.elapsed() >= PING_INTERVAL {
                self.ws.send(Message::Ping(Vec::new().into()))?;
                last_ping = Instant::now();
            }

            match self.ws.read() {
                Ok(Message::Text(txt)) => {
                    last_activity = Instant::now();
                    debug!("ECP-2 msg: {txt}");
                }
                Ok(Message::Binary(bin)) => {
                    last_activity = Instant::now();
                    debug!("ECP-2 binary msg ({} bytes)", bin.len());
                }
                Ok(Message::Ping(payload)) => {
                    last_activity = Instant::now();
                    self.ws.send(Message::Pong(payload))?;
                }
                Ok(Message::Pong(_)) => {
                    last_activity = Instant::now();
                }
                Ok(Message::Close(frame)) => {
                    info!("ECP-2 WebSocket closed by Roku: {frame:?}");
                    return Ok(());
                }
                Ok(Message::Frame(_)) => {
                    last_activity = Instant::now();
                }
                Err(tungstenite::Error::Io(ref e))
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(e) => return Err(EcpError::from(e)),
            }
        }
    }

    pub fn close_best_effort(&mut self) {
        let _ = self
            .ws
            .get_ref()
            .set_write_timeout(Some(Duration::from_millis(250)));
        let _ = self.ws.close(None);
    }
}

fn read_next_json(
    ws: &mut WebSocket<TcpStream>,
    deadline: Instant,
    shutdown: &AtomicBool,
) -> Result<Value, EcpError> {
    while Instant::now() < deadline {
        if shutdown.load(Ordering::Relaxed) {
            return Err(EcpError::Shutdown);
        }

        match ws.read() {
            Ok(Message::Text(txt)) => {
                debug!("ECP-2 handshake msg: {txt}");
                let val: Value = serde_json::from_str(&txt)
                    .map_err(|e| EcpError::Protocol(format!("invalid JSON '{txt}': {e}")))?;
                return Ok(val);
            }
            Ok(Message::Ping(payload)) => {
                ws.send(Message::Pong(payload))?;
            }
            Ok(Message::Pong(_)) | Ok(Message::Binary(_)) | Ok(Message::Frame(_)) => continue,
            Ok(Message::Close(frame)) => {
                return Err(EcpError::Protocol(format!(
                    "WebSocket closed during handshake: {frame:?}"
                )));
            }
            Err(tungstenite::Error::Io(ref e))
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(EcpError::from(e)),
        }
    }

    Err(EcpError::Protocol("timed out waiting for ECP-2 message".into()))
}

fn wait_for_challenge(
    ws: &mut WebSocket<TcpStream>,
    timeout: Duration,
    shutdown: &AtomicBool,
) -> Result<String, EcpError> {
    let deadline = Instant::now() + timeout;
    loop {
        let val = read_next_json(ws, deadline, shutdown)?;
        if let Some(challenge) = val.get("param-challenge").and_then(Value::as_str) {
            return Ok(challenge.to_string());
        }
    }
}

fn wait_for_response(
    ws: &mut WebSocket<TcpStream>,
    expected_response: &str,
    timeout: Duration,
    shutdown: &AtomicBool,
) -> Result<(), EcpError> {
    let deadline = Instant::now() + timeout;
    loop {
        let val = read_next_json(ws, deadline, shutdown)?;
        let resp = val.get("response").and_then(Value::as_str);
        if resp == Some(expected_response) {
            let status = val.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "200" {
                return Ok(());
            }
            let status_msg = val
                .get("status-msg")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            warn!("ECP-2 '{expected_response}' failed with status={status} ({status_msg})");
            return Err(EcpError::Protocol(format!(
                "'{expected_response}' rejected: status={status} ({status_msg})"
            )));
        }
    }
}
