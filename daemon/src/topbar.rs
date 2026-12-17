//! Top bar: the GNOME Shell extension behind `AppSettings::topbar`. hakod
//! writes it (sources in `daemon/topbar/`, built in) to
//! `$XDG_DATA_HOME/gnome-shell/extensions/<UUID>/` with the chosen theme and
//! turns it on or off with `gnome-extensions`. It runs inside GNOME Shell, so
//! it stays up when hakod stops; a hakod start rewrites changed files and
//! reloads it.

use crate::voice::output::run_timeout;
use anyhow::{bail, Context, Result};
use hako_core::topbar::{
    theme, TopbarPalette, TopbarSettings, TopbarState, TopbarStatus, SHELL_VERSIONS, UUID,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

const SOURCES: [(&str, &str); 5] = [
    ("extension.js", include_str!("../topbar/extension.js")),
    ("services.js", include_str!("../topbar/services.js")),
    ("island.js", include_str!("../topbar/island.js")),
    (
        "fetch-ai-usage.sh",
        include_str!("../topbar/fetch-ai-usage.sh"),
    ),
    (
        "fetch-codex-usage.py",
        include_str!("../topbar/fetch-codex-usage.py"),
    ),
];
const STYLESHEET: &str = include_str!("../topbar/stylesheet.css");
const COMMAND_WAIT: Duration = Duration::from_secs(10);
/// How often a `NeedsLogin` state is checked again (GNOME may not have
/// been on the bus yet when hakod started).
const RECHECK: Duration = Duration::from_secs(30);

/// Applies settings on its own thread (GNOME calls can take seconds) and
/// publishes what it found for `GetState`.
pub struct TopbarService {
    status: Arc<Mutex<TopbarStatus>>,
    tx: Option<mpsc::Sender<TopbarSettings>>,
}

impl TopbarService {
    /// Checks the desktop once; applies `initial` when it is on.
    pub fn start(initial: TopbarSettings) -> Self {
        let status = Arc::new(Mutex::new(TopbarStatus::default()));
        let (tx, rx) = mpsc::channel();
        let published = status.clone();
        let spawned = std::thread::Builder::new()
            .name("topbar".into())
            .spawn(move || run(&rx, &published, initial));
        if let Err(e) = spawned {
            warn!("top bar thread: {e}");
        }
        Self {
            status,
            tx: Some(tx),
        }
    }

    /// Never touches the desktop (tests).
    #[cfg(test)]
    pub fn idle() -> Self {
        Self {
            status: Arc::default(),
            tx: None,
        }
    }

    pub fn status(&self) -> TopbarStatus {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn apply(&self, settings: TopbarSettings) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(settings);
        }
    }
}

fn run(rx: &mpsc::Receiver<TopbarSettings>, status: &Mutex<TopbarStatus>, initial: TopbarSettings) {
    let unsupported = support().err();
    let mut current = initial;
    // Off at start: leave GNOME alone (the user may run it by hand).
    let mut pending = current.enabled;
    publish(status, unsupported.clone(), TopbarState::Off);
    loop {
        if pending {
            let state = match (&unsupported, extension_dir()) {
                (Some(_), _) => TopbarState::Off,
                (None, Some(dir)) => apply(&dir, &current),
                (None, None) => TopbarState::Problem("HOME is not set".into()),
            };
            publish(status, unsupported.clone(), state);
        }
        let waiting = matches!(lock_state(status), TopbarState::NeedsLogin);
        let next = if waiting {
            rx.recv_timeout(RECHECK)
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        match next {
            // Only the newest of a burst of edits matters.
            Ok(s) => {
                current = rx.try_iter().last().unwrap_or(s);
                pending = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => pending = true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn lock_state(status: &Mutex<TopbarStatus>) -> TopbarState {
    status.lock().map(|s| s.state.clone()).unwrap_or_default()
}

fn publish(status: &Mutex<TopbarStatus>, unsupported: Option<String>, state: TopbarState) {
    if let Ok(mut s) = status.lock() {
        *s = TopbarStatus { unsupported, state };
    }
}

/// `Err(why)` when this session cannot run the extension.
fn support() -> Result<(), String> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if !desktop.split(':').any(|d| d.eq_ignore_ascii_case("GNOME")) {
        let shown = if desktop.is_empty() {
            "unknown"
        } else {
            &desktop
        };
        return Err(format!("Needs GNOME Shell; this desktop is {shown}."));
    }
    let out = run_timeout(
        Command::new("gnome-shell").arg("--version"),
        None,
        true,
        COMMAND_WAIT,
    )
    .map_err(|e| format!("GNOME Shell's version is unknown: {e:#}"))?;
    let version = String::from_utf8_lossy(&out.stdout);
    let major = shell_major(&version);
    if major.is_some_and(|m| SHELL_VERSIONS.contains(&m)) {
        return Ok(());
    }
    let (first, last) = (SHELL_VERSIONS[0], SHELL_VERSIONS[SHELL_VERSIONS.len() - 1]);
    Err(format!(
        "Needs GNOME Shell {first} to {last}; this is {}.",
        version.trim()
    ))
}

/// 50 from "GNOME Shell 50.1".
fn shell_major(version: &str) -> Option<u32> {
    let number = version.trim().strip_prefix("GNOME Shell ")?;
    number.split('.').next()?.parse().ok()
}

/// `$XDG_DATA_HOME/gnome-shell/extensions/<UUID>`.
fn extension_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("gnome-shell/extensions").join(UUID))
}

fn apply(dir: &Path, s: &TopbarSettings) -> TopbarState {
    let result = if s.enabled {
        turn_on(dir, s)
    } else {
        turn_off().map(|()| TopbarState::Off)
    };
    result.unwrap_or_else(|e| {
        warn!("top bar: {e:#}");
        TopbarState::Problem(format!("{e:#}"))
    })
}

fn turn_on(dir: &Path, s: &TopbarSettings) -> Result<TopbarState> {
    let changed = install(dir, s)?;
    let Some(state) = shell_state()? else {
        // GNOME on Wayland sees a new extension only at the next login; it
        // starts then if it is in `enabled-extensions`.
        set_listed(true)?;
        return Ok(TopbarState::NeedsLogin);
    };
    if changed && state == "ACTIVE" {
        extensions(&["disable", UUID])?;
        wait_state(|st| st != "ACTIVE")?;
    }
    if changed || state != "ACTIVE" {
        extensions(&["enable", UUID])?;
        info!(
            "top bar enabled ({})",
            if changed { "updated" } else { "as is" }
        );
    }
    let state = wait_state(|st| st == "ACTIVE" || st == "ERROR")?;
    Ok(match state.as_str() {
        "ACTIVE" => TopbarState::Active,
        "ERROR" => TopbarState::Problem(
            "GNOME Shell could not start it; see journalctl --user -b /usr/bin/gnome-shell".into(),
        ),
        _ => TopbarState::Problem(format!(
            "GNOME Shell left it {state}. Are user extensions turned off in the Extensions app?"
        )),
    })
}

fn turn_off() -> Result<()> {
    match shell_state()? {
        Some(_) => extensions(&["disable", UUID]).map(drop),
        // Not loaded this session: keep it from starting at the next login.
        None => set_listed(false),
    }
}

/// Write every file whose content differs; true when one did.
fn install(dir: &Path, s: &TopbarSettings) -> Result<bool> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut changed = false;
    for (name, text) in render(s) {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).is_ok_and(|old| old == text) {
            continue;
        }
        hako_core::write_atomic(&path, &text)
            .with_context(|| format!("write {}", path.display()))?;
        if name.ends_with(".sh") || name.ends_with(".py") {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        changed = true;
    }
    Ok(changed)
}

/// Every file of the extension for these settings.
fn render(s: &TopbarSettings) -> Vec<(&'static str, String)> {
    let palette = &theme(&s.theme).palette;
    let mut files: Vec<_> = SOURCES.iter().map(|&(n, t)| (n, t.to_string())).collect();
    files.push(("metadata.json", metadata()));
    files.push(("stylesheet.css", stylesheet(palette)));
    files.push(("settings.json", settings_json(s, palette)));
    files
}

fn metadata() -> String {
    let versions: Vec<String> = SHELL_VERSIONS.iter().map(u32::to_string).collect();
    let doc = serde_json::json!({
        "uuid": UUID,
        "name": "hako top bar",
        "description": "CPU, RAM and GPU rings around the clock, with AI plan usage. Managed by hako.",
        "shell-version": versions,
        "version": 1,
    });
    format!("{doc:#}\n")
}

fn stylesheet(palette: &TopbarPalette) -> String {
    palette
        .slots()
        .iter()
        .fold(STYLESHEET.to_string(), |css, (name, hex)| {
            css.replace(&format!("@{name}@"), hex)
        })
}

fn settings_json(s: &TopbarSettings, palette: &TopbarPalette) -> String {
    let colors: serde_json::Map<String, serde_json::Value> = palette
        .slots()
        .iter()
        .map(|(name, hex)| ((*name).to_string(), (*hex).into()))
        .collect();
    let doc = serde_json::json!({
        "cpu": s.cpu,
        "memory": s.memory,
        "gpu": s.gpu,
        "ai_plans": s.ai_plans,
        "colors": colors,
    });
    format!("{doc:#}\n")
}

fn extensions(args: &[&str]) -> Result<String> {
    let out = run_timeout(
        Command::new("gnome-extensions").args(args),
        None,
        true,
        COMMAND_WAIT,
    )?;
    if !out.status.success() {
        bail!(
            "gnome-extensions {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The extension's state in the running GNOME Shell; `None` when this
/// session has not loaded it.
fn shell_state() -> Result<Option<String>> {
    let out = run_timeout(
        Command::new("gnome-extensions").args(["info", UUID]),
        None,
        true,
        COMMAND_WAIT,
    )?;
    if !out.status.success() {
        return Ok(None);
    }
    Ok(parse_state(&String::from_utf8_lossy(&out.stdout)))
}

fn parse_state(info: &str) -> Option<String> {
    info.lines()
        .find_map(|l| l.trim().strip_prefix("State:"))
        .map(|s| s.trim().to_string())
}

/// Poll until `done(state)` (5 s at most); returns the last state.
fn wait_state(done: impl Fn(&str) -> bool) -> Result<String> {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let state = shell_state()?.unwrap_or_default();
        if done(&state) || Instant::now() > until {
            return Ok(state);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Add the extension to (or drop it from) GNOME's `enabled-extensions`.
fn set_listed(on: bool) -> Result<()> {
    let out = run_timeout(
        Command::new("gsettings").args(["get", "org.gnome.shell", "enabled-extensions"]),
        None,
        true,
        COMMAND_WAIT,
    )?;
    if !out.status.success() {
        bail!("gsettings: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut list = parse_strv(&String::from_utf8_lossy(&out.stdout));
    if list.iter().any(|u| u == UUID) == on {
        return Ok(());
    }
    list.retain(|u| u != UUID);
    if on {
        list.push(UUID.into());
    }
    let value = format!(
        "[{}]",
        list.iter()
            .map(|u| format!("'{u}'"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let out = run_timeout(
        Command::new("gsettings").args(["set", "org.gnome.shell", "enabled-extensions", &value]),
        None,
        true,
        COMMAND_WAIT,
    )?;
    if !out.status.success() {
        bail!("gsettings: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// `['a@b', 'c@d']` or `@as []` as a list (extension UUIDs hold no quotes).
fn parse_strv(text: &str) -> Vec<String> {
    text.split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_stylesheet_slot_is_filled() {
        for t in &hako_core::topbar::THEMES {
            let css = stylesheet(&t.palette);
            assert!(!css.contains('@'), "{}: {css}", t.id);
            assert!(css.contains(t.palette.bg), "{}", t.id);
        }
    }

    #[test]
    fn files_carry_the_settings() {
        let s = TopbarSettings {
            enabled: true,
            theme: "paper".into(),
            gpu: false,
            ai_plans: true,
            ..TopbarSettings::default()
        };
        let files = render(&s);
        let get = |name: &str| &files.iter().find(|(n, _)| *n == name).unwrap().1;
        let settings: serde_json::Value = serde_json::from_str(get("settings.json")).unwrap();
        assert_eq!(settings["gpu"], false);
        assert_eq!(settings["ai_plans"], true);
        assert_eq!(settings["colors"]["track"], "#000000");
        let meta: serde_json::Value = serde_json::from_str(get("metadata.json")).unwrap();
        assert_eq!(meta["uuid"], UUID);
        assert_eq!(meta["shell-version"][0], "48");
    }

    #[test]
    fn install_writes_only_changes() {
        let dir = std::env::temp_dir().join(format!("hako-topbar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = TopbarSettings::default();
        assert!(install(&dir, &s).unwrap());
        assert!(!install(&dir, &s).unwrap());
        s.theme = "nord".into();
        assert!(install(&dir, &s).unwrap());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("fetch-ai-usage.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_gnome_output() {
        assert_eq!(shell_major("GNOME Shell 50.1\n"), Some(50));
        assert_eq!(shell_major("GNOME Shell 48.alpha"), Some(48));
        assert_eq!(shell_major("bash"), None);
        let info = "hako-topbar@hako\n  Name: hako top bar\n  Enabled: Yes\n  State: ACTIVE\n";
        assert_eq!(parse_state(info).as_deref(), Some("ACTIVE"));
        assert_eq!(parse_strv("@as []"), Vec::<String>::new());
        assert_eq!(parse_strv("['a@b', 'c@d']\n"), ["a@b", "c@d"]);
    }
}
