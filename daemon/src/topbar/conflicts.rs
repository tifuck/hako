//! GNOME has no registry of extensions that own the clock. Check enabled
//! extensions only, including ones installed since this session started.

use super::{
    check_destination, extension_list, extensions, extensions_root, listed, set_listed, UUID,
};
use anyhow::{bail, Result};
use hako_core::topbar::TopbarConflict;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub(super) fn scan() -> Result<Vec<TopbarConflict>> {
    let mut roots = Vec::new();
    if let Some(root) = extensions_root() {
        check_destination(&root.join(UUID))?;
        roots.push(root);
    }
    let enabled = extensions(&["list", "--enabled"])?;
    let mut pending = listed()?;
    let disabled = extension_list("disabled-extensions")?;
    pending.retain(|id| !disabled.contains(id));
    let system = std::env::var_os("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    roots.extend(
        std::env::split_paths(&system)
            .filter(|p| p.is_absolute())
            .map(|p| p.join("gnome-shell/extensions")),
    );
    Ok(detect(&enabled, &pending, &roots))
}

fn detect(enabled: &str, pending: &[String], roots: &[PathBuf]) -> Vec<TopbarConflict> {
    let ids: BTreeSet<_> = enabled
        .lines()
        .chain(pending.iter().map(String::as_str))
        .collect();
    ids.into_iter()
        .filter_map(|uuid| {
            if uuid == UUID || !super::valid_uuid(uuid) {
                return None;
            }
            let dir = roots
                .iter()
                .map(|root| root.join(uuid))
                .find(|dir| dir.join("metadata.json").is_file());
            // GNOME may retain the UUID of an uninstalled extension for years.
            if dir.is_none() && !enabled.lines().any(|id| id == uuid) {
                return None;
            }
            let meta = dir
                .as_ref()
                .and_then(|p| small_file(&p.join("metadata.json")))
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            let field = |key: &str| {
                meta.as_ref()
                    .and_then(|m| m.get(key)?.as_str())
                    .unwrap_or("")
            };
            let name = field("name")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let name = if name.is_empty() {
                uuid.to_string()
            } else {
                name.chars().take(80).collect()
            };
            if !clock_owner(uuid, &name, field("description")) {
                // Custom extensions may have opaque names. A plain reference to
                // the clock (e.g. to read it) isn't evidence of moving it.
                let js = small_file(&dir?.join("extension.js"))?;
                if !js.contains("dateMenu")
                    || !js.contains("_centerBox")
                    || !(js.contains("remove_child(") || js.contains("insert_child_at_index("))
                {
                    return None;
                }
            }
            Some(TopbarConflict {
                uuid: uuid.into(),
                name,
            })
        })
        .collect()
}

pub(super) fn small_file(path: &Path) -> Option<String> {
    let info = path.symlink_metadata().ok()?;
    if !info.is_file() || info.len() > 256 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn clock_owner(uuid: &str, name: &str, description: &str) -> bool {
    if matches!(
        uuid,
        "live-topbar-stats@local" | "dash-to-panel@jderose9.github.com"
    ) {
        return true;
    }
    let id = uuid.split('@').next().unwrap_or_default();
    let label = format!("{id}:{name}")
        .to_ascii_lowercase()
        .replace(['-', '_', ' '], "");
    if [
        "topbarstats",
        "moveclock",
        "clockoverride",
        "clockposition",
        "clockreplacement",
    ]
    .iter()
    .any(|s| label.contains(s))
    {
        return true;
    }
    let desc = description.to_ascii_lowercase();
    if desc.contains("around the clock")
        && ["ring", "capsule", "top bar", "panel"]
            .iter()
            .any(|word| desc.contains(word))
    {
        return true;
    }
    [
        "around the gnome clock",
        "around the panel clock",
        "move the clock",
        "moves the clock",
        "replace the clock",
        "replaces the clock",
        "move the date menu",
        "moves the date menu",
    ]
    .iter()
    .any(|s| desc.contains(s))
}

/// Only a conflict shown to the user and still present on a fresh scan may
/// be disabled. Never take a command-line argument directly from IPC.
pub(super) fn disable(
    uuid: &str,
    shown: &[TopbarConflict],
    current: &[TopbarConflict],
) -> Result<()> {
    let Some(found) = current.iter().find(|c| c.uuid == uuid && shown.contains(c)) else {
        bail!("The extension list changed. Check again before disabling an extension.");
    };
    let known = extensions(&["list"])?;
    if known.lines().any(|id| id == found.uuid) {
        extensions(&["disable", &found.uuid])?;
    } else {
        // Not discovered yet: cancel just this extension's next-login entry.
        set_listed(&found.uuid, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_unrelated_disabled_self_and_unsafe_ids() {
        let enabled = format!("{UUID}\nlive-topbar-stats@local\nmy-topbar-stats@local\nubuntu-dock@ubuntu.com\nworld-clock@local\n../move-clock@local\n--move-clock@local");
        let found = detect(
            &enabled,
            &[
                "old-topbar-stats@local".into(),
                "live-topbar-stats@local".into(),
            ],
            &[],
        );
        let ids: Vec<_> = found.iter().map(|c| c.uuid.as_str()).collect();
        assert_eq!(ids, ["live-topbar-stats@local", "my-topbar-stats@local"]);
        assert!(disable(UUID, &found, &found).is_err());
        assert!(disable(&found[0].uuid, &found, &[]).is_err());
        assert!(disable(&found[0].uuid, &[], &found).is_err());
    }

    #[test]
    fn custom_clock_extensions_including_next_login() {
        let root = std::env::temp_dir().join(format!("hako-clock-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for (id, desc, js) in [
            ("capsule@local", "Rings around the GNOME clock", ""),
            (
                "custom@local",
                "",
                "panel._centerBox.remove_child(panel.statusArea.dateMenu.container)",
            ),
            (
                "read@local",
                "",
                "panel._centerBox; panel.statusArea.dateMenu",
            ),
            ("off@local", "Moves the clock", ""),
        ] {
            let dir = root.join(id);
            std::fs::create_dir(&dir).unwrap();
            let meta = serde_json::json!({"name": "Custom", "description": desc});
            std::fs::write(dir.join("metadata.json"), meta.to_string()).unwrap();
            std::fs::write(dir.join("extension.js"), js).unwrap();
        }
        let found = detect(
            "custom@local\nread@local",
            &["capsule@local".into()],
            std::slice::from_ref(&root),
        );
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].uuid, "capsule@local");
        assert_eq!(found[0].name, "Custom");
        assert_eq!(found[1].uuid, "custom@local");
    }
}
