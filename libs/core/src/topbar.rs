//! Top bar (opt-in): a capsule around the GNOME Shell clock with CPU / RAM /
//! GPU, disk, network and, optionally, AI plan usage. hakod installs and enables the
//! GNOME Shell extension (`daemon/src/topbar.rs`, sources in `daemon/topbar/`);
//! the UI edits [`TopbarSettings`] through `AppSettings::topbar`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The extension's UUID (its folder under `gnome-shell/extensions`).
pub const UUID: &str = "hako-topbar@hako";

/// GNOME Shell major versions the extension runs on (its metadata's
/// `shell-version`).
pub const SHELL_VERSIONS: [u32; 3] = [48, 49, 50];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TopbarSettings {
    pub enabled: bool,
    /// A [`THEMES`] id, or `custom`; empty means the first.
    pub theme: String,
    /// Custom keeps its own base and overrides when a preset is selected.
    pub custom_base: String,
    pub custom_colors: BTreeMap<String, String>,
    /// A [`LAYOUTS`] id; empty means the first. Independent of the theme.
    pub layout: String,
    /// A [`LAYOUTS`] id; empty follows the bar.
    pub sheet: String,
    pub clock: String,
    pub chart: String,
    pub details: bool,
    pub font: String,
    /// Overrides of layout defaults, keyed by [`SIZES`].
    pub sizing: BTreeMap<String, u8>,
    /// Readings shown in the capsule (the sheet always shows every one).
    pub cpu: bool,
    pub memory: bool,
    pub gpu: bool,
    pub disk: bool,
    pub network: bool,
    /// Claude / Grok / ChatGPT plan usage, read through their CLIs
    /// (`claude`, `grok`, `codex`) with the logins already on this machine.
    pub ai_plans: bool,
    /// Plans shown in the capsule, like `cpu` (only with `ai_plans`).
    pub claude: bool,
    pub grok: bool,
    pub chatgpt: bool,
    /// Colours that replace the theme's, by [`COLOR_KEYS`] id, as `#rrggbb`.
    pub colors: BTreeMap<String, String>,
    /// Tint readings at `warn_at` / `crit_at` percent and above with the
    /// `warn` / `crit` colours; off keeps every reading its own colour.
    pub alerts: bool,
    pub warn_at: u8,
    pub crit_at: u8,
    /// Missing entries follow the shared thresholds; `alerts` gates all rules.
    pub alert_rules: BTreeMap<String, AlertRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertRule {
    pub enabled: bool,
    pub warn_at: u8,
    pub crit_at: u8,
}

impl Default for TopbarSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            theme: String::new(),
            custom_base: String::new(),
            custom_colors: BTreeMap::new(),
            layout: String::new(),
            sheet: String::new(),
            clock: "auto".into(),
            chart: "auto".into(),
            details: true,
            font: "mono".into(),
            sizing: BTreeMap::new(),
            disk: false,
            network: false,
            alert_rules: BTreeMap::new(),
            claude: true,
            grok: true,
            chatgpt: true,
            colors: BTreeMap::new(),
            alerts: true,
            warn_at: 80,
            crit_at: 95,
            cpu: true,
            memory: true,
            gpu: true,
            ai_plans: false,
        }
    }
}

/// An enabled extension that may try to move or replace the same GNOME clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopbarConflict {
    pub uuid: String,
    pub name: String,
}

/// What hakod last found the extension doing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopbarStatus {
    /// Why this desktop cannot show it; `None` when it can.
    pub unsupported: Option<String>,
    pub state: TopbarState,
    #[serde(default)]
    pub conflicts: Vec<TopbarConflict>,
    /// An unavailable extension list is not an all-clear.
    #[serde(default)]
    pub check_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TopbarState {
    #[default]
    Off,
    Active,
    /// Installed, but this login session has not seen it yet (GNOME on
    /// Wayland only discovers new extensions at login).
    NeedsLogin,
    /// GNOME reported an error, or installing failed.
    Problem(String),
}

/// Hex colours of one theme. Each field is a `@name@` slot in
/// `stylesheet.css`; the ring and chart colours also go to `settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopbarPalette {
    pub bg: &'static str,
    pub border: &'static str,
    pub border_open: &'static str,
    pub hover: &'static str,
    pub raised: &'static str,
    pub text: &'static str,
    pub value: &'static str,
    pub sub: &'static str,
    pub muted: &'static str,
    pub faint: &'static str,
    /// Unfilled ring and chart baseline, drawn faint.
    pub track: &'static str,
    pub cpu: &'static str,
    pub memory: &'static str,
    pub gpu: &'static str,
    pub network: &'static str,
    pub disk: &'static str,
    pub warn: &'static str,
    pub crit: &'static str,
}

impl TopbarPalette {
    pub fn slots(&self) -> [(&'static str, &'static str); 18] {
        [
            ("bg", self.bg),
            ("border", self.border),
            ("border_open", self.border_open),
            ("hover", self.hover),
            ("raised", self.raised),
            ("text", self.text),
            ("value", self.value),
            ("sub", self.sub),
            ("muted", self.muted),
            ("faint", self.faint),
            ("track", self.track),
            ("cpu", self.cpu),
            ("memory", self.memory),
            ("gpu", self.gpu),
            ("network", self.network),
            ("disk", self.disk),
            ("warn", self.warn),
            ("crit", self.crit),
        ]
    }
}

pub struct TopbarTheme {
    /// Stored in `config.toml`; never rename.
    pub id: &'static str,
    pub label: &'static str,
    pub palette: TopbarPalette,
}

/// The first theme is the default.
pub const THEMES: [TopbarTheme; 9] = [
    TopbarTheme {
        id: "island",
        label: "Island",
        palette: TopbarPalette {
            bg: "#111318",
            border: "#2b2e36",
            border_open: "#4a4e5a",
            hover: "#22252c",
            raised: "#1d2026",
            text: "#f2f3f5",
            value: "#d4d7dd",
            sub: "#a3a8b1",
            muted: "#8d929c",
            faint: "#6c717b",
            track: "#ffffff",
            cpu: "#6ed8ff",
            memory: "#b8a0ff",
            gpu: "#ff8b6a",
            network: "#72e2ae",
            disk: "#f4c96b",
            warn: "#f6c85f",
            crit: "#ff756b",
        },
    },
    TopbarTheme {
        id: "nord",
        label: "Nord",
        palette: TopbarPalette {
            bg: "#2e3440",
            border: "#3b4252",
            border_open: "#4c566a",
            hover: "#3b4252",
            raised: "#3b4252",
            text: "#eceff4",
            value: "#e5e9f0",
            sub: "#d8dee9",
            muted: "#9aa3b5",
            faint: "#7b869a",
            track: "#ffffff",
            cpu: "#88c0d0",
            memory: "#b48ead",
            gpu: "#d08770",
            network: "#a3be8c",
            disk: "#ebcb8b",
            warn: "#ebcb8b",
            crit: "#bf616a",
        },
    },
    TopbarTheme {
        id: "dracula",
        label: "Dracula",
        palette: TopbarPalette {
            bg: "#282a36",
            border: "#44475a",
            border_open: "#6272a4",
            hover: "#343746",
            raised: "#343746",
            text: "#f8f8f2",
            value: "#e9e9e4",
            sub: "#c4c6d4",
            muted: "#9ea3c0",
            faint: "#6272a4",
            track: "#ffffff",
            cpu: "#8be9fd",
            memory: "#bd93f9",
            gpu: "#ffb86c",
            network: "#50fa7b",
            disk: "#f1fa8c",
            warn: "#f1fa8c",
            crit: "#ff5555",
        },
    },
    TopbarTheme {
        id: "mocha",
        label: "Mocha",
        palette: TopbarPalette {
            bg: "#1e1e2e",
            border: "#313244",
            border_open: "#45475a",
            hover: "#313244",
            raised: "#313244",
            text: "#cdd6f4",
            value: "#bac2de",
            sub: "#a6adc8",
            muted: "#9399b2",
            faint: "#7f849c",
            track: "#ffffff",
            cpu: "#89dceb",
            memory: "#cba6f7",
            gpu: "#fab387",
            network: "#a6e3a1",
            disk: "#f9e2af",
            warn: "#f9e2af",
            crit: "#f38ba8",
        },
    },
    TopbarTheme {
        id: "gruvbox",
        label: "Gruvbox",
        palette: TopbarPalette {
            bg: "#282828",
            border: "#3c3836",
            border_open: "#504945",
            hover: "#3c3836",
            raised: "#32302f",
            text: "#fbf1c7",
            value: "#ebdbb2",
            sub: "#d5c4a1",
            muted: "#a89984",
            faint: "#7c6f64",
            track: "#ffffff",
            cpu: "#83a598",
            memory: "#d3869b",
            gpu: "#fe8019",
            network: "#b8bb26",
            disk: "#fabd2f",
            warn: "#fabd2f",
            crit: "#fb4934",
        },
    },
    TopbarTheme {
        id: "tokyo-night",
        label: "Tokyo Night",
        palette: TopbarPalette {
            bg: "#1a1b26",
            border: "#292e42",
            border_open: "#3b4261",
            hover: "#24283b",
            raised: "#24283b",
            text: "#c0caf5",
            value: "#a9b1d6",
            sub: "#9aa5ce",
            muted: "#8084a1",
            faint: "#565f89",
            track: "#ffffff",
            cpu: "#7dcfff",
            memory: "#bb9af7",
            gpu: "#ff9e64",
            network: "#9ece6a",
            disk: "#e0af68",
            warn: "#e0af68",
            crit: "#f7768e",
        },
    },
    TopbarTheme {
        id: "paper",
        label: "Paper",
        palette: TopbarPalette {
            bg: "#f6f7f9",
            border: "#d9dce2",
            border_open: "#b4b9c3",
            hover: "#e6e8ec",
            raised: "#eceef1",
            text: "#16181d",
            value: "#2b2f36",
            sub: "#4a505a",
            muted: "#646a75",
            faint: "#8a909b",
            track: "#000000",
            cpu: "#0284c7",
            memory: "#7c3aed",
            gpu: "#ea580c",
            network: "#059669",
            disk: "#ca8a04",
            warn: "#b45309",
            crit: "#dc2626",
        },
    },
    TopbarTheme {
        id: "lagoon",
        label: "Lagoon",
        palette: TopbarPalette {
            bg: "#072528",
            border: "#245054",
            border_open: "#52dbc0",
            hover: "#143e42",
            raised: "#103338",
            text: "#edfff7",
            value: "#c0f6e9",
            sub: "#aad1cb",
            muted: "#90bab5",
            faint: "#769c9c",
            track: "#adf5e5",
            cpu: "#5de4c7",
            memory: "#d2ee79",
            gpu: "#6dc6ff",
            network: "#f5b1db",
            disk: "#a6aaff",
            warn: "#ffcb70",
            crit: "#ff8878",
        },
    },
    TopbarTheme {
        id: "linen",
        label: "Linen",
        palette: TopbarPalette {
            bg: "#fff6e5",
            border: "#d9cbb7",
            border_open: "#905039",
            hover: "#f3e3c9",
            raised: "#f8ecd6",
            text: "#302720",
            value: "#49342a",
            sub: "#624a3e",
            muted: "#755c4a",
            faint: "#926f5c",
            track: "#50351e",
            cpu: "#a03928",
            memory: "#006e65",
            gpu: "#785399",
            network: "#365892",
            disk: "#a3640e",
            warn: "#935000",
            crit: "#b0153c",
        },
    },
];

/// The theme for a settings id; unknown or empty ids give the default.
pub fn theme(id: &str) -> &'static TopbarTheme {
    THEMES.iter().find(|t| t.id == id).unwrap_or(&THEMES[0])
}

/// How the capsule and its sheet arrange the same readings (`island.js`
/// `LAYOUTS` has the same ids).
pub struct TopbarLayout {
    /// Stored in `config.toml`; never rename.
    pub id: &'static str,
    pub label: &'static str,
    /// One line for the picker.
    pub blurb: &'static str,
}

/// The first layout is the default.
pub const LAYOUTS: [TopbarLayout; 6] = [
    TopbarLayout {
        id: "island",
        label: "Island",
        blurb: "Rings around the clock; big rings and charts in two columns",
    },
    TopbarLayout {
        id: "meters",
        label: "Meters",
        blurb: "Numbers over level bars; one column of labelled bars",
    },
    TopbarLayout {
        id: "ticker",
        label: "Ticker",
        blurb: "Clock first, then named readings; a table with a trace per line",
    },
    TopbarLayout {
        id: "pillars",
        label: "Pillars",
        blurb: "Level columns, no numbers; a board of large figures",
    },
    TopbarLayout {
        id: "pulse",
        label: "Pulse",
        blurb: "Live traces with numbers; a stack of wide history charts",
    },
    TopbarLayout {
        id: "segments",
        label: "Segments",
        blurb: "LED strips without numbers; a bank of segmented meters",
    },
];

/// Readings whose colour can be changed: `(id, label)`. The id is a
/// [`TopbarPalette`] slot or a plan id.
pub const COLOR_KEYS: [(&str, &str); 10] = [
    ("cpu", "CPU"),
    ("memory", "RAM"),
    ("gpu", "GPU"),
    ("network", "Network"),
    ("disk", "Disk"),
    ("claude", "Claude"),
    ("grok", "Grok"),
    ("chatgpt", "ChatGPT"),
    ("warn", "Warning"),
    ("crit", "Critical"),
];

pub const SURFACES: [(&str, &str); 10] = [
    ("bg", "Background"),
    ("raised", "Panels"),
    ("hover", "Hover"),
    ("border", "Border"),
    ("border_open", "Open border"),
    ("track", "Tracks"),
    ("text", "Text"),
    ("value", "Values"),
    ("sub", "Details"),
    ("muted", "Captions"),
];

pub const CLOCKS: [(&str, &str); 4] = [
    ("auto", "Layout default"),
    ("left", "Left"),
    ("center", "Middle"),
    ("right", "Right"),
];
pub const CHARTS: [(&str, &str); 3] = [
    ("auto", "Layout default"),
    ("line", "Lines"),
    ("area", "Filled"),
];
pub const FONTS: [(&str, &str); 3] = [
    ("mono", "Monospace"),
    ("sans", "Sans serif"),
    ("serif", "Serif"),
];

/// CSS slots in pixels, except `size` (percent of the panel font).
pub const SIZES: [(&str, &str, u8, u8); 6] = [
    ("bar_radius", "Bar corners", 0, 24),
    ("gap", "Reading gap", 2, 18),
    ("sheet_radius", "Dropdown corners", 0, 30),
    ("padding", "Dropdown padding", 8, 28),
    ("border_width", "Border width", 0, 3),
    ("size", "Bar numbers", 75, 95),
];

impl TopbarSettings {
    pub fn dropdown(&self) -> &'static TopbarLayout {
        layout(if self.sheet.is_empty() {
            &self.layout
        } else {
            &self.sheet
        })
    }

    pub fn size(&self, key: &str) -> u8 {
        let bar = layout(&self.layout).id;
        let sheet = self.dropdown().id;
        self.sizing.get(key).copied().unwrap_or(match key {
            "bar_radius" => match bar {
                "ticker" | "segments" => 4,
                "meters" | "pulse" => 9,
                _ => 16,
            },
            "gap" => match bar {
                "pillars" => 4,
                "segments" => 6,
                "ticker" => 12,
                _ => 10,
            },
            "sheet_radius" => match sheet {
                "ticker" | "segments" => 8,
                "island" => 22,
                _ => 16,
            },
            "padding" => {
                if matches!(sheet, "ticker" | "segments") {
                    12
                } else {
                    18
                }
            }
            "border_width" => 1,
            "size" => {
                if bar == "meters" {
                    80
                } else {
                    85
                }
            }
            _ => 0,
        })
    }

    pub fn rule(&self, key: &str) -> AlertRule {
        self.alert_rules.get(key).copied().unwrap_or(AlertRule {
            enabled: true,
            warn_at: self.warn_at,
            crit_at: self.crit_at,
        })
    }
}

/// Plan colours, the same in every theme.
const PLAN_COLORS: [(&str, &str); 3] = [
    ("claude", "#df8a68"),
    ("grok", "#63d7fa"),
    ("chatgpt", "#6fdaa9"),
];

/// Every colour the extension uses: the theme's palette and the plan
/// colours, with the user's [`TopbarSettings::colors`] on top.
pub fn colors(s: &TopbarSettings) -> BTreeMap<&'static str, String> {
    let custom = s.theme == "custom";
    let base = if custom { &s.custom_base } else { &s.theme };
    let mut out: BTreeMap<&'static str, String> = theme(base)
        .palette
        .slots()
        .into_iter()
        .chain(PLAN_COLORS)
        .map(|(k, v)| (k, v.to_string()))
        .collect();
    if custom {
        for (key, _) in SURFACES {
            if let Some(hex) = s.custom_colors.get(key) {
                out.insert(key, hex.clone());
            }
        }
    }
    for (key, _) in COLOR_KEYS {
        if let Some(hex) = s.colors.get(key) {
            out.insert(key, hex.clone());
        }
    }
    out
}

fn is_hex(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

/// The layout for a settings id; unknown or empty ids give the default.
pub fn layout(id: &str) -> &'static TopbarLayout {
    LAYOUTS.iter().find(|l| l.id == id).unwrap_or(&LAYOUTS[0])
}

/// Settings checks that are the caller's fault.
pub fn validate(s: &TopbarSettings) -> Result<(), String> {
    let preset = |id: &str| id.is_empty() || THEMES.iter().any(|t| t.id == id);
    if !(preset(&s.theme) || s.theme == "custom") || !preset(&s.custom_base) {
        return Err("unknown top bar theme or custom base".into());
    }
    for id in [&s.layout, &s.sheet] {
        if !id.is_empty() && !LAYOUTS.iter().any(|l| l.id == id) {
            return Err(format!("unknown top bar layout: {id}"));
        }
    }
    for (key, options) in [
        (&s.clock, CLOCKS.as_slice()),
        (&s.font, FONTS.as_slice()),
        (&s.chart, CHARTS.as_slice()),
    ] {
        if !options.iter().any(|(id, _)| id == key) {
            return Err(format!("unknown top bar style: {key}"));
        }
    }
    for (key, value) in &s.sizing {
        if !SIZES
            .iter()
            .any(|&(id, _, lo, hi)| id == key && (lo..=hi).contains(value))
        {
            return Err(format!("invalid top bar size: {key} = {value}"));
        }
    }
    for (map, keys) in [
        (&s.colors, COLOR_KEYS.as_slice()),
        (&s.custom_colors, SURFACES.as_slice()),
    ] {
        for (key, hex) in map {
            if !keys.iter().any(|(k, _)| k == key) {
                return Err(format!("top bar has no colour named {key}"));
            }
            if !is_hex(hex) {
                return Err(format!("top bar colour {key} must be #rrggbb, not {hex}"));
            }
        }
    }
    let thresholds = |warn: u8, crit: u8| warn >= 1 && warn < crit && crit <= 100;
    if !thresholds(s.warn_at, s.crit_at) {
        return Err("top bar alerts need 1 <= warning < critical <= 100".into());
    }
    for (key, rule) in &s.alert_rules {
        if !COLOR_KEYS
            .iter()
            .any(|(k, _)| k == key && !matches!(*k, "network" | "warn" | "crit"))
            || !thresholds(rule.warn_at, rule.crit_at)
        {
            return Err(format!("invalid top bar alert rule for {key}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_have_unique_ids_and_hex_colours() {
        let mut ids: Vec<_> = THEMES.iter().map(|t| t.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), THEMES.len());
        for t in &THEMES {
            for (slot, hex) in t.palette.slots() {
                assert!(is_hex(hex), "{} {slot}: {hex}", t.id);
            }
        }
        assert_eq!(theme("").id, "island");
        assert_eq!(theme("nope").id, "island");
    }

    #[test]
    fn unknown_themes_are_refused() {
        let mut s = TopbarSettings::default();
        assert!(validate(&s).is_ok());
        s.theme = "nord".into();
        assert!(validate(&s).is_ok());
        s.theme = "neon".into();
        assert!(validate(&s).is_err());
    }

    #[test]
    fn layouts_have_unique_ids_and_unknown_ones_are_refused() {
        let mut ids: Vec<_> = LAYOUTS.iter().map(|l| l.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), LAYOUTS.len());
        assert_eq!(layout("").id, "island");
        assert_eq!(layout("nope").id, "island");
        let mut s = TopbarSettings {
            layout: "ticker".into(),
            ..TopbarSettings::default()
        };
        assert!(validate(&s).is_ok());
        s.layout = "grid".into();
        assert!(validate(&s).is_err());
    }

    #[test]
    fn every_colour_key_has_a_default_and_overrides_win() {
        let mut s = TopbarSettings::default();
        let base = colors(&s);
        for (key, _) in COLOR_KEYS {
            assert!(base.contains_key(key), "{key}");
        }
        s.colors.insert("cpu".into(), "#123456".into());
        assert_eq!(colors(&s)["cpu"], "#123456");
        assert_eq!(colors(&s)["memory"], base["memory"]);
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn bad_colours_and_thresholds_are_refused() {
        let mut s = TopbarSettings::default();
        s.colors.insert("bg".into(), "#000000".into());
        assert!(validate(&s).is_err());
        s.colors = [("cpu".to_string(), "red".to_string())].into();
        assert!(validate(&s).is_err());
        s.colors.clear();
        s.warn_at = 95;
        assert!(validate(&s).is_err());
        s.warn_at = 0;
        s.crit_at = 50;
        assert!(validate(&s).is_err());
        s.warn_at = 40;
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn custom_palette_survives_switching_and_layout_sizes_follow_the_sheet() {
        let mut s = TopbarSettings {
            theme: "custom".into(),
            custom_base: "paper".into(),
            layout: "segments".into(),
            ..Default::default()
        };
        s.custom_colors.insert("bg".into(), "#ffeedd".into());
        s.sizing.insert("gap".into(), 7);
        assert_eq!(colors(&s)["bg"], "#ffeedd");
        assert_eq!(colors(&s)["track"], "#000000");
        assert_eq!(s.dropdown().id, "segments");
        let radius = s.size("sheet_radius");
        s.sheet = "island".into();
        assert_ne!(s.size("sheet_radius"), radius);
        assert_eq!(s.size("gap"), 7);
        s.theme = "nord".into();
        assert_eq!(colors(&s)["bg"], theme("nord").palette.bg);
        s.theme = "custom".into();
        assert_eq!(colors(&s)["bg"], "#ffeedd");
        assert!(validate(&s).is_ok());
        let saved = toml::to_string(&s).unwrap();
        assert_eq!(toml::from_str::<TopbarSettings>(&saved).unwrap(), s);
    }

    #[test]
    fn reject_invalid_style_and_alert_overrides() {
        for input in [
            r##"{"custom_colors":{"bg":"#ffffff;"}}"##,
            r#"{"font":"sans;"}"#,
            r#"{"sheet":"grid"}"#,
            r#"{"chart":"unknown"}"#,
            r#"{"custom_base":"custom"}"#,
            r#"{"clock":"top"}"#,
            r#"{"sizing":{"padding":29}}"#,
            r#"{"sizing":{"other":1}}"#,
            r#"{"alert_rules":{"cpu":{"enabled":true,"warn_at":75,"crit_at":75}}}"#,
            r#"{"alert_rules":{"network":{"enabled":false,"warn_at":10,"crit_at":90}}}"#,
        ] {
            assert!(
                validate(&serde_json::from_str(input).unwrap()).is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn older_settings_get_the_new_defaults() {
        let s: TopbarSettings =
            serde_json::from_str(r#"{"enabled": true, "theme": "nord"}"#).unwrap();
        assert!(s.claude && s.alerts);
        assert_eq!((s.warn_at, s.crit_at), (80, 95));
        assert!(validate(&s).is_ok());
    }
}
