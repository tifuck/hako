//! Top bar (opt-in): a capsule around the GNOME Shell clock with CPU / RAM /
//! GPU rings and, optionally, AI plan usage. hakod installs and enables the
//! GNOME Shell extension (`daemon/src/topbar.rs`, sources in `daemon/topbar/`);
//! the UI edits [`TopbarSettings`] through `AppSettings::topbar`.

use serde::{Deserialize, Serialize};

/// The extension's UUID (its folder under `gnome-shell/extensions`).
pub const UUID: &str = "hako-topbar@hako";

/// GNOME Shell major versions the extension runs on (its metadata's
/// `shell-version`).
pub const SHELL_VERSIONS: [u32; 3] = [48, 49, 50];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TopbarSettings {
    pub enabled: bool,
    /// A [`THEMES`] id; empty means the first.
    pub theme: String,
    /// Rings shown in the capsule (the sheet always shows every one).
    pub cpu: bool,
    pub memory: bool,
    pub gpu: bool,
    /// Claude / Grok / ChatGPT / OpenRouter usage, read with the CLI logins
    /// already on this machine.
    pub ai_plans: bool,
}

impl Default for TopbarSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            theme: String::new(),
            cpu: true,
            memory: true,
            gpu: true,
            ai_plans: false,
        }
    }
}

/// What hakod last found the extension doing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopbarStatus {
    /// Why this desktop cannot show it; `None` when it can.
    pub unsupported: Option<String>,
    pub state: TopbarState,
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
pub const THEMES: [TopbarTheme; 7] = [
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
            muted: "#787c99",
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
];

/// The theme for a settings id; unknown or empty ids give the default.
pub fn theme(id: &str) -> &'static TopbarTheme {
    THEMES.iter().find(|t| t.id == id).unwrap_or(&THEMES[0])
}

/// Settings checks that are the caller's fault.
pub fn validate(s: &TopbarSettings) -> Result<(), String> {
    if !s.theme.is_empty() && !THEMES.iter().any(|t| t.id == s.theme) {
        let ids: Vec<_> = THEMES.iter().map(|t| t.id).collect();
        return Err(format!("top bar theme must be one of {}", ids.join(", ")));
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
                let ok = hex.len() == 7
                    && hex.starts_with('#')
                    && hex[1..].bytes().all(|b| b.is_ascii_hexdigit());
                assert!(ok, "{} {slot}: {hex}", t.id);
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
}
