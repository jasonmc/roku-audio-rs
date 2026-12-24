use std::net::IpAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use roku_audio::discovery::discover_roku;
use roku_audio::ecp::{probe_tcp, EcpConnection, EcpError};
use roku_audio::rtp::RTP_PORT;
use roku_audio::session::{run_audio_session, SessionConfig};

const MULTIROOM_TARGET_OBJECT: &str = "kodi_multiroom";
const RECONNECT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const TCP_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SSDP_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Parser)]
#[command(
    name = "roku-audio",
    version,
    about = "Roku Private Listening receiver streaming Opus RTP directly into PipeWire"
)]
struct Cli {
    /// Roku device IP address (discovered via SSDP if omitted)
    #[arg(long)]
    roku_ip: Option<IpAddr>,

    /// Audio/video sync delay advertised to Roku in RTCP VDLY (milliseconds)
    #[arg(long, default_value_t = 120)]
    sync_delay_ms: u32,

    /// Target jitter buffer depth (milliseconds)
    #[arg(long, default_value_t = 60)]
    jitter_ms: u32,

    /// PipeWire target node name (e.g. kodi_multiroom)
    #[arg(long, conflicts_with = "multiroom")]
    target_object: Option<String>,

    /// Convenience alias for --target-object kodi_multiroom
    #[arg(short = 'm', long = "multiroom")]
    multiroom: bool,

    /// Disable automatic reconnect loop on WebSocket disconnect
    #[arg(long)]
    no_reconnect: bool,

    /// Enable debug logging and periodic jitter/loss/rate-match telemetry
    #[arg(long)]
    debug: bool,
}

impl Cli {
    fn resolved_target_object(&self) -> Option<String> {
        if self.multiroom {
            Some(MULTIROOM_TARGET_OBJECT.to_string())
        } else {
            self.target_object.clone()
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let default_level = if cli.debug { "debug" } else { "info" };
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("roku_audio={default_level},{default_level}")));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    let shutdown = Arc::new(AtomicBool::new(false));
    if let Err(e) = signal_hook::flag::register(signal_hook::consts::SIGINT, Arc::clone(&shutdown))
    {
        error!("Failed to register SIGINT handler: {e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&shutdown))
    {
        error!("Failed to register SIGTERM handler: {e}");
        return ExitCode::FAILURE;
    }

    let target_object = cli.resolved_target_object();
    info!(
        "Starting roku-audio (sync_delay={}ms, jitter={}ms, target={}, reconnect={})",
        cli.sync_delay_ms,
        cli.jitter_ms,
        target_object.as_deref().unwrap_or("<default>"),
        !cli.no_reconnect
    );

    let roku_ip = match resolve_roku_ip(cli.roku_ip, cli.no_reconnect, &shutdown) {
        Some(ip) => ip,
        None => {
            if shutdown.load(Ordering::Relaxed) {
                info!("Shutdown requested during discovery; exiting cleanly");
                return ExitCode::SUCCESS;
            }
            error!("No Roku device found on the network");
            return ExitCode::FAILURE;
        }
    };

    loop {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        // Wait until Roku ECP port 8060 is reachable before attempting WebSocket handshake.
        if !probe_tcp(roku_ip, TCP_PROBE_TIMEOUT) {
            if cli.no_reconnect {
                error!("Roku at {roku_ip}:8060 is unreachable (--no-reconnect set)");
                return ExitCode::FAILURE;
            }
            info!("Roku at {roku_ip}:8060 is not reachable; retrying in 5s...");
            if !sleep_interruptible(RECONNECT_POLL_INTERVAL, &shutdown) {
                break;
            }
            continue;
        }

        // Start UDP RTP/RTCP receiver before requesting datagram output so initial packets aren't missed.
        let session_stop = Arc::new(AtomicBool::new(false));
        let session_cfg = SessionConfig {
            roku_ip,
            sync_delay_ms: cli.sync_delay_ms,
            jitter_ms: cli.jitter_ms,
            target_object: target_object.clone(),
            debug_stats: cli.debug,
        };
        let audio_handle = {
            let session_stop = Arc::clone(&session_stop);
            let shutdown = Arc::clone(&shutdown);
            match thread::Builder::new()
                .name("roku-audio-rtp".into())
                .spawn(move || {
                    if let Err(e) = run_audio_session(session_cfg, session_stop, shutdown) {
                        error!("Audio session error: {e}");
                    }
                }) {
                Ok(h) => h,
                Err(e) => {
                    error!("Failed to spawn RTP/RTCP thread: {e}");
                    return ExitCode::FAILURE;
                }
            }
        };

        let mut clean_remote_close = false;
        match EcpConnection::connect_and_start_audio(roku_ip, RTP_PORT, &shutdown) {
            Ok(mut conn) => match conn.run_until_disconnect(&shutdown) {
                Ok(()) => {
                    clean_remote_close = true;
                }
                Err(EcpError::Shutdown) => {}
                Err(e) => {
                    warn!("ECP-2 session ended: {e}");
                }
            },
            Err(EcpError::Shutdown) => {}
            Err(e) => {
                warn!("ECP-2 connection/handshake failed: {e}");
            }
        }

        // Tear down UDP/PipeWire audio session immediately so the DAC idles.
        session_stop.store(true, Ordering::Relaxed);
        let _ = audio_handle.join();

        if shutdown.load(Ordering::Relaxed) {
            info!("Shutdown complete");
            return ExitCode::SUCCESS;
        }

        if cli.no_reconnect {
            return if clean_remote_close {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }

        info!("Session disconnected; polling {roku_ip}:8060 every 5s to reconnect...");
        if !sleep_interruptible(RECONNECT_POLL_INTERVAL, &shutdown) {
            break;
        }
    }

    info!("Exited cleanly");
    ExitCode::SUCCESS
}

fn resolve_roku_ip(
    explicit: Option<IpAddr>,
    no_reconnect: bool,
    shutdown: &AtomicBool,
) -> Option<IpAddr> {
    if let Some(ip) = explicit {
        return Some(ip);
    }

    loop {
        if shutdown.load(Ordering::Relaxed) {
            return None;
        }
        match discover_roku(SSDP_DISCOVERY_TIMEOUT, shutdown) {
            Ok(Some(ip)) => return Some(ip),
            Ok(None) => {
                if no_reconnect || shutdown.load(Ordering::Relaxed) {
                    return None;
                }
                warn!("No Roku discovered via SSDP; retrying in 5s...");
                if !sleep_interruptible(RECONNECT_POLL_INTERVAL, shutdown) {
                    return None;
                }
            }
            Err(e) => {
                warn!("SSDP discovery error: {e}");
                if no_reconnect || shutdown.load(Ordering::Relaxed) {
                    return None;
                }
                if !sleep_interruptible(RECONNECT_POLL_INTERVAL, shutdown) {
                    return None;
                }
            }
        }
    }
}

/// Sleep for `duration`, waking promptly if `shutdown` becomes true.
/// Returns `true` if the full duration elapsed, `false` if interrupted by shutdown.
fn sleep_interruptible(duration: Duration, shutdown: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if shutdown.load(Ordering::Relaxed) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(200)));
    }
    !shutdown.load(Ordering::Relaxed)
}
