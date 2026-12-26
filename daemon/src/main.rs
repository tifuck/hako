//! hakod — always-on device daemon.

mod drivers;
mod hid;
mod hotkeys;
mod hub;
mod ipc_server;
mod jarvis;
mod mixer;
mod net;
mod remap;
mod topbar;
mod voice;
mod worker;

use anyhow::Result;
use clap::Parser;
use hako_audio::latency::{run_latency_test, LatencyPath, LatencyTestOptions};
use hako_audio::AudioService;
use hako_core::config::{load_app_config, remove_stale_temp_files, ConfigPaths};
use hako_core::default_socket_path;
use hako_core::ipc::{audio_latency_samples, IpcRequest};
use hako_core::{read_json_frame_sync, write_json_frame_sync};
use hub::{DaemonHub, DISCOVERY_PERIOD, LOG_LEVELS};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "hakod", version, about = "hako device daemon")]
struct Cli {
    /// Reset PipeWire ChatMix/AUX graph and exit (uses running daemon if available)
    #[arg(long)]
    reset_audio: bool,

    /// Log level; default: `log_level` from config.toml, else info
    #[arg(long)]
    log_level: Option<String>,

    /// Override socket path
    #[arg(long)]
    socket: Option<std::path::PathBuf>,

    /// Print udev rules for every supported device and exit
    #[arg(long)]
    udev_rules: bool,

    /// Print the supported-device list (Markdown) and exit
    #[arg(long)]
    list_devices: bool,

    /// Report every connected HID device and what handles it, then exit
    #[arg(long)]
    diagnose: bool,

    /// Measure the latency the default processing chain (or a mixer path)
    /// adds over a direct link (software only, no device plays anything);
    /// exit 1 if over one quantum
    #[arg(long)]
    latency_test: bool,

    /// With --latency-test: `chain` (gate, EQ, compressor in one
    /// filter-chain) or `mixer` (a virtual input with that chain routed to a
    /// virtual output)
    #[arg(long, default_value = "chain", value_parser = ["chain", "mixer"], requires = "latency_test")]
    path: String,

    /// With --latency-test: the `node.latency` preset
    #[arg(long, default_value = "balanced", value_parser = ["low", "balanced", "safe"], requires = "latency_test")]
    latency: String,

    /// With --latency-test: seconds to measure
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=60), requires = "latency_test")]
    seconds: u32,
}

/// Blocking tasks still running after the teardown (a stuck discovery pass,
/// a request mid-flight) are left behind after this: the process exits.
const EXIT_WAIT: Duration = Duration::from_secs(2);

fn main() -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    // Held until the process is about to exit: a hakod started meanwhile
    // waits for this one instead of running alongside its leftovers.
    let mut daemon_lock = None;
    let result = runtime.block_on(run(&mut daemon_lock));
    runtime.shutdown_timeout(EXIT_WAIT);
    drop(daemon_lock);
    result
}

async fn run(daemon_lock: &mut Option<std::fs::File>) -> Result<()> {
    let cli = Cli::parse();
    if cli.udev_rules {
        print!("{}", drivers::udev_rules());
        return Ok(());
    }
    if cli.list_devices {
        print!("{}", drivers::device_list());
        return Ok(());
    }
    if cli.diagnose {
        print!("{}", drivers::diagnose()?);
        print!("{}", hotkeys::inputs::report(&remap::OWN_DEVICES));
        return Ok(());
    }
    let paths = ConfigPaths::xdg()?;
    // RUST_LOG, then --log-level, then the Settings page value.
    let configured = load_app_config(&paths)
        .map(|c| c.log_level)
        .unwrap_or_default();
    let level = cli.log_level.clone().unwrap_or_else(|| {
        if LOG_LEVELS.contains(&configured.as_str()) {
            configured
        } else {
            "info".into()
        }
    });
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&level));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let socket = cli.socket.unwrap_or_else(default_socket_path);

    if cli.reset_audio {
        return reset_audio_cli(&socket, &paths);
    }
    if cli.latency_test {
        let path = match cli.path.as_str() {
            "mixer" => LatencyPath::Mixer,
            _ => LatencyPath::Chain,
        };
        return latency_test_cli(&cli.latency, cli.seconds, path).await;
    }

    paths.ensure()?;
    info!("config root {}", paths.root.display());

    // Before anything is built: a stop signal from here on is held until the
    // select below, which tears down what was built (Hako_* nodes, default sink).
    let [interrupt, terminate, hangup, quit] = [
        SignalKind::interrupt(),
        SignalKind::terminate(),
        SignalKind::hangup(),
        SignalKind::quit(),
    ]
    .map(signal);
    let (mut interrupt, mut terminate, mut hangup, mut quit) =
        (interrupt?, terminate?, hangup?, quit?);

    // Bind IPC first so the UI can always connect even if HID discovery is
    // slow/stuck, and so a second daemon exits before touching any device.
    // One lock per user, whatever `--socket` says.
    let lock = default_socket_path().with_extension("lock");
    let (listener, held) = ipc_server::bind(&socket, &lock)?;
    *daemon_lock = Some(held);
    let socket_id = ipc_server::socket_identity(&socket)?;

    // Left by a daemon that died mid-write (a running process's stay).
    let stale = remove_stale_temp_files(&paths);
    if stale > 0 {
        info!(
            "removed {stale} stale temp file(s) under {}",
            paths.root.display()
        );
    }

    let hub = Arc::new(DaemonHub::new(paths));
    hub.serve_jarvis();

    let hub_disc = hub.clone();
    let discovery = tokio::spawn(async move {
        // Each pass is its own task: a panic in one (driver code) is logged
        // and the next pass still runs, instead of hotplug silently ending.
        // Detached, so aborting discovery at shutdown does not abort the
        // pass: its blocking opens would run on unseen; shutdown waits for it.
        let pass = |hub: Arc<DaemonHub>| async move {
            if let Err(e) = tokio::spawn(async move { hub.discover_once().await }).await {
                warn!("discovery pass crashed: {e}");
            }
        };
        // Discovery runs in the background so the socket is already accepting.
        pass(hub_disc.clone()).await;
        hub_disc.maybe_apply_last_profile().await;

        // Devices tick on their own worker threads; this only finds new ones.
        let mut interval = tokio::time::interval(DISCOVERY_PERIOD);
        // A pass that outlasted the period is not followed by catch-up passes.
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            pass(hub_disc.clone()).await;
        }
    });

    let server = ipc_server::serve(listener, hub.clone());
    tokio::pin!(server);
    let result = tokio::select! {
        _ = interrupt.recv() => Ok(()),
        _ = terminate.recv() => Ok(()),
        _ = hangup.recv() => Ok(()),
        _ = quit.recv() => Ok(()),
        result = &mut server => result,
    };

    info!("shutting down");
    discovery.abort();
    let _ = discovery.await;
    // A second stop signal skips the waits left, not the audio restore.
    let shutdown = hub.shutdown();
    tokio::pin!(shutdown);
    tokio::select! {
        () = &mut shutdown => {}
        _ = async {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
                _ = hangup.recv() => {}
                _ = quit.recv() => {}
            }
        } => {
            warn!("stop signal again: skipping the rest of the teardown");
            if let Err(e) = hub.audio.reset_all() {
                warn!("audio teardown: {e:#}");
            }
        }
    }
    if let Err(e) = ipc_server::remove_socket(&socket, socket_id) {
        warn!("socket cleanup: {e:#}");
    }
    result
}

/// Ctrl-C / SIGTERM / SIGHUP / SIGQUIT stop the run; it cleans up before
/// returning.
async fn latency_test_cli(preset: &str, seconds: u32, path: LatencyPath) -> Result<()> {
    let latency = audio_latency_samples(preset)
        .ok_or_else(|| anyhow::anyhow!("unknown latency preset {preset}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut quit = signal(SignalKind::quit())?;
    let flag = stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
            _ = hangup.recv() => {}
            _ = quit.recv() => {}
        }
        flag.store(true, Ordering::Relaxed);
    });
    let opts = LatencyTestOptions {
        latency,
        seconds,
        path,
    };
    let report = tokio::task::spawn_blocking(move || run_latency_test(&opts, &stop)).await??;
    print!("{report}");
    if report.verdict().is_err() {
        std::process::exit(1);
    }
    Ok(())
}

/// Longest the kill-switch waits for a running daemon before resetting itself.
const RESET_TIMEOUT: Duration = Duration::from_secs(15);

fn reset_audio_cli(socket: &std::path::Path, paths: &ConfigPaths) -> Result<()> {
    match reset_via_daemon(socket, RESET_TIMEOUT) {
        Ok(Some(v)) if v["ok"] == true => {
            println!("{v}");
            return Ok(());
        }
        // A live daemon (busy, or its reset partly failed): resetting here
        // would kill its mixer under it.
        Ok(Some(v)) => anyhow::bail!("daemon reset failed: {v}"),
        Ok(None) => {}
        // A wedged daemon must not leave the kill-switch stuck.
        Err(e) => warn!("daemon reset failed ({e:#}); resetting here"),
    }
    // No daemon: also remove line-in links an older version left behind.
    let audio = AudioService::new();
    let links = load_app_config(paths).and_then(|cfg| audio.remove_orphan_aux_links(&cfg.aux));
    reset_result(links, audio.reset_all())?;
    println!("{{\"ok\":true,\"local\":true}}");
    Ok(())
}

fn reset_result(links: Result<()>, reset: Result<()>) -> Result<()> {
    match (links, reset) {
        (Ok(()), result) => result,
        (Err(e), Ok(())) => anyhow::bail!("orphan AUX links: {e:#}"),
        (Err(e), Err(other)) => anyhow::bail!("orphan AUX links: {e:#}; audio reset: {other:#}"),
    }
}

/// The daemon's `ResetAudio` reply (also a failure it reports); `None` when
/// no daemon listens on `socket`. An error when it does not answer within
/// `timeout`.
fn reset_via_daemon(
    socket: &std::path::Path,
    timeout: Duration,
) -> Result<Option<serde_json::Value>> {
    let Ok(mut stream) = StdUnixStream::connect(socket) else {
        return Ok(None);
    };
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let req = IpcRequest {
        id: serde_json::json!(1),
        method: hako_core::ipc::Method::ResetAudio,
        params: serde_json::Value::Null,
    };
    write_json_frame_sync(&mut stream, &req)?;
    let v = read_json_frame_sync(&mut stream)?;
    Ok(Some(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn reset_reports_partial_and_combined_failures() {
        let links = || Err(anyhow::anyhow!("unreadable config"));
        assert!(reset_result(links(), Ok(())).is_err());
        let e = reset_result(links(), Err(anyhow::anyhow!("bad sink"))).unwrap_err();
        assert!(e.to_string().contains("unreadable config"));
        assert!(e.to_string().contains("bad sink"));
    }

    #[test]
    fn the_kill_switch_gives_up_on_a_daemon_that_hangs_and_reports_its_failure() {
        let dir = std::env::temp_dir().join(format!("hako-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("d.sock");
        let timeout = Duration::from_millis(200);
        assert!(
            reset_via_daemon(&sock, timeout).unwrap().is_none(),
            "no daemon"
        );

        let listener = UnixListener::bind(&sock).unwrap();
        // Accepted (backlog), never answered.
        assert!(reset_via_daemon(&sock, timeout).is_err());

        let daemon = std::thread::spawn(move || {
            drop(listener.accept().unwrap());
            for answer in [false, true] {
                let (mut s, _) = listener.accept().unwrap();
                let _: serde_json::Value = read_json_frame_sync(&mut s).unwrap();
                let reply = serde_json::json!({"id": 1, "ok": answer});
                write_json_frame_sync(&mut s, &reply).unwrap();
            }
        });
        // A failure it answers is its reply, not a reason to reset here.
        let failed = reset_via_daemon(&sock, Duration::from_secs(5)).unwrap();
        assert_eq!(failed.unwrap()["ok"], false);
        let reset = reset_via_daemon(&sock, Duration::from_secs(5)).unwrap();
        assert_eq!(reset.unwrap()["ok"], true);
        daemon.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
