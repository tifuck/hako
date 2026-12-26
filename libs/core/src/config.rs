//! XDG config / profiles / device TOML.

use crate::catalog::{normalize_key, SettingKey, SettingValue, SettingsMap};
use crate::ipc::{default_audio_latency, AuxEffectChain};
use crate::remap::{RemapBinding, RemapFile};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Serialises every read-modify-write of `config.toml` in this process.
static APP_CONFIG_LOCK: Mutex<()> = Mutex::new(());
/// Numbers [`write_atomic`]'s temp files within this process.
static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub version: u32,
    #[serde(default)]
    pub last_profile: Option<String>,
    /// A device setting was changed through the UI since `last_profile` was
    /// applied or saved: the daemon start does not re-apply it.
    #[serde(default)]
    pub last_profile_modified: bool,
    #[serde(default)]
    pub log_level: String,
    #[serde(default = "default_true")]
    pub chatmix_set_default_sink: bool,
    #[serde(default)]
    pub aux: AuxConfig,
    /// Devices (`vid_pid` config stems) whose owner allowed settings that are
    /// saved to the device's onboard memory. Empty = none.
    #[serde(default)]
    pub onboard_writes: Vec<String>,
    /// UI color theme id; empty = the UI's default.
    #[serde(default)]
    pub theme: String,
    /// The UI looks for new GitHub releases.
    #[serde(default = "default_true")]
    pub check_updates: bool,
    /// Audio latency preset (`crate::AUDIO_LATENCIES`).
    #[serde(default = "default_audio_latency")]
    pub audio_latency: String,
    /// The GNOME top bar capsule (`[topbar]`).
    #[serde(default)]
    pub topbar: crate::topbar::TopbarSettings,
    /// Keys this version does not know (a newer one's, a hand edit): kept
    /// when the file is rewritten.
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 1,
            last_profile: None,
            last_profile_modified: false,
            log_level: "info".into(),
            chatmix_set_default_sink: true,
            aux: AuxConfig::default(),
            onboard_writes: Vec::new(),
            theme: String::new(),
            check_updates: true,
            audio_latency: default_audio_latency(),
            topbar: crate::topbar::TopbarSettings::default(),
            extra: toml::Table::new(),
        }
    }
}

/// The pre-mixer line-in (`[aux]`). Line-in is a mixer input now: only the
/// starter layout and the migration read it (which capture device is the
/// line-in, the headset sink it played on, its chain); the other fields are
/// kept so old files load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuxConfig {
    #[serde(default)]
    pub auto_enable: bool,
    #[serde(default = "default_capture_regex")]
    pub capture_name_regex: String,
    #[serde(default = "default_sink_regex")]
    pub sink_name_regex: String,
    #[serde(default = "default_capture_percent")]
    pub capture_percent: u8,
    #[serde(default)]
    pub set_default_sink: bool,
    #[serde(default)]
    pub effects: AuxEffectChain,
    /// Keys this version does not know: kept when the file is rewritten.
    #[serde(flatten)]
    pub extra: toml::Table,
}

fn default_true() -> bool {
    true
}

fn default_capture_regex() -> String {
    r"alsa_input\.pci-.*\.analog-stereo".into()
}
fn default_sink_regex() -> String {
    r"alsa_output\.usb-SteelSeries_Arctis_Nova_Pro_Wireless.*analog-stereo".into()
}
fn default_capture_percent() -> u8 {
    66
}

impl Default for AuxConfig {
    fn default() -> Self {
        Self {
            auto_enable: false,
            capture_name_regex: default_capture_regex(),
            sink_name_regex: default_sink_regex(),
            capture_percent: default_capture_percent(),
            set_default_sink: false,
            effects: AuxEffectChain::default(),
            extra: toml::Table::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeviceConfigFile {
    #[serde(deserialize_with = "read_v1")]
    pub version: u32,
    #[serde(default)]
    pub settings: BTreeMap<String, TomlSetting>,
}

/// TOML-friendly setting value (untagged).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TomlSetting {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

impl From<TomlSetting> for SettingValue {
    fn from(v: TomlSetting) -> Self {
        match v {
            TomlSetting::Bool(b) => SettingValue::Bool(b),
            TomlSetting::Int(i) => SettingValue::Int(i),
            TomlSetting::Float(f) => SettingValue::Float(f),
            TomlSetting::Text(s) => SettingValue::Text(s),
        }
    }
}

impl From<&SettingValue> for TomlSetting {
    fn from(v: &SettingValue) -> Self {
        match v {
            SettingValue::Bool(b) => TomlSetting::Bool(*b),
            SettingValue::Int(i) => TomlSetting::Int(*i),
            SettingValue::Float(f) => TomlSetting::Float(*f),
            SettingValue::Text(s) => TomlSetting::Text(s.clone()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProfileFile {
    #[serde(deserialize_with = "read_v1")]
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub devices: BTreeMap<String, BTreeMap<String, TomlSetting>>,
    /// The mixer layout when the profile was saved (mixer on). Applied only
    /// when the user applies the profile, never at daemon start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixer: Option<crate::mixer::Scene>,
}

#[derive(Debug, Clone)]
pub struct ConfigPaths {
    pub root: PathBuf,
    pub config_toml: PathBuf,
    pub devices_dir: PathBuf,
    pub profiles_dir: PathBuf,
    pub remaps_dir: PathBuf,
}

impl ConfigPaths {
    pub fn xdg() -> Result<Self> {
        let root = dirs::config_dir().context("no config dir")?.join("hako");
        Ok(Self {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root,
        })
    }

    pub fn ensure(&self) -> Result<()> {
        fs::create_dir_all(&self.devices_dir)?;
        fs::create_dir_all(&self.profiles_dir)?;
        fs::create_dir_all(&self.remaps_dir)?;
        Ok(())
    }
}

/// Defaults when the file does not exist yet (nothing is written).
pub fn load_app_config(paths: &ConfigPaths) -> Result<AppConfig> {
    let Some(text) = read_optional(&paths.config_toml)? else {
        return Ok(AppConfig::default());
    };
    toml::from_str(&text).with_context(|| format!("parse {}", paths.config_toml.display()))
}

/// Load, edit and save `config.toml` as one step, so concurrent callers never
/// lose each other's changes. A parse error aborts without writing.
pub fn update_app_config<T>(
    paths: &ConfigPaths,
    edit: impl FnOnce(&mut AppConfig) -> Result<T>,
) -> Result<(AppConfig, T)> {
    let _guard = APP_CONFIG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut cfg = load_app_config(paths)?;
    let out = edit(&mut cfg)?;
    paths.ensure()?;
    write_atomic(&paths.config_toml, &toml::to_string_pretty(&cfg)?)?;
    Ok((cfg, out))
}

/// Owner-only temp file, fsynced, then renamed over `path`: a crash never
/// leaves a truncated file and concurrent writers never share a temp file.
/// A symlink (dotfile managers) stays one: the file it points to is replaced.
pub fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let resolved = fs::read_link(path).ok().map(|target| {
        fs::canonicalize(path).unwrap_or_else(|_| match path.parent() {
            Some(dir) => dir.join(&target),
            None => target,
        })
    });
    let path = resolved.as_deref().unwrap_or(path);
    let tmp = path.with_extension(format!(
        "toml.{}.{}.tmp",
        std::process::id(),
        WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let open = |tmp: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp)
    };
    let mut f = match open(&tmp) {
        // Left by a crashed process that had this pid: no writer uses it.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp);
            open(&tmp)?
        }
        f => f?,
    };
    let written = f
        .write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written?;
    // The rename itself is only durable once the directory is synced. The
    // new file is in place either way, so a failed sync is not a failed write.
    if let Some(dir) = path.parent() {
        if let Err(e) = fs::File::open(dir).and_then(|d| d.sync_all()) {
            eprintln!("warning: fsync {}: {e}", dir.display());
        }
    }
    Ok(())
}

/// Remove the temp files [`write_atomic`] left in the config dirs when its
/// process died mid-write (`*.toml.<pid>.<seq>.tmp` of a pid that no longer
/// runs); a running process's are never touched. Returns how many went.
pub fn remove_stale_temp_files(paths: &ConfigPaths) -> usize {
    // Without /proc no pid can be told dead.
    if !Path::new("/proc/self").exists() {
        return 0;
    }
    let dirs = [
        &paths.root,
        &paths.devices_dir,
        &paths.profiles_dir,
        &paths.remaps_dir,
    ];
    let mut removed = 0;
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for path in entries.flatten().map(|e| e.path()) {
            let stale = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(temp_owner)
                .is_some_and(|pid| !Path::new("/proc").join(pid.to_string()).exists());
            if stale && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// The pid in the name of a [`write_atomic`] temp file.
fn temp_owner(name: &str) -> Option<u32> {
    let mut parts = name.strip_suffix(".tmp")?.rsplitn(4, '.');
    parts.next()?.parse::<u64>().ok()?;
    let pid = parts.next()?.parse().ok()?;
    (parts.next()? == "toml" && parts.next().is_some()).then_some(pid)
}

pub(crate) fn read_v1<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let version = u32::deserialize(d)?;
    if version > 1 {
        return Err(serde::de::Error::custom(format!(
            "file version {version} is newer than this hako (1)"
        )));
    }
    Ok(version)
}

/// Even a long-lived adapter can encounter a replaced file between open and save.
fn save_checked<T: Serialize + serde::de::DeserializeOwned>(path: &Path, file: &T) -> Result<()> {
    if let Some(old) = read_optional(path)? {
        toml::from_str::<T>(&old).with_context(|| format!("parse {}", path.display()))?;
    }
    write_atomic(path, &toml::to_string_pretty(file)?)
}

pub fn device_config_path(paths: &ConfigPaths, vid: u16, pid: u16) -> PathBuf {
    paths.devices_dir.join(format!("{vid:04x}_{pid:04x}.toml"))
}

pub fn load_device_settings(paths: &ConfigPaths, vid: u16, pid: u16) -> Result<SettingsMap> {
    let p = device_config_path(paths, vid, pid);
    let Some(text) = read_optional(&p)? else {
        return Ok(SettingsMap::new());
    };
    let file: DeviceConfigFile =
        toml::from_str(&text).with_context(|| format!("parse {}", p.display()))?;
    Ok(normalize_settings(
        file.settings.into_iter().map(|(k, v)| (k, v.into())),
    ))
}

/// Settings under their canonical keys; a canonical key wins over a legacy
/// alias of the same setting in one file.
fn normalize_settings(pairs: impl IntoIterator<Item = (String, SettingValue)>) -> SettingsMap {
    let mut out = SettingsMap::new();
    for (k, v) in pairs {
        let key = normalize_key(k.clone());
        if key == k {
            out.insert(key, v);
        } else {
            out.entry(key).or_insert(v);
        }
    }
    out
}

pub fn save_device_settings(
    paths: &ConfigPaths,
    vid: u16,
    pid: u16,
    settings: &SettingsMap,
) -> Result<()> {
    paths.ensure()?;
    let mut file = DeviceConfigFile {
        version: 1,
        settings: BTreeMap::new(),
    };
    for (k, v) in settings {
        file.settings.insert(k.clone(), v.into());
    }
    let p = device_config_path(paths, vid, pid);
    save_checked(&p, &file).with_context(|| format!("save {}", p.display()))
}

pub fn list_profiles(paths: &ConfigPaths) -> Result<Vec<String>> {
    paths.ensure()?;
    let mut names = Vec::new();
    for ent in fs::read_dir(&paths.profiles_dir)? {
        let ent = ent?;
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) == Some("toml") {
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                // Only names ApplyProfile accepts.
                if validate_profile_name(stem).is_ok() {
                    names.push(stem.to_string());
                }
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Profile names become file names: no separators, dots, control chars, or
/// spaces at either end (the UI trims names; `" a"` and `"a"` must not differ).
pub fn validate_profile_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.trim() == name
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'));
    anyhow::ensure!(ok, "invalid profile name {name:?}");
    Ok(())
}

pub fn load_profile(paths: &ConfigPaths, name: &str) -> Result<ProfileFile> {
    validate_profile_name(name)?;
    let p = paths.profiles_dir.join(format!("{name}.toml"));
    let text = fs::read_to_string(&p).with_context(|| format!("profile {name}"))?;
    toml::from_str(&text).with_context(|| format!("parse {}", p.display()))
}

pub fn save_profile(paths: &ConfigPaths, profile: &ProfileFile) -> Result<()> {
    validate_profile_name(&profile.name)?;
    paths.ensure()?;
    let p = paths.profiles_dir.join(format!("{}.toml", profile.name));
    save_checked(&p, profile)
}

/// Remove a profile; `Ok(false)` when there was none.
pub fn delete_profile(paths: &ConfigPaths, name: &str) -> Result<bool> {
    validate_profile_name(name)?;
    let p = paths.profiles_dir.join(format!("{name}.toml"));
    match fs::remove_file(&p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("delete {}", p.display())),
    }
}

pub fn settings_from_profile_device(map: &BTreeMap<String, TomlSetting>) -> SettingsMap {
    normalize_settings(
        map.iter()
            .map(|(k, v)| (k.clone(), SettingValue::from(v.clone()))),
    )
}

pub fn remap_config_path(paths: &ConfigPaths, vid: u16, pid: u16) -> PathBuf {
    paths.remaps_dir.join(format!("{vid:04x}_{pid:04x}.toml"))
}

pub fn load_remap_bindings(paths: &ConfigPaths, vid: u16, pid: u16) -> Result<Vec<RemapBinding>> {
    let p = remap_config_path(paths, vid, pid);
    let Some(text) = read_optional(&p)? else {
        return Ok(Vec::new());
    };
    let file: RemapFile =
        toml::from_str(&text).with_context(|| format!("parse {}", p.display()))?;
    Ok(file.bindings)
}

/// `path`'s text, or `None` when there is no such file. Any other read error
/// (permissions, I/O) is an error, never mistaken for a missing file.
fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

pub fn save_remap_bindings(
    paths: &ConfigPaths,
    vid: u16,
    pid: u16,
    bindings: &[RemapBinding],
) -> Result<()> {
    paths.ensure()?;
    let file = RemapFile {
        version: 1,
        bindings: bindings.to_vec(),
    };
    save_checked(&remap_config_path(paths, vid, pid), &file)
}

pub fn merge_setting(map: &mut SettingsMap, key: SettingKey, value: SettingValue) {
    map.insert(key.as_str().to_string(), value);
}

pub fn get_setting(map: &SettingsMap, key: SettingKey) -> Option<&SettingValue> {
    map.get(key.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_device_keys_load_under_new_names_and_save_atomically() {
        let root = std::env::temp_dir().join(format!("hako-cfg-{}", std::process::id()));
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root: root.clone(),
        };
        paths.ensure().unwrap();
        let file = device_config_path(&paths, 0x1532, 0x026b);
        fs::write(
            &file,
            "version = 1\n[settings]\nkb_brightness = 40\nkb_effect = \"wave\"\nodd = true\n",
        )
        .unwrap();

        let s = load_device_settings(&paths, 0x1532, 0x026b).unwrap();
        // A corrupt file names itself.
        let other = device_config_path(&paths, 0x1532, 0x0001);
        fs::write(&other, "version = [").unwrap();
        let err = load_device_settings(&paths, 0x1532, 0x0001).unwrap_err();
        assert!(format!("{err:#}").contains("1532_0001.toml"), "{err:#}");
        fs::remove_file(&other).unwrap();
        assert_eq!(
            get_setting(&s, SettingKey::Brightness),
            Some(&SettingValue::Int(40))
        );
        assert_eq!(
            get_setting(&s, SettingKey::Effect),
            Some(&SettingValue::Text("wave".into()))
        );
        assert!(s.contains_key("odd"), "unknown keys survive");
        // The canonical key wins over its legacy alias, whatever the order.
        let both = BTreeMap::from([
            (
                "brightness".to_string(),
                TomlSetting::from(&SettingValue::Int(80)),
            ),
            (
                "kb_brightness".to_string(),
                TomlSetting::from(&SettingValue::Int(10)),
            ),
        ]);
        assert_eq!(
            get_setting(&settings_from_profile_device(&both), SettingKey::Brightness),
            Some(&SettingValue::Int(80))
        );

        save_device_settings(&paths, 0x1532, 0x026b, &s).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("brightness = 40") && !text.contains("kb_"));
        assert_eq!(
            fs::read_dir(&paths.devices_dir).unwrap().count(),
            1,
            "temp file left"
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // A missing config is defaults, not a write.
        assert!(load_app_config(&paths).is_ok());
        assert!(!paths.config_toml.exists());
        let (cfg, ()) = update_app_config(&paths, |c| {
            c.last_profile = Some("a".into());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            load_app_config(&paths).unwrap().last_profile,
            cfg.last_profile
        );

        // An unparsable config is an error, never silently replaced by defaults.
        fs::write(&paths.config_toml, "version = [").unwrap();
        assert!(load_app_config(&paths).is_err());
        assert!(update_app_config(&paths, |_| Ok(())).is_err());
        assert_eq!(
            fs::read_to_string(&paths.config_toml).unwrap(),
            "version = ["
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_symlinked_config_stays_a_link() {
        let root = std::env::temp_dir().join(format!("hako-cfg-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (dots, link) = (root.join("dotfiles"), root.join("hako"));
        fs::create_dir_all(&dots).unwrap();
        fs::create_dir_all(&link).unwrap();
        fs::write(dots.join("config.toml"), "version = 1\n").unwrap();
        std::os::unix::fs::symlink("../dotfiles/config.toml", link.join("config.toml")).unwrap();
        let paths = ConfigPaths {
            config_toml: link.join("config.toml"),
            devices_dir: link.join("devices"),
            profiles_dir: link.join("profiles"),
            remaps_dir: link.join("remaps"),
            root: link.clone(),
        };
        update_app_config(&paths, |c| {
            c.last_profile = Some("a".into());
            Ok(())
        })
        .unwrap();
        let meta = fs::symlink_metadata(&paths.config_toml).unwrap();
        assert!(meta.file_type().is_symlink());
        let text = fs::read_to_string(dots.join("config.toml")).unwrap();
        assert!(text.contains("last_profile = \"a\""), "{text}");
        assert_eq!(fs::read_dir(&dots).unwrap().count(), 1, "temp file left");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn only_a_missing_file_reads_as_defaults() {
        let root = std::env::temp_dir().join(format!("hako-cfg-missing-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root: root.clone(),
        };
        paths.ensure().unwrap();
        assert!(load_app_config(&paths).is_ok());
        assert!(load_device_settings(&paths, 1, 2).unwrap().is_empty());
        assert!(load_remap_bindings(&paths, 1, 2).unwrap().is_empty());
        // A file that exists but cannot be read (here a symlink loop) is an
        // error naming it, not an empty file.
        let unreadable = [
            paths.config_toml.clone(),
            device_config_path(&paths, 1, 2),
            remap_config_path(&paths, 1, 2),
        ];
        for p in &unreadable {
            std::os::unix::fs::symlink(p, p).unwrap();
        }
        for err in [
            load_app_config(&paths).map(|_| ()).unwrap_err(),
            load_device_settings(&paths, 1, 2).map(|_| ()).unwrap_err(),
            load_remap_bindings(&paths, 1, 2).map(|_| ()).unwrap_err(),
        ] {
            assert!(format!("{err:#}").starts_with("read "), "{err:#}");
        }
        fs::remove_file(remap_config_path(&paths, 1, 2)).unwrap();
        fs::write(remap_config_path(&paths, 1, 2), "bindings = [").unwrap();
        let err = load_remap_bindings(&paths, 1, 2).unwrap_err();
        assert!(format!("{err:#}").contains("0001_0002.toml"), "{err:#}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn newer_device_profile_and_remap_files_are_never_downgraded() {
        let root = std::env::temp_dir().join(format!("hako-new-schema-{}", std::process::id()));
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root,
        };
        paths.ensure().unwrap();
        let files = [
            device_config_path(&paths, 1, 2),
            remap_config_path(&paths, 1, 2),
            paths.profiles_dir.join("p.toml"),
        ];
        let profile = ProfileFile {
            name: "p".into(),
            version: 1,
            ..Default::default()
        };
        for original in ["version = 2\nname = 'p'\nfuture = true\n", "version = ["] {
            for p in &files {
                fs::write(p, original).unwrap();
            }
            assert!(load_device_settings(&paths, 1, 2).is_err());
            assert!(load_remap_bindings(&paths, 1, 2).is_err());
            assert!(load_profile(&paths, "p").is_err());
            assert!(save_device_settings(&paths, 1, 2, &SettingsMap::new()).is_err());
            assert!(save_remap_bindings(&paths, 1, 2, &[]).is_err());
            assert!(save_profile(&paths, &profile).is_err());
            for p in &files {
                assert_eq!(fs::read_to_string(p).unwrap(), original);
            }
        }
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn keys_of_a_newer_version_survive_a_rewrite() {
        let root = std::env::temp_dir().join(format!("hako-cfg-newer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root: root.clone(),
        };
        paths.ensure().unwrap();
        fs::write(
            &paths.config_toml,
            "version = 1\nfuture_flag = true\n[future]\nlevel = 3\n",
        )
        .unwrap();
        update_app_config(&paths, |c| {
            c.theme = "dark".into();
            Ok(())
        })
        .unwrap();
        let text = fs::read_to_string(&paths.config_toml).unwrap();
        let back: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(back["future_flag"].as_bool(), Some(true), "{text}");
        assert_eq!(back["future"]["level"].as_integer(), Some(3), "{text}");
        assert_eq!(back["theme"].as_str(), Some("dark"), "{text}");
        assert_eq!(load_app_config(&paths).unwrap().theme, "dark");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unknown_aux_keys_survive_a_rewrite() {
        let text = "version = 1\n[aux]\nauto_enable = true\nfuture_aux = \"x\"\n[aux.future_table]\nn = 2\n";
        let cfg: AppConfig = toml::from_str(text).unwrap();
        assert!(cfg.aux.auto_enable);
        assert!(cfg.extra.is_empty(), "{:?}", cfg.extra);
        let back: toml::Table = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back["aux"]["future_aux"].as_str(), Some("x"));
        assert_eq!(back["aux"]["future_table"]["n"].as_integer(), Some(2));
        assert_eq!(back["aux"]["auto_enable"].as_bool(), Some(true));
    }

    /// A temp file a crashed process with this pid left behind does not
    /// block writes.
    #[test]
    fn a_stale_temp_file_does_not_block_a_write() {
        let root = std::env::temp_dir().join(format!("hako-cfg-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("x.toml");
        let next = WRITE_SEQ.load(Ordering::Relaxed);
        // Other tests write too: cover the numbers they may take first.
        for seq in next..next + 64 {
            let stale = path.with_extension(format!("toml.{}.{seq}.tmp", std::process::id()));
            fs::write(stale, "stale").unwrap();
        }
        write_atomic(&path, "version = 1\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "version = 1\n");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn temp_files_of_processes_gone_are_removed() {
        let root = std::env::temp_dir().join(format!("hako-cfg-sweep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root: root.clone(),
        };
        paths.ensure().unwrap();
        // Above the kernel's PID_MAX_LIMIT: no process has it.
        let dead = paths
            .devices_dir
            .join(format!("1532_026b.toml.{}.0.tmp", u32::MAX));
        let live = paths
            .profiles_dir
            .join(format!("p.toml.{}.7.tmp", std::process::id()));
        let other = paths.root.join("notes.tmp");
        for f in [&dead, &live, &other] {
            fs::write(f, "x").unwrap();
        }
        assert_eq!(remove_stale_temp_files(&paths), 1);
        assert!(!dead.exists(), "a dead process's temp file stayed");
        assert!(live.exists() && other.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_older_config_has_an_unmodified_last_profile() {
        let cfg: AppConfig = toml::from_str("version = 1\nlast_profile = \"Gaming\"\n").unwrap();
        assert_eq!(cfg.last_profile.as_deref(), Some("Gaming"));
        assert!(!cfg.last_profile_modified);
    }
}
