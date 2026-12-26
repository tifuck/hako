//! ROCCAT (VID 0x1e7d; Turtle Beach era keyboards 0x10f5): host-driven
//! lighting for mice, keyboards and headsets, and read-only onboard-profile
//! state for older Kone mice.
//!
//! Reimplemented from public notes; only IDs and byte layouts were taken from:
//! - OpenRGB `Controllers/RoccatController/` (GPL, layouts only):
//!   `RoccatControllerDetect.cpp`, `RoccatVulcanKeyboardController/*`,
//!   `RoccatKoneAimoController/*`, `RoccatKoneXPController/*`,
//!   `RoccatKoneProController/*`, `RoccatKoneProAirController/*`,
//!   `RoccatBurstController/*`, `RoccatHordeAimoController/*`,
//!   `RoccatEloController/*`: <https://github.com/CalcProgrammer1/OpenRGB>
//! - HeadsetControl `lib/devices/roccat_elo_7_1_air.hpp`,
//!   `roccat_elo_7_1_usb.hpp` (GPL, layouts only):
//!   <https://github.com/Sapd/HeadsetControl>
//! - libratbag `src/driver-roccat.c`, `driver-roccat-kone-pure.c`,
//!   `driver-roccat-kone-emp.c`, `data/devices/roccat-*.device` (MIT):
//!   <https://github.com/libratbag/libratbag>
//! - Eruption `eruption/src/hwdevices/roccat_kone_pro_air.rs` (GPL, layout
//!   only): Kone Pro Air battery query `90 0a`:
//!   <https://github.com/eruption-project/eruption>
//!
//! Every ROCCAT mode/effect write in those sources is a profile write (report
//! 0x06 on mice, 0x0D/0x11 on keyboards, flagged "automatic save" by OpenRGB),
//! so none is sent here. Only the volatile "direct"/host-control paths are
//! used; brightness is applied host-side by scaling the color. The user's
//! choice is re-applied on reconnect.
//!
//! Onboard-memory writes: only the Kone XTD's profile settings (DPI stages,
//! active stage, report rate; see `profile.rs`). The profile writes of the
//! newer mice and keyboards come from OpenRGB alone and are shown as blocked
//! placeholders. Research: `docs/onboard-writes/roccat.md`.

mod headset;
mod keyboard;
mod mouse;
mod profile;

use crate::drivers::{DeviceAdapter, DriverCtx, Model, Opened};
use crate::hid::{enumerate_hidraw, HidDeviceInfo, HidrawDevice};
use anyhow::{anyhow, bail, Context, Result};
use hako_core::catalog::{SettingKey, SettingMeta, SettingOption, SettingValue, SettingsMap};
use hako_core::config::{get_setting, merge_setting, ConfigPaths};
use hako_core::device::{BatteryState, DeviceId, DeviceKind, DeviceSnapshot};
use std::time::{Duration, Instant};
use tracing::info;

const ROCCAT: u16 = 0x1e7d;
const TURTLE_BEACH: u16 = 0x10f5;

/// One model: the data a family's open function needs besides the protocol.
struct Spec<F: 'static> {
    name: &'static str,
    vid: u16,
    /// Every PID the device enumerates as; the first names its settings file.
    pids: &'static [u16],
    family: F,
}

macro_rules! model {
    ($kind:ident, $module:ident :: $spec:ident) => {
        Model {
            vendor_id: $module::$spec.vid,
            product_ids: $module::$spec.pids,
            kind: DeviceKind::$kind,
            name: $module::$spec.name,
            usbfs: false,
            multi: false,
            open: |pid, ctx| $module::open(&$module::$spec, pid, ctx),
        }
    };
}

pub const MODELS: &[Model] = &[
    model!(Mouse, mouse::KONE_AIMO),
    model!(Mouse, mouse::KONE_AIMO_16K),
    model!(Mouse, mouse::KONE_XP),
    model!(Mouse, mouse::KONE_PRO),
    model!(Mouse, mouse::KONE_PRO_AIR),
    model!(Mouse, mouse::BURST_PRO),
    model!(Mouse, mouse::BURST_CORE),
    model!(Mouse, profile::KONE_PURE),
    model!(Mouse, profile::KONE_XTD),
    model!(Mouse, profile::KONE_EMP),
    model!(Keyboard, keyboard::VULCAN_120_AIMO),
    model!(Keyboard, keyboard::VULCAN_100_AIMO),
    model!(Keyboard, keyboard::VULCAN_TKL),
    model!(Keyboard, keyboard::VULCAN_PRO),
    model!(Keyboard, keyboard::VULCAN_TKL_PRO),
    model!(Keyboard, keyboard::VULCAN_II),
    model!(Keyboard, keyboard::VULCAN_II_MAX),
    model!(Keyboard, keyboard::VULCAN_II_MINI),
    model!(Keyboard, keyboard::TB_VULCAN_II),
    model!(Keyboard, keyboard::TB_VULCAN_II_TKL),
    model!(Keyboard, keyboard::TB_VULCAN_II_TKL_PRO),
    model!(Keyboard, keyboard::PYRO),
    model!(Keyboard, keyboard::MAGMA),
    model!(Keyboard, keyboard::MAGMA_MINI),
    model!(Keyboard, keyboard::HORDE_AIMO),
    model!(Headset, headset::ELO_AIR),
    model!(Headset, headset::ELO_USB),
];

/// The device's nodes, lowest interface first.
fn nodes(vid: u16, pid: u16) -> Result<Vec<HidDeviceInfo>> {
    let mut nodes: Vec<_> = enumerate_hidraw()?
        .into_iter()
        .filter(|d| d.vendor_id == vid && d.product_id == pid)
        .collect();
    nodes.sort_by_key(|d| d.interface.unwrap_or(u32::MAX));
    Ok(nodes)
}

/// Open `info`; returns the device and a stable instance key.
fn open_info(info: &HidDeviceInfo) -> Result<(HidrawDevice, String)> {
    let dev = HidrawDevice::open(&info.path)?;
    let instance = if info.uniq.is_empty() {
        info.path.display().to_string()
    } else {
        info.uniq.clone()
    };
    Ok((dev, instance))
}

/// Open the node on USB interface `iface`.
fn open_iface(vid: u16, pid: u16, iface: u32) -> Result<(HidrawDevice, String)> {
    let info = nodes(vid, pid)?
        .into_iter()
        .find(|d| d.interface == Some(iface))
        .with_context(|| format!("no hidraw node for {vid:04x}:{pid:04x} interface {iface}"))?;
    open_info(&info)
}

fn int(s: &SettingsMap, key: SettingKey, default: i64) -> i64 {
    get_setting(s, key)
        .and_then(|v| v.as_int())
        .unwrap_or(default)
}

fn text<'a>(s: &'a SettingsMap, key: SettingKey, default: &'a str) -> &'a str {
    get_setting(s, key)
        .and_then(|v| v.as_str())
        .unwrap_or(default)
}

/// Saved color scaled by the saved brightness (ROCCAT red by default).
fn color(s: &SettingsMap) -> [u8; 3] {
    let pct = int(s, SettingKey::Brightness, 100).clamp(0, 100);
    [
        int(s, SettingKey::ColorR, 255),
        int(s, SettingKey::ColorG, 0),
        int(s, SettingKey::ColorB, 0),
    ]
    .map(|c| (c.clamp(0, 255) * pct / 100) as u8)
}

/// Feature-report checksum used by ROCCAT: little-endian u16 sum of every
/// byte but the last two, stored in the last two.
fn checksum(buf: &mut [u8]) {
    let n = buf.len() - 2;
    let sum = buf[..n]
        .iter()
        .fold(0u16, |a, &b| a.wrapping_add(u16::from(b)));
    buf[n..].copy_from_slice(&sum.to_le_bytes());
}

/// Poll report `id` (`len` bytes) until byte 1 reads 1, as Swarm does after
/// a control write. Bounded; a device that never reports ready is not an error.
fn wait_ready(dev: &HidrawDevice, id: u8, len: usize, pause: Duration, tries: u32) {
    let mut buf = vec![0u8; len];
    for i in 0..tries {
        if i > 0 {
            std::thread::sleep(pause);
        }
        buf.fill(0);
        buf[0] = id;
        if dev.get_feature(&mut buf).is_ok() && buf[1] == 1 {
            return;
        }
    }
}

/// A device's lighting protocol, driven by the shared [`Adapter`].
trait Lights: Send {
    /// Effect choices; the first is the default ("onboard" when the device
    /// keeps its own lighting until the host takes over).
    fn effects(&self) -> &'static [(&'static str, &'static str)];
    /// Show `effect` (one of [`Lights::effects`]) in `color`.
    fn apply(&mut self, effect: &str, color: [u8; 3]) -> Result<()>;
    /// Controls besides lighting.
    fn extra_controls(&self) -> Vec<SettingMeta> {
        Vec::new()
    }
    /// Apply one of [`Lights::extra_controls`].
    fn set_extra(&mut self, key: SettingKey, _value: &SettingValue) -> Result<()> {
        bail!("{} is not supported", key.as_str())
    }
    /// Hand lighting back to the firmware when the protocol allows it.
    fn release(&mut self) -> Result<()> {
        Ok(())
    }
    /// The battery's label, for devices whose [`Lights::battery`] reads one.
    fn battery_label(&self) -> Option<&'static str> {
        None
    }
    /// Battery percentage; `None` when the device does not answer.
    fn battery(&mut self) -> Result<Option<u8>> {
        Ok(None)
    }
}

/// How often a battery is read.
const BATTERY_POLL: Duration = Duration::from_secs(60);

/// Placeholder for an onboard lighting save the sources do not confirm.
fn save_blocked(reason: &str) -> SettingMeta {
    SettingMeta::toggle(SettingKey::SaveToDevice, "Save lighting to device memory")
        .persistent()
        .blocked(reason)
}

/// OpenRGB is the only source for these profile writes; Eruption replays
/// captures but documents no layout, libratbag and the kernel lack them.
const OPENRGB_ONLY: &str =
    "single source (OpenRGB profile write); no second source confirms the layout";

const ONBOARD_STATIC: &[(&str, &str)] = &[("onboard", "Onboard profile"), ("static", "Static")];
/// For devices with no documented way back to onboard lighting.
const STICKY_STATIC: &[(&str, &str)] = &[
    ("onboard", "Onboard profile (replug to restore)"),
    ("static", "Static"),
];

struct Adapter {
    id: DeviceId,
    kind: DeviceKind,
    name: &'static str,
    /// VID and canonical PID: name the settings file.
    file: (u16, u16),
    lights: Option<Box<dyn Lights>>,
    settings: SettingsMap,
    paths: ConfigPaths,
    last_error: Option<String>,
    battery: Option<BatteryState>,
    last_poll: Option<Instant>,
}

impl Adapter {
    /// Wrap `lights` and re-apply the saved settings.
    fn open<F>(
        spec: &Spec<F>,
        kind: DeviceKind,
        pid: u16,
        instance: String,
        lights: Box<dyn Lights>,
        ctx: &DriverCtx,
    ) -> Opened {
        let mut settings =
            hako_core::config::load_device_settings(&ctx.paths, spec.vid, spec.pids[0])?;
        let effect = text(&settings, SettingKey::Effect, lights.effects()[0].0);
        let mut known = lighting_controls(lights.effects(), effect);
        known.extend(lights.extra_controls());
        crate::drivers::sanitize_saved(&mut settings, &known);
        let battery = lights.battery_label().map(|label| BatteryState {
            label: label.into(),
            percent: None,
            charging: false,
            present: false,
        });
        let mut a = Adapter {
            id: DeviceId {
                vendor_id: spec.vid,
                product_id: pid,
                instance,
            },
            kind,
            name: spec.name,
            file: (spec.vid, spec.pids[0]),
            lights: Some(lights),
            settings,
            paths: ctx.paths.clone(),
            last_error: None,
            battery,
            last_poll: None,
        };
        info!("{} open", spec.name);
        // Extra controls (the Elo 7.1 Air's auto-off, stored where is unknown)
        // are only sent for a user change, never again on open.
        use SettingKey::{Brightness, ColorB, ColorG, ColorR, Effect};
        if get_setting(&a.settings, Effect).is_some()
            || (a.effect() == "static"
                && [Brightness, ColorR, ColorG, ColorB]
                    .iter()
                    .any(|&k| get_setting(&a.settings, k).is_some()))
        {
            a.last_error = a.apply_lighting().err().map(|e| e.to_string());
        }
        Ok(vec![Box::new(a)])
    }

    fn effect(&self) -> &str {
        let default = self.lights.as_ref().map_or("onboard", |l| l.effects()[0].0);
        text(&self.settings, SettingKey::Effect, default)
    }

    fn apply_lighting(&mut self) -> Result<()> {
        let (effect, c) = (self.effect().to_string(), color(&self.settings));
        self.lights
            .as_mut()
            .context("not connected")?
            .apply(&effect, c)
    }
}

/// Effect -> Brightness -> Color; color controls only for `static`.
fn lighting_controls(effects: &[(&str, &str)], effect: &str) -> Vec<SettingMeta> {
    use SettingKey::*;
    let on = effect == "static";
    let mut c = vec![
        SettingMeta::dropdown(
            Effect,
            "Effect",
            effects
                .iter()
                .map(|(v, l)| SettingOption::text(v, l))
                .collect(),
        ),
        SettingMeta::slider(Brightness, "Brightness", 0.0, 100.0, 1.0)
            .unit("%")
            .hidden(!on),
    ];
    for (key, label) in [(ColorR, "Red"), (ColorG, "Green"), (ColorB, "Blue")] {
        c.push(SettingMeta::color(key, label).hidden(!on));
    }
    c
}

impl DeviceAdapter for Adapter {
    fn id(&self) -> &DeviceId {
        &self.id
    }

    fn snapshot(&self) -> DeviceSnapshot {
        let mut controls = Vec::new();
        if let Some(l) = &self.lights {
            controls = lighting_controls(l.effects(), self.effect());
            controls.extend(l.extra_controls());
        }
        DeviceSnapshot {
            id: self.id.clone(),
            kind: self.kind,
            name: self.name.into(),
            connected: self.lights.is_some(),
            batteries: self.battery.iter().cloned().collect(),
            settings: self.settings.clone(),
            controls,
            last_error: self.last_error.clone(),
        }
    }

    fn set(&mut self, key: SettingKey, value: SettingValue) -> Result<()> {
        use SettingKey::*;
        let result = match key {
            Effect | Brightness | ColorR | ColorG | ColorB => {
                let before = self.settings.clone();
                merge_setting(&mut self.settings, key, value);
                self.apply_lighting().map_err(|e| {
                    // Some of the reports may have gone out: send the old
                    // look again.
                    self.settings = before;
                    match self.apply_lighting() {
                        Ok(()) => e,
                        Err(r) => anyhow!("{e:#}; restoring the previous look failed too: {r:#}"),
                    }
                })
            }
            _ => {
                let r = self
                    .lights
                    .as_mut()
                    .context("not connected")?
                    .set_extra(key, &value);
                if r.is_ok() {
                    merge_setting(&mut self.settings, key, value);
                }
                r
            }
        };
        self.last_error = result.as_ref().err().map(|e| format!("{e:#}"));
        result?;
        let saved = hako_core::config::save_device_settings(
            &self.paths,
            self.file.0,
            self.file.1,
            &self.settings,
        );
        if let Err(e) = saved {
            let e = e.context("applied, but not saved");
            self.last_error = Some(format!("{e:#}"));
            return Err(e);
        }
        Ok(())
    }

    fn set_many(&mut self, values: &[(SettingKey, SettingValue)]) -> Result<()> {
        crate::drivers::set_colors(self, values, |a| vec![&mut a.settings])
    }

    fn tick(&mut self) -> Result<()> {
        let (Some(b), Some(l)) = (self.battery.as_mut(), self.lights.as_mut()) else {
            return Ok(());
        };
        if self.last_poll.is_some_and(|t| t.elapsed() < BATTERY_POLL) {
            return Ok(());
        }
        self.last_poll = Some(Instant::now());
        let reading = l.battery();
        b.percent = reading.as_ref().ok().copied().flatten();
        b.present = b.percent.is_some();
        reading.map(|_| ())
    }

    fn shutdown(&mut self) {
        self.lights = None;
    }
}

/// Reads input reports until `stop` matches (returning that report);
/// `None` when `timeout` passes first.
fn read_until(
    dev: &mut HidrawDevice,
    timeout: Duration,
    stop: impl Fn(&[u8]) -> bool,
) -> Result<Option<Vec<u8>>> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 64];
    for _ in 0..32 {
        let left = deadline.saturating_duration_since(Instant::now());
        match dev.read_timeout(&mut buf, left) {
            Ok(n) if stop(&buf[..n]) => return Ok(Some(buf[..n].to_vec())),
            Ok(_) => {}
            // A timeout is a plain error, a failed read an I/O one.
            Err(e) if e.downcast_ref::<std::io::Error>().is_some() => return Err(e),
            Err(_) => return Ok(None),
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_spec_is_registered_once() {
        let specs = [
            mouse::ALL
                .iter()
                .map(|s| (s.vid, s.name))
                .collect::<Vec<_>>(),
            profile::ALL.iter().map(|s| (s.vid, s.name)).collect(),
            keyboard::ALL.iter().map(|s| (s.vid, s.name)).collect(),
            headset::ALL.iter().map(|s| (s.vid, s.name)).collect(),
        ]
        .concat();
        assert_eq!(MODELS.len(), specs.len());
        let names: Vec<_> = MODELS.iter().map(|m| (m.vendor_id, m.name)).collect();
        for s in &specs {
            assert!(names.contains(s), "{} not in MODELS", s.1);
        }
        let mut seen = std::collections::HashSet::new();
        for m in MODELS {
            assert!(matches!(m.vendor_id, ROCCAT | TURTLE_BEACH), "{}", m.name);
            for &p in m.product_ids {
                assert!(seen.insert((m.vendor_id, p)), "{:04x} twice", p);
            }
        }
    }

    #[test]
    fn color_scales_and_checksum() {
        let mut s = SettingsMap::new();
        assert_eq!(color(&s), [255, 0, 0]);
        merge_setting(&mut s, SettingKey::Brightness, SettingValue::Int(50));
        merge_setting(&mut s, SettingKey::ColorG, SettingValue::Int(100));
        assert_eq!(color(&s), [127, 50, 0]);
        let mut b = [0x18, 0x18, 0xff, 0xff, 0, 0];
        checksum(&mut b);
        assert_eq!(b[4..], [0x2e, 0x02]);
    }

    /// Lights whose next `fail` applies fail; logs every effect applied.
    struct Flaky {
        fail: usize,
        log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Lights for Flaky {
        fn effects(&self) -> &'static [(&'static str, &'static str)] {
            ONBOARD_STATIC
        }
        fn apply(&mut self, effect: &str, _: [u8; 3]) -> Result<()> {
            self.log.lock().unwrap().push(effect.into());
            if self.fail > 0 {
                self.fail -= 1;
                bail!("write failed");
            }
            Ok(())
        }
    }

    #[test]
    fn failed_lighting_is_rolled_back_resent_and_not_saved() {
        let dir = std::env::temp_dir().join(format!("hako-roccat-test-{}", std::process::id()));
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut settings = SettingsMap::new();
        merge_setting(
            &mut settings,
            SettingKey::Effect,
            SettingValue::Text("onboard".into()),
        );
        let mut a = Adapter {
            id: DeviceId {
                vendor_id: ROCCAT,
                product_id: 1,
                instance: "t".into(),
            },
            kind: DeviceKind::Mouse,
            name: "Test",
            file: (ROCCAT, 1),
            lights: Some(Box::new(Flaky {
                fail: 1,
                log: log.clone(),
            })),
            settings,
            paths: ConfigPaths {
                root: dir.clone(),
                config_toml: dir.join("config.toml"),
                devices_dir: dir.join("devices"),
                profiles_dir: dir.join("profiles"),
                remaps_dir: dir.join("remaps"),
            },
            last_error: None,
            battery: None,
            last_poll: None,
        };
        let stat = SettingValue::Text("static".into());
        assert!(a.set(SettingKey::Effect, stat.clone()).is_err());
        assert_eq!(a.effect(), "onboard");
        assert_eq!(*log.lock().unwrap(), ["static", "onboard"]);
        assert!(a.last_error.is_some());
        assert!(!a.paths.devices_dir.exists(), "nothing saved");

        // Restoring fails too: both errors are reported.
        a.lights = Some(Box::new(Flaky {
            fail: 2,
            log: log.clone(),
        }));
        let e = a.set(SettingKey::Effect, stat.clone()).unwrap_err();
        assert!(e.to_string().contains("failed too"), "{e}");

        // Applied, but the file cannot be written: kept, and said so.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("blocker"), "").unwrap();
        a.paths.devices_dir = dir.join("blocker").join("devices");
        let e = a.set(SettingKey::Effect, stat).unwrap_err();
        assert!(e.to_string().contains("applied, but not saved"), "{e}");
        assert_eq!(a.effect(), "static");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lights with the Elo 7.1 Air's auto-off; logs every write.
    struct Extra(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl Lights for Extra {
        fn effects(&self) -> &'static [(&'static str, &'static str)] {
            headset::ELO_EFFECTS
        }
        fn apply(&mut self, effect: &str, _: [u8; 3]) -> Result<()> {
            self.0.lock().unwrap().push(effect.into());
            Ok(())
        }
        fn release(&mut self) -> Result<()> {
            panic!("shutdown must not reset lighting")
        }
        fn extra_controls(&self) -> Vec<SettingMeta> {
            vec![SettingMeta::slider(
                SettingKey::PmShutdown,
                "Auto-off",
                0.0,
                60.0,
                1.0,
            )]
        }
        fn set_extra(&mut self, key: SettingKey, value: &SettingValue) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .push(format!("{} {value:?}", key.as_str()));
            Ok(())
        }
    }

    #[test]
    fn extra_settings_are_not_resent_on_open() {
        let dir = std::env::temp_dir().join(format!("hako-roccat-extra-{}", std::process::id()));
        let ctx = DriverCtx {
            paths: ConfigPaths {
                root: dir.clone(),
                config_toml: dir.join("config.toml"),
                devices_dir: dir.join("devices"),
                profiles_dir: dir.join("profiles"),
                remaps_dir: dir.join("remaps"),
            },
            audio: std::sync::Arc::new(hako_audio::AudioService::new()),
            open: Vec::new(),
            vendor_id: ROCCAT,
            reopen: false,
        };
        ctx.paths.ensure().unwrap();
        let spec = &headset::ELO_AIR;
        let mut saved = SettingsMap::new();
        merge_setting(
            &mut saved,
            SettingKey::Effect,
            SettingValue::Text("static".into()),
        );
        merge_setting(&mut saved, SettingKey::PmShutdown, SettingValue::Int(10));
        hako_core::config::save_device_settings(&ctx.paths, spec.vid, spec.pids[0], &saved)
            .unwrap();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut opened = Adapter::open(
            spec,
            DeviceKind::Headset,
            spec.pids[0],
            "t".into(),
            Box::new(Extra(log.clone())),
            &ctx,
        )
        .unwrap();
        // Lighting is re-applied; the auto-off is not.
        assert_eq!(*log.lock().unwrap(), ["static"]);
        opened[0]
            .set(SettingKey::PmShutdown, SettingValue::Int(20))
            .unwrap();
        let sent = format!(
            "{} {:?}",
            SettingKey::PmShutdown.as_str(),
            SettingValue::Int(20)
        );
        assert_eq!(*log.lock().unwrap(), ["static".to_string(), sent]);
        opened[0].shutdown();
        assert!(!opened[0].snapshot().connected);

        saved.remove(SettingKey::Effect.as_str());
        merge_setting(&mut saved, SettingKey::ColorG, SettingValue::Int(50));
        hako_core::config::save_device_settings(&ctx.paths, spec.vid, spec.pids[0], &saved)
            .unwrap();
        log.lock().unwrap().clear();
        Adapter::open(
            spec,
            DeviceKind::Headset,
            spec.pids[0],
            "t".into(),
            Box::new(Extra(log.clone())),
            &ctx,
        )
        .unwrap();
        assert_eq!(*log.lock().unwrap(), ["static"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lighting_controls_validate_defaults() {
        for effects in [ONBOARD_STATIC, STICKY_STATIC, headset::ELO_EFFECTS] {
            for (e, _) in effects {
                let c = lighting_controls(effects, e);
                let pick = c.iter().find(|m| m.key == SettingKey::Effect).unwrap();
                assert!(pick.validate(&SettingValue::Text((*e).into())).is_ok());
                for m in &c {
                    let v = match m.key {
                        SettingKey::Effect => continue,
                        SettingKey::Brightness => 100,
                        _ => 0,
                    };
                    assert!(m.validate(&SettingValue::Int(v)).is_ok());
                    assert_eq!(m.hidden, *e != "static");
                }
            }
        }
    }
}
