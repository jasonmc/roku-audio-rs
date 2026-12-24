use std::io;
use std::net::IpAddr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use clap::Parser;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use roku_audio::discovery::discover_roku;
use roku_audio::ecp::{
    run_reconnect_loop, sleep_interruptible, LoopExit, ReconnectConfig, ECP_PORT,
};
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

struct AudioSessionGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for AudioSessionGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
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

    let reconnect_cfg = ReconnectConfig {
        roku_ip,
        ecp_port: ECP_PORT,
        rtp_port: RTP_PORT,
        poll_interval: RECONNECT_POLL_INTERVAL,
        tcp_probe_timeout: TCP_PROBE_TIMEOUT,
        no_reconnect: cli.no_reconnect,
    };

    let exit = run_reconnect_loop(&reconnect_cfg, &shutdown, |reconnect_requested| {
        let stop = Arc::new(AtomicBool::new(false));
        let session_cfg = SessionConfig::new(
            roku_ip,
            cli.sync_delay_ms,
            cli.jitter_ms,
            target_object.clone(),
            cli.debug,
        );
        let stop_for_thread = Arc::clone(&stop);
        let shutdown_for_thread = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("roku-audio-rtp".into())
            .spawn(move || {
                if let Err(e) = run_audio_session(
                    session_cfg,
                    stop_for_thread,
                    shutdown_for_thread,
                    reconnect_requested,
                ) {
                    error!("Audio session error: {e}");
                }
            })
            .map_err(|e| io::Error::other(format!("failed to spawn RTP/RTCP thread: {e}")))?;

        Ok(AudioSessionGuard {
            stop,
            handle: Some(handle),
        })
    });

    match exit {
        LoopExit::Clean => {
            info!("Exited cleanly");
            ExitCode::SUCCESS
        }
        LoopExit::Error => ExitCode::FAILURE,
    }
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
