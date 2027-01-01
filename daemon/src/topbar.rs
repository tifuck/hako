//! Top bar: the GNOME Shell extension behind `AppSettings::topbar`. hakod
//! writes it (sources in `daemon/topbar/`, built in) to
//! `$XDG_DATA_HOME/gnome-shell/extensions/<UUID>/` with the chosen theme and
//! turns it on or off with `gnome-extensions`. It runs inside GNOME Shell, so
//! it stays up when hakod stops; a hakod start rewrites changed files and
//! reloads it.

mod conflicts;

use crate::voice::output::run_timeout;
use anyhow::{bail, Context, Result};
use hako_core::topbar::{
    colors, layout, TopbarConflict, TopbarSettings, TopbarState, TopbarStatus, SHELL_VERSIONS, UUID,
};
use std::collections::BTreeMap;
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
        "fetch-cli-usage.py",
        include_str!("../topbar/fetch-cli-usage.py"),
    ),
];
const STYLESHEET: &str = include_str!("../topbar/stylesheet.css");
const COMMAND_WAIT: Duration = Duration::from_secs(10);
/// Recheck pending logins and failed scans: GNOME may not have been on
/// the bus yet when hakod started.
const RECHECK: Duration = Duration::from_secs(30);

/// Applies settings on its own thread (GNOME calls can take seconds) and
/// publishes what it found for `GetState`.
pub struct TopbarService {
    status: Arc<Mutex<TopbarStatus>>,
    tx: Option<mpsc::Sender<Request>>,
}

enum Request {
    Apply(Box<TopbarSettings>),
    Check {
        disable: Option<String>,
        reply: mpsc::Sender<Result<Vec<TopbarConflict>>>,
    },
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
            let _ = tx.send(Request::Apply(Box::new(settings)));
        }
    }

    /// Serialized with installs/reloads; callers must not hold the config lock.
    pub fn check(&self, disable: Option<String>) -> Result<Vec<TopbarConflict>> {
        let (reply, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .context("Top bar is unavailable")?
            .send(Request::Check { disable, reply })
            .context("Top bar stopped")?;
        rx.recv().context("Top bar stopped")?
    }
}

fn run(rx: &mpsc::Receiver<Request>, status: &Mutex<TopbarStatus>, mut current: TopbarSettings) {
    let mut snapshot = TopbarStatus {
        unsupported: support().err(),
        ..Default::default()
    };
    // Off at start: leave GNOME alone until the page opens.
    let mut pending = current.enabled;
    loop {
        if pending && snapshot.unsupported.is_none() {
            // Also guard startup, a pending first login and a change between
            // the UI's check and installation. No check can block turning off.
            if !current.enabled || scan(&mut snapshot).is_ok_and(|list| list.is_empty()) {
                snapshot.state = match extension_dir() {
                    Some(dir) => apply(&dir, &current),
                    None => TopbarState::Problem("HOME is not set".into()),
                };
            }
        }
        *status.lock().unwrap() = snapshot.clone();
        let next = if current.enabled
            && (snapshot.state == TopbarState::NeedsLogin || snapshot.check_error.is_some())
        {
            rx.recv_timeout(RECHECK)
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        match next {
            Ok(Request::Apply(settings)) => {
                current = *settings;
                pending = true;
            }
            Ok(Request::Check { disable, reply }) => {
                let blocked = !snapshot.conflicts.is_empty() || snapshot.check_error.is_some();
                let result = check(&mut snapshot, disable.as_deref());
                pending = current.enabled
                    && blocked
                    && snapshot.check_error.is_none()
                    && snapshot.conflicts.is_empty();
                *status.lock().unwrap() = snapshot.clone();
                let _ = reply.send(result);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => pending = true,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn scan(status: &mut TopbarStatus) -> Result<Vec<TopbarConflict>> {
    let result = conflicts::scan().context("Could not check GNOME extensions");
    status.check_error = result.as_ref().err().map(|e| format!("{e:#}"));
    if let Ok(list) = &result {
        status.conflicts.clone_from(list);
    }
    result
}

fn check(status: &mut TopbarStatus, disable: Option<&str>) -> Result<Vec<TopbarConflict>> {
    if let Some(reason) = &status.unsupported {
        bail!("{reason}");
    }
    let Some(uuid) = disable else {
        return scan(status);
    };
    let shown = status.conflicts.clone();
    let current = scan(status)?;
    conflicts::disable(uuid, &shown, &current)?;
    let remaining = scan(status)?;
    if remaining.iter().any(|c| c.uuid == uuid) {
        bail!("GNOME still lists {uuid} as enabled. Check again in Extensions.");
    }
    Ok(remaining)
}

/// The user service can start before login and never inherit a desktop name.
/// Only reject a known non-GNOME desktop here. Before enabling, `scan` checks
/// the running Shell via `gnome-extensions` and can retry after login.
fn check_desktop(desktop: &str) -> Result<(), String> {
    if !desktop.is_empty() && !desktop.split(':').any(|d| d.eq_ignore_ascii_case("GNOME")) {
        return Err(format!("Needs GNOME Shell; this desktop is {desktop}."));
    }
    Ok(())
}

fn support() -> Result<(), String> {
    check_desktop(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default())?;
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

/// `$XDG_DATA_HOME/gnome-shell/extensions`.
fn extensions_root() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("gnome-shell/extensions"))
}

fn extension_dir() -> Option<PathBuf> {
    Some(extensions_root()?.join(UUID))
}

/// Hako's UUID is not proof of ownership. In particular, `write_atomic`
/// follows a dotfile symlink and would edit the linked project.
fn check_destination(dir: &Path) -> Result<()> {
    if dir.is_symlink() {
        bail!(
            "{} is a link. Move it before enabling hako's top bar.",
            dir.display()
        );
    }
    if !dir.try_exists()? || std::fs::read_dir(dir)?.next().is_none() {
        return Ok(());
    }
    let files = SOURCES.iter().map(|(name, _)| *name).chain([
        "metadata.json",
        "stylesheet.css",
        "settings.json",
    ]);
    for name in files {
        if dir.join(name).is_symlink() {
            bail!("Refusing to replace the link {}", dir.join(name).display());
        }
    }
    let meta = conflicts::small_file(&dir.join("metadata.json"))
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    if !meta.is_some_and(|m| m["uuid"] == UUID && m["name"] == "hako top bar") {
        bail!(
            "{} is not a hako installation. Move it before enabling the top bar.",
            dir.display()
        );
    }
    Ok(())
}

fn apply(dir: &Path, s: &TopbarSettings) -> TopbarState {
    let result = if s.enabled {
        turn_on(dir, s)
    } else {
        check_destination(dir)
            .and_then(|()| turn_off())
            .map(|()| TopbarState::Off)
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
        set_listed(UUID, true)?;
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
        None => set_listed(UUID, false),
    }
}

/// Write every file whose content differs; true when one did.
fn install(dir: &Path, s: &TopbarSettings) -> Result<bool> {
    // Startup also reads hand-edited TOML, without a SetConfig round trip.
    hako_core::topbar::validate(s).map_err(anyhow::Error::msg)?;
    check_destination(dir)?;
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
    let colors = colors(s);
    let mut files: Vec<_> = SOURCES.iter().map(|&(n, t)| (n, t.to_string())).collect();
    files.insert(0, ("metadata.json", metadata()));
    files.push(("stylesheet.css", stylesheet(s, &colors)));
    files.push(("settings.json", settings_json(s, &colors)));
    files
}

fn metadata() -> String {
    let versions: Vec<String> = SHELL_VERSIONS.iter().map(u32::to_string).collect();
    let doc = serde_json::json!({
        "uuid": UUID,
        "name": "hako top bar",
        "description": "System readings, history and optional AI plan usage around the clock. Managed by hako.",
        "shell-version": versions,
        "version": 1,
    });
    format!("{doc:#}\n")
}

fn stylesheet(s: &TopbarSettings, colors: &BTreeMap<&str, String>) -> String {
    let font = match s.font.as_str() {
        "sans" => "sans-serif",
        "serif" => "serif",
        _ => "\"Ubuntu Sans Mono\", monospace",
    };
    let mut css = STYLESHEET.replace("@font@", font);
    for (name, hex) in colors {
        css = css.replace(&format!("@{name}@"), hex);
    }
    for (name, ..) in hako_core::topbar::SIZES {
        let value = s.size(name);
        let text = if name == "size" {
            format!("0.{value}em")
        } else {
            value.to_string()
        };
        css = css.replace(&format!("@{name}@"), &text);
    }
    css
}

fn settings_json(s: &TopbarSettings, colors: &BTreeMap<&str, String>) -> String {
    let doc = serde_json::json!({
        "cpu": s.cpu,
        "memory": s.memory,
        "gpu": s.gpu,
        "ai_plans": s.ai_plans,
        "claude": s.claude,
        "grok": s.grok,
        "chatgpt": s.chatgpt,
        "alerts": s.alerts,
        "warn_at": s.warn_at,
        "crit_at": s.crit_at,
        "layout": layout(&s.layout).id,
        "sheet": s.dropdown().id,
        "clock": s.clock,
        "chart": s.chart,
        "details": s.details,
        "disk": s.disk,
        "network": s.network,
        "alert_rules": s.alert_rules,
        "colors": colors,
    });
    format!("{doc:#}\n")
}

fn extensions(args: &[&str]) -> Result<String> {
    let out = run_timeout(
        Command::new("gnome-extensions")
            .env("LC_ALL", "C")
            .args(args),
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
        Command::new("gnome-extensions")
            .env("LC_ALL", "C")
            .args(["info", UUID]),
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

fn listed() -> Result<Vec<String>> {
    extension_list("enabled-extensions")
}

fn extension_list(key: &str) -> Result<Vec<String>> {
    let out = run_timeout(
        Command::new("gsettings").args(["get", "org.gnome.shell", key]),
        None,
        true,
        COMMAND_WAIT,
    )?;
    if !out.status.success() {
        bail!("gsettings: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    parse_strv(&String::from_utf8_lossy(&out.stdout))
}

/// Add or remove only the requested UUID, keeping GNOME's other choices.
fn set_listed(uuid: &str, on: bool) -> Result<()> {
    let mut list = listed()?;
    if list.iter().any(|u| u == uuid) == on {
        return Ok(());
    }
    list.retain(|u| u != uuid);
    if on {
        list.push(uuid.into());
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
fn parse_strv(text: &str) -> Result<Vec<String>> {
    let text = text.trim();
    if matches!(text, "@as []" | "[]") {
        return Ok(Vec::new());
    }
    let invalid = || anyhow::anyhow!("Unexpected GNOME extension list");
    let body = text
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(invalid)?;
    body.split(',')
        .map(|part| {
            let id = part
                .trim()
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .filter(|id| valid_uuid(id))
                .ok_or_else(invalid)?;
            Ok(id.to_string())
        })
        .collect()
}

fn valid_uuid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && !id.starts_with(['-', '.'])
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"@._-".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_enable_request_is_refused_before_saving() {
        use crate::hub::tests::{close, hub};
        use hako_core::ipc::{IpcRequest, Method};

        let mut hub = hub("topbar-conflict");
        let (tx, rx) = mpsc::channel();
        hub.topbar.tx = Some(tx);
        let worker = std::thread::spawn(move || {
            let Ok(Request::Check {
                disable: None,
                reply,
            }) = rx.recv_timeout(COMMAND_WAIT)
            else {
                panic!("enable must check without disabling anything");
            };
            reply
                .send(Ok(vec![TopbarConflict {
                    name: "Island".into(),
                    uuid: "live-topbar-stats@local".into(),
                }]))
                .unwrap();
            rx
        });
        let got = hub
            .handle(IpcRequest {
                id: serde_json::json!(1),
                method: Method::SetConfig,
                params: serde_json::json!({"topbar": {"enabled": true}}),
            })
            .await;
        assert_eq!(got.error.unwrap().code, "conflict");
        assert!(worker.join().unwrap().try_recv().is_err());
        assert!(!hub.paths.config_toml.exists());
        close(hub);
    }

    #[test]
    fn every_stylesheet_slot_is_filled() {
        for t in &hako_core::topbar::THEMES {
            let s = TopbarSettings {
                theme: t.id.into(),
                ..TopbarSettings::default()
            };
            let css = stylesheet(&s, &colors(&s));
            assert!(!css.contains('@'), "{}: {css}", t.id);
            assert!(css.contains(t.palette.bg), "{}", t.id);
        }
    }

    #[test]
    fn custom_styles_reach_the_sheet_and_the_bar() {
        let s = TopbarSettings {
            theme: "custom".into(),
            custom_base: "paper".into(),
            custom_colors: [("bg".into(), "#fafbef".into())].into(),
            font: "serif".into(),
            sizing: [
                ("size".into(), 93),
                ("gap".into(), 17),
                ("sheet_radius".into(), 29),
            ]
            .into(),
            ..Default::default()
        };
        let css = stylesheet(&s, &colors(&s));
        for declaration in [
            "background-color: #fafbef;",
            "font-family: serif;",
            "font-size: 0.93em;",
            "spacing: 17px;",
            "border-radius: 29px;",
        ] {
            assert!(css.contains(declaration), "{declaration}");
        }
    }

    #[test]
    fn island_js_knows_every_layout() {
        let js = SOURCES.iter().find(|(n, _)| *n == "island.js").unwrap().1;
        for l in &hako_core::topbar::LAYOUTS {
            assert!(js.contains(&format!("    {}: {{metric:", l.id)), "{}", l.id);
        }
    }

    #[test]
    fn files_carry_the_settings() {
        let s = TopbarSettings {
            enabled: true,
            theme: "paper".into(),
            layout: "pillars".into(),
            sheet: "pulse".into(),
            network: true,
            disk: true,
            clock: "right".into(),
            chart: "line".into(),
            details: false,
            alert_rules: [(
                "gpu".into(),
                hako_core::topbar::AlertRule {
                    enabled: true,
                    warn_at: 60,
                    crit_at: 80,
                },
            )]
            .into(),
            gpu: false,
            ai_plans: true,
            grok: false,
            colors: [("cpu".to_string(), "#123456".to_string())].into(),
            warn_at: 70,
            ..TopbarSettings::default()
        };
        let files = render(&s);
        let get = |name: &str| &files.iter().find(|(n, _)| *n == name).unwrap().1;
        let settings: serde_json::Value = serde_json::from_str(get("settings.json")).unwrap();
        assert_eq!(settings["gpu"], false);
        assert_eq!(settings["ai_plans"], true);
        assert_eq!(settings["layout"], "pillars");
        assert_eq!(settings["sheet"], "pulse");
        assert_eq!(settings["clock"], "right");
        assert_eq!(settings["chart"], "line");
        assert_eq!(settings["details"], false);
        assert_eq!(settings["network"], true);
        assert_eq!(settings["disk"], true);
        assert_eq!(settings["alert_rules"]["gpu"]["crit_at"], 80);
        assert_eq!(settings["colors"]["track"], "#000000");
        assert_eq!(settings["colors"]["cpu"], "#123456");
        assert_eq!(settings["colors"]["claude"], "#df8a68");
        assert_eq!(settings["grok"], false);
        assert_eq!(settings["warn_at"], 70);
        assert_eq!(settings["alerts"], true);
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
        s.custom_colors.insert("bg".into(), "#fff;".into());
        assert!(install(&dir, &s).is_err());
        s.custom_colors.clear();
        assert!(!install(&dir, &s).unwrap());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("fetch-ai-usage.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn conflicting_directory_and_links_are_never_overwritten() {
        let root = std::env::temp_dir().join(format!("hako-clock-dir-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let dir = root.join(UUID);
        let source = root.join("custom");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("extension.js"), "original").unwrap();
        let s = TopbarSettings::default();
        assert!(install(&source, &s).is_err());
        std::os::unix::fs::symlink(&source, &dir).unwrap();
        assert!(install(&dir, &s).is_err());
        std::fs::remove_file(&dir).unwrap();
        install(&dir, &s).unwrap();
        std::fs::remove_file(dir.join("extension.js")).unwrap();
        std::os::unix::fs::symlink(source.join("extension.js"), dir.join("extension.js")).unwrap();
        assert!(install(&dir, &s).is_err());
        assert_eq!(
            std::fs::read_to_string(source.join("extension.js")).unwrap(),
            "original"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_desktop_at_boot_does_not_block_the_live_shell_check() {
        assert!(check_desktop("").is_ok());
        assert!(check_desktop("ubuntu:GNOME").is_ok());
        assert!(check_desktop("gnome").is_ok());
        assert_eq!(
            check_desktop("KDE").unwrap_err(),
            "Needs GNOME Shell; this desktop is KDE."
        );
    }

    #[test]
    fn parses_gnome_output() {
        assert_eq!(shell_major("GNOME Shell 50.1\n"), Some(50));
        assert_eq!(shell_major("GNOME Shell 48.alpha"), Some(48));
        assert_eq!(shell_major("bash"), None);
        let info = "hako-topbar@hako\n  Name: hako top bar\n  Enabled: Yes\n  State: ACTIVE\n";
        assert_eq!(parse_state(info).as_deref(), Some("ACTIVE"));
        assert_eq!(parse_strv("@as []").unwrap(), Vec::<String>::new());
        assert_eq!(parse_strv("['a@b', 'c@d']\n").unwrap(), ["a@b", "c@d"]);
        assert!(parse_strv("['a@b', broken]").is_err());
    }
}
