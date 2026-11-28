//! Device drivers, one folder per manufacturer.
//!
//! Adding hardware: export `MODELS` from `drivers/<vendor>/mod.rs` and list it
//! in [`models`]. Discovery, placeholders and remap attach are generic in the hub.

pub mod asus;
pub mod audeze;
pub mod compx;
pub mod coolermaster;
pub mod corsair;
pub mod endgamegear;
pub mod generic;
pub mod glorious;
pub mod hyperx;
pub mod lamparray;
pub mod logitech;
pub mod msi;
pub mod pulsar;
pub mod qmk;
pub mod razer;
pub mod redragon;
pub mod roccat;
pub mod sony;
pub mod steelseries;
pub mod turtlebeach;
pub mod wooting;

use crate::hid::HidDeviceInfo;
use crate::remap::RemapPids;
use anyhow::{bail, Result};
use hako_audio::AudioService;
use hako_core::catalog::{ControlKind, SettingKey, SettingMeta, SettingValue, SettingsMap};
use hako_core::config::{get_setting, merge_setting, ConfigPaths};
use hako_core::device::{DeviceId, DeviceKind, DeviceSnapshot};
use hako_core::protocol::AdapterEvent;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::warn;

pub type EventTx = broadcast::Sender<AdapterEvent>;

/// What `Model::open` returns: every device reachable through the node.
pub type Opened = Result<Vec<Box<dyn DeviceAdapter>>>;

/// Shared services a driver may use when opening a device.
#[derive(Clone)]
pub struct DriverCtx {
    pub paths: ConfigPaths,
    pub audio: Arc<AudioService>,
    /// Devices of this model that are already open and connected. Empty
    /// except when a `multi` model is rescanned: its `open` must skip them.
    pub open: Vec<DeviceId>,
    /// The model's vendor (lets one `open` serve several vendors).
    pub vendor_id: u16,
    /// The model has a disconnected handle on nodes still present (its device
    /// was lost, its driver crashed or its open failed): this open takes the
    /// same device over, it was not plugged in anew.
    pub reopen: bool,
}

/// One supported product. `product_ids` lists every PID the same physical
/// device can enumerate as (receiver, wired, ...); at most one adapter is open
/// per model. The first PID is canonical: it names the model's remap file. A
/// model whose receiver also hosts other devices lists its own device's PID
/// first, then the receiver's (see [`Model::remap_pids`]).
pub struct Model {
    pub vendor_id: u16,
    pub product_ids: &'static [u16],
    pub kind: DeviceKind,
    pub name: &'static str,
    /// Needs the raw USB node (usbfs control transfers), not just hidraw.
    pub usbfs: bool,
    /// Hosts several devices (a receiver): reopened every [`RESCAN`] while
    /// connected, to pick up new pairings. `open` must then return only
    /// devices not in `ctx.open`.
    pub multi: bool,
    /// Called from a blocking thread with the first matching PID present.
    /// A receiver may host several devices: return one adapter per paired
    /// device (each `DeviceId` may carry the device's own wireless PID).
    /// An empty list means "nothing reachable yet"; it is retried later.
    pub open: fn(pid: u16, ctx: &DriverCtx) -> Opened,
}

impl Model {
    pub fn claims(&self, id: &DeviceId) -> bool {
        id.vendor_id == self.vendor_id && self.product_ids.contains(&id.product_id)
    }

    /// Same registry entry. Table models are unique by vendor + PID list (a
    /// `const` entry may sit at several addresses); runtime-probed ones are
    /// leaked once each and compared by address, since a device's generic and
    /// specific model share its IDs.
    pub fn same(&self, other: &Model) -> bool {
        self.same_ids(other) && (std::ptr::eq(self, other) || self.listed())
    }

    /// Same vendor + PID list: the same physical device, maybe another model.
    pub fn same_ids(&self, other: &Model) -> bool {
        self.vendor_id == other.vendor_id && self.product_ids == other.product_ids
    }

    /// A table entry, not a runtime-probed model (those exist only for
    /// VID:PIDs no table lists).
    fn listed(&self) -> bool {
        models().any(|m| {
            m.vendor_id == self.vendor_id
                && self.product_ids.iter().any(|p| m.product_ids.contains(p))
        })
    }

    /// PIDs the remap engine should treat as this device: the model's own,
    /// or for a device paired to a multi-device receiver its own PID first
    /// (it names the remap file) plus the receiver's, whose input nodes may
    /// carry its events. Never the model's own device PID (PRO 2: `40a8` is
    /// the mouse, `c543` its receiver): that is another device.
    pub fn remap_pids(&self, id: &DeviceId) -> RemapPids {
        if self.claims(id) {
            return RemapPids {
                pids: self.product_ids.to_vec(),
                own: self.product_ids.len(),
            };
        }
        let receiver = match self.product_ids {
            [_, rest @ ..] if !rest.is_empty() => rest,
            receiver_only => receiver_only,
        };
        RemapPids {
            pids: std::iter::once(id.product_id)
                .chain(receiver.iter().copied())
                .collect(),
            own: 1,
        }
    }
}

/// How often a connected `multi` model is reopened for new pairings.
pub const RESCAN: std::time::Duration = std::time::Duration::from_secs(10);

/// A device no model table lists, accepted by a runtime probe.
pub struct Fallback {
    pub kind: DeviceKind,
    pub name: String,
    pub open: fn(pid: u16, ctx: &DriverCtx) -> Opened,
}

/// Probe over every hidraw node of one unlisted VID:PID. Must read sysfs
/// only (no device I/O): it runs for every unknown device on every pass.
pub type Probe = fn(nodes: &[&HidDeviceInfo]) -> Option<Fallback>;

/// Runtime probes, most specific first; `generic` (input-only devices) last.
const FALLBACKS: &[Probe] = &[
    logitech::fallback,
    qmk::fallback,
    lamparray::fallback,
    generic::fallback,
];

/// Vendors whose hidraw nodes get access vendor-wide in the udev rules,
/// because a probe may claim any of their PIDs.
const FALLBACK_VENDORS: &[(u16, &str)] = &[(0x046d, "Logitech HID++ devices not listed above")];

/// The model for an unlisted VID:PID whose nodes a probe accepts. Created
/// once per VID:PID and leaked, so the hub treats it like a table entry.
/// Only the generic probe's answer is not final: a device seen mid-enumeration
/// (its specific interface or report descriptor not there yet) is probed
/// again on every call, and gets the specific model once one accepts it.
/// ponytail: up to two leaked `Model`s per distinct unknown device ever seen.
pub fn fallback_model(nodes: &[&HidDeviceInfo]) -> Option<&'static Model> {
    // (model, accepted by the generic probe only)
    static SEEN: Mutex<Vec<(&'static Model, bool)>> = Mutex::new(Vec::new());
    static CRASHED: Mutex<Vec<(u16, u16, usize)>> = Mutex::new(Vec::new());
    let first = nodes.first()?;
    let (vid, pid) = (first.vendor_id, first.product_id);
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    let cached = seen
        .iter()
        .position(|(m, _)| m.vendor_id == vid && m.product_ids == [pid]);
    if let Some(i) = cached.filter(|&i| !seen[i].1) {
        return Some(seen[i].0);
    }
    let mut crashed = CRASHED.lock().unwrap_or_else(|p| p.into_inner());
    let Some((n, fb)) = first_probe(FALLBACKS, nodes, &mut crashed) else {
        return cached.map(|i| seen[i].0);
    };
    let generic = n == FALLBACKS.len() - 1;
    if let Some(i) = cached.filter(|_| generic) {
        return Some(seen[i].0);
    }
    let model: &'static Model = Box::leak(Box::new(Model {
        vendor_id: vid,
        product_ids: Box::leak(Box::new([pid])),
        kind: fb.kind,
        name: Box::leak(fb.name.into_boxed_str()),
        usbfs: false,
        multi: false,
        open: fb.open,
    }));
    match cached {
        Some(i) => seen[i] = (model, generic),
        None => seen.push((model, generic)),
    }
    Some(model)
}

/// The first of `probes` that accepts `nodes`, with its index. A probe that
/// panics is logged once and, for that VID:PID, never run again (`crashed`:
/// vendor, product, probe index): the probes after it still get the device.
fn first_probe(
    probes: &[Probe],
    nodes: &[&HidDeviceInfo],
    crashed: &mut Vec<(u16, u16, usize)>,
) -> Option<(usize, Fallback)> {
    let first = nodes.first()?;
    let (vid, pid) = (first.vendor_id, first.product_id);
    probes.iter().enumerate().find_map(|(n, probe)| {
        if crashed.contains(&(vid, pid, n)) {
            return None;
        }
        match catch_unwind(AssertUnwindSafe(|| probe(nodes))) {
            Ok(fb) => fb.map(|fb| (n, fb)),
            Err(_) => {
                warn!("{vid:04x}:{pid:04x}: runtime probe {n} crashed; not asked about this device again until hakod restarts");
                crashed.push((vid, pid, n));
                None
            }
        }
    })
}

/// Every vendor's model table, in discovery order.
const VENDORS: [(&str, &[Model]); 18] = [
    ("Razer", razer::MODELS),
    ("Logitech", logitech::MODELS),
    ("SteelSeries", steelseries::MODELS),
    ("Corsair", corsair::MODELS),
    ("HyperX", hyperx::MODELS),
    ("ASUS", asus::MODELS),
    ("ROCCAT", roccat::MODELS),
    ("Sony", sony::MODELS),
    ("Audeze", audeze::MODELS),
    ("Glorious", glorious::MODELS),
    ("Cooler Master", coolermaster::MODELS),
    ("MSI", msi::MODELS),
    ("Redragon", redragon::MODELS),
    ("Wooting", wooting::MODELS),
    ("Turtle Beach headsets", turtlebeach::MODELS),
    ("ATK / VXE / VGN / Lamzu (Compx)", compx::MODELS),
    ("Pulsar", pulsar::MODELS),
    ("Endgame Gear", endgamegear::MODELS),
];

/// Every supported model, in discovery order.
pub fn models() -> impl Iterator<Item = &'static Model> {
    VENDORS.into_iter().flat_map(|(_, m)| m)
}

/// Devices confirmed on real hardware; everything else is implemented from
/// public protocol documentation. Add a model here once someone verifies it.
const HARDWARE_VERIFIED: &[(u16, u16)] = &[(0x1532, 0x026b), (0x046d, 0x40a8), (0x1038, 0x12e5)];

/// Markdown list of every model. `docs/DEVICES.md` must match (a test
/// checks); regenerate with `hakod --list-devices > docs/DEVICES.md`.
pub fn device_list() -> String {
    let mut out = String::from(
        "# Supported devices\n\n\
         Generated by `hakod --list-devices` from `daemon/src/drivers`. Do not edit.\n\n\
         **Verified** devices have been tested on real hardware. All others are implemented\n\
         from public protocol documentation and are untested; reports welcome.\n\
         Features are discovered at runtime and shown in the UI per device.\n",
    );
    for (vendor, models) in VENDORS {
        out +=
            &format!("\n## {vendor}\n\n| Device | Type | USB IDs | Status |\n|---|---|---|---|\n");
        for m in models {
            let ids: Vec<String> = m
                .product_ids
                .iter()
                .map(|p| format!("`{:04x}:{p:04x}`", m.vendor_id))
                .collect();
            let verified = m
                .product_ids
                .iter()
                .any(|&p| HARDWARE_VERIFIED.contains(&(m.vendor_id, p)));
            let kind = match m.kind {
                DeviceKind::Keyboard => "Keyboard",
                DeviceKind::Mouse => "Mouse",
                DeviceKind::Headset => "Headset",
                DeviceKind::Other => "Receiver",
            };
            out += &format!(
                "| {} | {kind} | {} | {} |\n",
                m.name,
                ids.join(" "),
                if verified { "Verified" } else { "Untested" }
            );
        }
    }
    out
}

/// Markdown report of every hidraw node and what handles it, for support
/// requests: an unsupported device's IDs, interfaces and HID layout.
pub fn diagnose() -> Result<String> {
    let nodes = crate::hid::enumerate_hidraw()?;
    let mut out = String::from(
        "# hako device report\n\n\
         Attach this to a device-support request. Descriptors come from sysfs;\n\
         no device was written to.\n\n\
         | Node | USB ID | Bus | Iface | Name | Handled by | Report IDs | Usage pages |\n\
         |---|---|---|---|---|---|---|---|\n",
    );
    for n in &nodes {
        let same: Vec<&HidDeviceInfo> = nodes
            .iter()
            .filter(|d| d.vendor_id == n.vendor_id && d.product_id == n.product_id)
            .collect();
        let handler = match models()
            .find(|m| m.vendor_id == n.vendor_id && m.product_ids.contains(&n.product_id))
        {
            Some(m) => m.name.to_string(),
            None => fallback_model(&same).map_or("**unsupported**".into(), |m| {
                format!("{} (runtime probe)", m.name)
            }),
        };
        let desc = n.report_descriptor();
        let hex = |mut v: Vec<String>| {
            v.sort();
            v.dedup();
            if v.is_empty() {
                "-".into()
            } else {
                v.join(" ")
            }
        };
        out += &format!(
            "| {} | `{:04x}:{:04x}` | {:#04x} | {} | {} | {handler} | {} | {} |\n",
            n.path.display(),
            n.vendor_id,
            n.product_id,
            n.bus,
            n.interface.map_or("-".into(), |i| i.to_string()),
            n.name.replace('|', "/"),
            hex(crate::hid::report_ids(&desc)
                .iter()
                .map(|r| format!("{r:02x}"))
                .collect()),
            hex(crate::hid::usage_pages(&desc)
                .iter()
                .map(|u| format!("{u:04x}"))
                .collect()),
        );
    }
    Ok(out)
}

/// udev rules for every model. `udev/70-hako.rules` must match (a test
/// checks); regenerate with `hakod --udev-rules > udev/70-hako.rules`.
/// The file sorts before `73-seat-late.rules`, which applies `uaccess`.
pub fn udev_rules() -> String {
    // The active seat user only (uaccess ACL), never a group: a group would
    // let other local users read keyboards' raw HID input.
    let access = r#"MODE="0660", TAG+="uaccess""#;
    let mut out = String::from(
        "# Generated by `hakod --udev-rules` from daemon/src/drivers. Do not edit.\n\
         # Every node: a seat ACL (uaccess) for the logged-in user only, no group.\n",
    );
    for m in models() {
        out += &format!("\n# {}\n", m.name);
        for pid in m.product_ids {
            let (v, p) = (format!("{:04x}", m.vendor_id), format!("{pid:04x}"));
            out += &format!(
                "KERNEL==\"hidraw*\", SUBSYSTEM==\"hidraw\", ATTRS{{idVendor}}==\"{v}\", ATTRS{{idProduct}}==\"{p}\", {access}\n"
            );
            if m.usbfs {
                out += &format!(
                    "SUBSYSTEM==\"usb\", ATTR{{idVendor}}==\"{v}\", ATTR{{idProduct}}==\"{p}\", {access}\n"
                );
            }
            // Remaps read and grab the device's input nodes (receivers carry
            // their paired devices' input).
            if m.kind != DeviceKind::Headset {
                out += &format!(
                    "KERNEL==\"event*\", SUBSYSTEM==\"input\", ATTRS{{idVendor}}==\"{v}\", ATTRS{{idProduct}}==\"{p}\", TAG+=\"uaccess\"\n"
                );
            }
        }
    }
    // Bluetooth HID devices have no USB idVendor: match the HID device name
    // (`0005:VVVV:PPPP.NNNN`).
    for (vid, what) in FALLBACK_VENDORS {
        out += &format!(
            "\n# {what}\nKERNEL==\"hidraw*\", SUBSYSTEM==\"hidraw\", ATTRS{{idVendor}}==\"{vid:04x}\", {access}\n\
             KERNEL==\"hidraw*\", SUBSYSTEM==\"hidraw\", KERNELS==\"0005:{vid:04X}:*\", {access}\n"
        );
    }
    // QMK raw HID (usage page 0xFF60, usage 0x61) on any vendor's keyboard,
    // in every encoding the driver's probe accepts.
    out += &format!(
        "\n# QMK / VIA keyboards: raw HID interface (usage page 0xFF60, usage 0x61).\n\
         KERNEL==\"hidraw*\", SUBSYSTEM==\"hidraw\", PROGRAM=\"/bin/sh -c 'od -An -tx1 -v -w4096 /sys%p/device/report_descriptor | grep -qE \\\"{}\\\"'\", {access}\n",
        qmk::udev_pattern()
    );
    // HID LampArray (usage page 0x59, usage 0x01) in every encoding the
    // driver's parser accepts.
    out += &format!(
        "\n# HID LampArray / Dynamic Lighting devices (usage page 0x59, usage 0x01).\n\
         KERNEL==\"hidraw*\", SUBSYSTEM==\"hidraw\", PROGRAM=\"/bin/sh -c 'od -An -tx1 -v -w4096 /sys%p/device/report_descriptor | grep -qE \\\"{}\\\"'\", {access}\n",
        lamparray::udev_pattern()
    );
    out += &format!(
        "\n# Host-side remaps and macros inject through uinput.\n\
         KERNEL==\"uinput\", SUBSYSTEM==\"misc\", {access}, OPTIONS+=\"static_node=uinput\"\n"
    );
    // Hotkeys listen on every keyboard and mouse (laptop and unknown ones
    // too), and generic remaps grab them. `ID_INPUT_*` comes from udev's
    // builtin `input_id` (60-input-id.rules), set before this file. Seat
    // ACL only: the active session's user, never a group.
    out += "\n# App hotkeys and generic remaps: every keyboard and mouse (seat ACL only).\n\
         KERNEL==\"event*\", SUBSYSTEM==\"input\", ENV{ID_INPUT_KEYBOARD}==\"1\", TAG+=\"uaccess\"\n\
         KERNEL==\"event*\", SUBSYSTEM==\"input\", ENV{ID_INPUT_MOUSE}==\"1\", TAG+=\"uaccess\"\n";
    out
}

/// ERE for a udev rule over `od -An -tx1` output (" xx" per byte): an
/// application collection with usage `page` then `usage`, or the one
/// extended usage `extended`; any global / local items between, every item
/// in any data size. Arguments are alternations of an item's encodings.
pub fn udev_application(page: &str, usage: &str, extended: &str) -> String {
    let byte = " [0-9a-f]{2}";
    // Non-main short items: type bits (2-3) global or local, by data size.
    let item = format!(
        "( [0-9a-f][48]| [0-9a-f][59]{byte}| [0-9a-f][6a]{}| [0-9a-f][7b]{})",
        byte.repeat(2),
        byte.repeat(4)
    );
    let collection = "( a1 01| a2 01 00| a3 01 00 00 00)";
    format!("({page}{item}*{usage}|{extended}){item}*{collection}")
}

pub trait DeviceAdapter: Send {
    fn id(&self) -> &DeviceId;
    fn snapshot(&self) -> DeviceSnapshot;
    fn set(&mut self, key: SettingKey, value: SettingValue) -> Result<()>;
    /// Several values the daemon has already checked, written together (a
    /// colour's three channels). By default one `set` each; a driver whose
    /// one write carries several of them overrides it (see [`set_colors`]).
    fn set_many(&mut self, values: &[(SettingKey, SettingValue)]) -> Result<()> {
        set_each(self, values)
    }
    fn tick(&mut self) -> Result<()>;
    fn shutdown(&mut self);
    /// How often `tick` runs. Shorten it (e.g. ~50 ms) for devices whose
    /// lighting must be re-sent continuously; may change between ticks.
    fn tick_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(1)
    }
}

/// Make values loaded from a device file safe to send before the first write:
/// an invalid slider value becomes the nearest valid one, any other invalid
/// value is dropped (the driver's default or the device's own value applies).
/// Read-only and blocked controls are left alone. Call it once `controls` is
/// known and before anything from `settings` reaches the hardware.
pub fn sanitize_saved(settings: &mut SettingsMap, controls: &[SettingMeta]) {
    for meta in controls {
        if meta.read_only || meta.kind == ControlKind::ReadOnly || meta.blocked.is_some() {
            continue;
        }
        let key = meta.key.as_str();
        let Some(value) = settings.get(key) else {
            continue;
        };
        if meta.validate(value).is_ok() {
            continue;
        }
        match meta.nearest_valid(value) {
            Some(fixed) => {
                warn!("saved {key} {value:?} is invalid; using {fixed:?}");
                settings.insert(key.to_string(), fixed);
            }
            None => {
                warn!("saved {key} {value:?} is invalid; ignoring it");
                settings.remove(key);
            }
        }
    }
}

/// One `set` per value, in order: what `set_many` does by default.
pub fn set_each<A: DeviceAdapter + ?Sized>(
    a: &mut A,
    values: &[(SettingKey, SettingValue)],
) -> Result<()> {
    values.iter().try_for_each(|(k, v)| a.set(*k, v.clone()))
}

const COLOR_KEYS: [SettingKey; 3] = [SettingKey::ColorR, SettingKey::ColorG, SettingKey::ColorB];

/// `set_many` for a driver whose `set` of a colour channel stores it in
/// `maps` (the live settings first) and re-sends the lighting built from all
/// three channels: the other channels are stored first, so one `set` writes
/// the lighting once. A changed channel goes through `set`, so its own change
/// checks (e.g. what save mode stores) see the change, and its value shows
/// whether `set` rolled back; the stored channels then roll back with it, and
/// the old colour is sent again (the lighting `set` restored already held the
/// other new channels). Anything but distinct colour channels is set one by one.
pub fn set_colors<A: DeviceAdapter>(
    a: &mut A,
    values: &[(SettingKey, SettingValue)],
    maps: for<'a> fn(&'a mut A) -> Vec<&'a mut SettingsMap>,
) -> Result<()> {
    let colors = values
        .iter()
        .enumerate()
        .all(|(i, (k, _))| COLOR_KEYS.contains(k) && values[..i].iter().all(|(o, _)| o != k));
    if values.is_empty() || !colors {
        return set_each(a, values);
    }
    let before: Vec<SettingsMap> = maps(a).into_iter().map(|m| m.clone()).collect();
    let restore = |a: &mut A| {
        for (m, b) in maps(a).into_iter().zip(&before) {
            *m = b.clone();
        }
    };
    let changed = |k: SettingKey, v: &SettingValue| get_setting(&before[0], k) != Some(v);
    let last = values
        .iter()
        .rposition(|(k, v)| changed(*k, v))
        .unwrap_or(values.len() - 1);
    for (k, v) in values[..last].iter().chain(&values[last + 1..]) {
        for m in maps(a) {
            merge_setting(m, *k, v.clone());
        }
    }
    let (key, value) = &values[last];
    let Err(e) = a.set(*key, value.clone()) else {
        return Ok(());
    };
    if get_setting(&*maps(a)[0], *key) == Some(value) {
        return Err(e);
    }
    restore(a);
    if !values[..last].iter().any(|(k, v)| changed(*k, v)) {
        return Err(e);
    }
    // Sent as a change back from the new value (preferably a channel that
    // changed), so the driver writes it like any change (save mode stores it).
    let resend = values
        .iter()
        .filter_map(|(k, v)| Some((*k, v, get_setting(&before[0], *k)?.clone())))
        .max_by_key(|(_, v, old)| *v != old);
    let restored = match resend {
        Some((k, new, old)) => {
            for m in maps(a) {
                merge_setting(m, k, new.clone());
            }
            let r = a.set(k, old);
            restore(a);
            r
        }
        None => Err(anyhow::anyhow!("no previous colour is known")),
    };
    match restored {
        Ok(()) => Err(e),
        Err(re) => Err(anyhow::anyhow!(
            "{e:#}; restoring the previous colour also failed ({re:#}), the device may show part of the change"
        )),
    }
}

/// Shown when a known device is plugged in but hidraw cannot be opened (usually permissions).
pub struct PlaceholderAdapter {
    id: DeviceId,
    kind: DeviceKind,
    name: String,
    error: String,
}

impl PlaceholderAdapter {
    pub fn permission_denied(
        id: DeviceId,
        kind: DeviceKind,
        name: &str,
        detail: &anyhow::Error,
    ) -> Self {
        let detail = format!("{detail:#}");
        let error = if detail.contains("Permission denied") || detail.contains("permission") {
            format!(
                "Cannot open device ({detail}). Install udev rules:\n  sudo install -m 644 udev/70-hako.rules /etc/udev/rules.d/\n  sudo udevadm control --reload-rules && sudo udevadm trigger\nThen unplug/replug and restart hakod."
            )
        } else {
            detail
        };
        Self {
            id,
            kind,
            name: name.into(),
            error,
        }
    }
}

impl DeviceAdapter for PlaceholderAdapter {
    fn id(&self) -> &DeviceId {
        &self.id
    }

    fn snapshot(&self) -> DeviceSnapshot {
        DeviceSnapshot {
            id: self.id.clone(),
            kind: self.kind,
            name: self.name.clone(),
            connected: false,
            batteries: vec![],
            settings: Default::default(),
            controls: vec![],
            last_error: Some(self.error.clone()),
        }
    }

    fn set(&mut self, _key: SettingKey, _value: SettingValue) -> Result<()> {
        bail!("{}", self.error)
    }

    fn tick(&mut self) -> Result<()> {
        Ok(())
    }

    fn shutdown(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_saved_fixes_or_drops_invalid_values() {
        let controls = [
            SettingMeta::slider(SettingKey::MicVolume, "Mic", 0.0, 10.0, 1.0),
            SettingMeta::toggle(SettingKey::GameMode, "G"),
            SettingMeta::readonly(SettingKey::Dpi, "D", 0.0, 100.0),
        ];
        let mut s = SettingsMap::new();
        s.insert("mic_volume".into(), SettingValue::Int(266));
        s.insert("game_mode".into(), SettingValue::Int(3));
        s.insert("dpi".into(), SettingValue::Int(500));
        sanitize_saved(&mut s, &controls);
        assert_eq!(s.get("mic_volume"), Some(&SettingValue::Int(10)));
        assert_eq!(s.get("game_mode"), None);
        assert_eq!(s.get("dpi"), Some(&SettingValue::Int(500)));
    }

    #[test]
    fn device_list_file_matches_driver_registry() {
        assert_eq!(
            include_str!("../../../docs/DEVICES.md"),
            super::device_list(),
            "run: cargo run -p hakod -- --list-devices > docs/DEVICES.md"
        );
    }

    #[test]
    fn udev_rules_file_matches_driver_registry() {
        assert_eq!(
            include_str!("../../../udev/70-hako.rules"),
            super::udev_rules(),
            "run: cargo run -p hakod -- --udev-rules > udev/70-hako.rules"
        );
    }

    /// What the rules grant, independent of how they are generated.
    #[test]
    fn udev_rules_grant_the_seat_user_only() {
        let rules = super::udev_rules();
        let lines: Vec<&str> = rules.lines().filter(|l| !l.starts_with('#')).collect();
        assert!(!rules.contains("GROUP="), "no group may read raw input");
        assert!(!rules.contains("0666"));
        assert!(lines
            .iter()
            .filter(|l| !l.is_empty())
            .all(|l| l.contains(r#"TAG+="uaccess""#)));
        assert!(lines.contains(
            &r#"KERNEL=="uinput", SUBSYSTEM=="misc", MODE="0660", TAG+="uaccess", OPTIONS+="static_node=uinput""#
        ));
        let has = |kernel: &str, vid: &str, pid: &str| {
            let ids = format!(r#"ATTRS{{idVendor}}=="{vid}", ATTRS{{idProduct}}=="{pid}""#);
            lines
                .iter()
                .any(|l| l.starts_with(&format!(r#"KERNEL=="{kernel}""#)) && l.contains(&ids))
        };
        for m in super::models().filter(|m| m.kind != DeviceKind::Headset) {
            for pid in m.product_ids {
                let (v, p) = (format!("{:04x}", m.vendor_id), format!("{pid:04x}"));
                assert!(has("event*", &v, &p), "{v}:{p} remap input ({})", m.name);
            }
        }
        // Reference hardware: PRO 2 receiver, Huntsman V2 TKL (usbfs
        // fallback), Arctis Nova Pro (no input nodes needed).
        assert!(has("hidraw*", "046d", "c543") && has("event*", "046d", "c543"));
        assert!(has("hidraw*", "1532", "026b") && has("event*", "1532", "026b"));
        assert!(lines.contains(
            &r#"SUBSYSTEM=="usb", ATTR{idVendor}=="1532", ATTR{idProduct}=="026b", MODE="0660", TAG+="uaccess""#
        ));
        assert!(has("hidraw*", "1038", "12e5") && !has("event*", "1038", "12e5"));
        // Hotkeys: any keyboard / mouse, by udev's own classification.
        for class in ["KEYBOARD", "MOUSE"] {
            let rule = format!(
                r#"KERNEL=="event*", SUBSYSTEM=="input", ENV{{ID_INPUT_{class}}}=="1", TAG+="uaccess""#
            );
            assert!(lines.contains(&rule.as_str()), "{rule}");
        }
        // Unlisted Logitech HID++ devices over USB and over Bluetooth (no
        // USB idVendor there; the HID device is `0005:046D:<pid>.<n>`).
        assert!(lines.contains(
            &r#"KERNEL=="hidraw*", SUBSYSTEM=="hidraw", ATTRS{idVendor}=="046d", MODE="0660", TAG+="uaccess""#
        ));
        assert!(lines.contains(
            &r#"KERNEL=="hidraw*", SUBSYSTEM=="hidraw", KERNELS=="0005:046D:*", MODE="0660", TAG+="uaccess""#
        ));
    }

    #[test]
    fn no_two_models_claim_the_same_usb_id() {
        let mut seen = std::collections::HashSet::new();
        for m in super::models() {
            assert!(!m.product_ids.is_empty(), "{} lists no PIDs", m.name);
            for &pid in m.product_ids {
                assert!(
                    seen.insert((m.vendor_id, pid)),
                    "{:04x}:{pid:04x} claimed twice ({})",
                    m.vendor_id,
                    m.name
                );
            }
        }
    }

    #[test]
    fn a_crashing_probe_is_skipped_once_and_for_good() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CRASHES: AtomicUsize = AtomicUsize::new(0);
        fn crash(_: &[&HidDeviceInfo]) -> Option<Fallback> {
            CRASHES.fetch_add(1, Ordering::SeqCst);
            panic!("probe bug");
        }
        fn accept(_: &[&HidDeviceInfo]) -> Option<Fallback> {
            Some(Fallback {
                kind: DeviceKind::Other,
                name: "Lamp".into(),
                open: |_, _| Ok(Vec::new()),
            })
        }
        let node = HidDeviceInfo {
            path: "/dev/hidraw0".into(),
            vendor_id: 0x1d50,
            product_id: 0x6a6b,
            interface: None,
            uniq: String::new(),
            bus: crate::hid::BUS_USB,
            name: String::new(),
            sys: "/sys/nonexistent".into(),
        };
        let mut crashed = Vec::new();
        for _ in 0..3 {
            let (n, fb) = first_probe(&[crash, accept], &[&node], &mut crashed).unwrap();
            assert_eq!((n, fb.name.as_str()), (1, "Lamp"));
        }
        assert_eq!(CRASHES.load(Ordering::SeqCst), 1);
        assert_eq!(crashed, [(0x1d50, 0x6a6b, 0)]);
    }

    #[test]
    fn table_models_match_at_any_address_and_probed_ones_by_address() {
        let m = super::models().next().unwrap();
        let copy = Model { open: m.open, ..*m };
        assert!(m.same(&copy) && copy.same(m));
        // A device the generic probe accepted, then a specific one.
        let probed = |name| Model {
            vendor_id: 0x1d50,
            product_ids: &[0x6a6b],
            kind: DeviceKind::Mouse,
            name,
            usbfs: false,
            multi: false,
            open: m.open,
        };
        let (generic, specific) = (probed("Mouse"), probed("Mouse"));
        assert!(generic.same(&generic) && generic.same_ids(&specific));
        assert!(!generic.same(&specific));
    }

    /// Stores what it is set to and counts lighting writes; the next `fail`
    /// writes fail and keep the value (`revert` false) or put the old one
    /// back and send the lighting it started from again. `shown` is what the
    /// device last got.
    struct Lamp {
        id: DeviceId,
        settings: SettingsMap,
        shown: SettingsMap,
        writes: usize,
        fail: usize,
        revert: bool,
    }

    impl DeviceAdapter for Lamp {
        fn id(&self) -> &DeviceId {
            &self.id
        }
        fn snapshot(&self) -> DeviceSnapshot {
            unimplemented!()
        }
        fn set(&mut self, key: SettingKey, value: SettingValue) -> Result<()> {
            let before = self.settings.clone();
            merge_setting(&mut self.settings, key, value);
            self.writes += 1;
            if self.fail > 0 {
                self.fail -= 1;
                if self.revert {
                    self.settings = before;
                    self.shown = self.settings.clone();
                }
                anyhow::bail!("unplugged");
            }
            self.shown = self.settings.clone();
            Ok(())
        }
        fn set_many(&mut self, values: &[(SettingKey, SettingValue)]) -> Result<()> {
            set_colors(self, values, |a| vec![&mut a.settings])
        }
        fn tick(&mut self) -> Result<()> {
            Ok(())
        }
        fn shutdown(&mut self) {}
    }

    #[test]
    fn a_color_batch_is_one_write_and_fails_as_one() {
        let int = SettingValue::Int;
        let rgb = |r, g, b| {
            [
                (SettingKey::ColorR, int(r)),
                (SettingKey::ColorG, int(g)),
                (SettingKey::ColorB, int(b)),
            ]
        };
        let lamp = |fail, revert| {
            let settings: SettingsMap = rgb(9, 9, 9)
                .into_iter()
                .map(|(k, v)| (k.as_str().into(), v))
                .collect();
            Lamp {
                id: DeviceId {
                    vendor_id: 1,
                    product_id: 2,
                    instance: "lamp".into(),
                },
                shown: settings.clone(),
                settings,
                writes: 0,
                fail,
                revert,
            }
        };
        let channels =
            |m: &SettingsMap| COLOR_KEYS.map(|k| get_setting(m, k).and_then(|v| v.as_int()));
        let stored = |a: &Lamp| channels(&a.settings);

        let mut a = lamp(0, true);
        a.set_many(&rgb(1, 2, 3)).unwrap();
        assert_eq!((a.writes, stored(&a)), (1, [Some(1), Some(2), Some(3)]));
        // Only the first channel changes: it is the one `set` sees.
        a.set_many(&rgb(4, 2, 3)).unwrap();
        assert_eq!((a.writes, stored(&a)), (2, [Some(4), Some(2), Some(3)]));

        // A failed write the driver rolls back takes the whole colour back,
        // on the device too: the old colour is sent again.
        let mut a = lamp(1, true);
        assert!(a.set_many(&rgb(1, 9, 3)).is_err());
        assert_eq!((a.writes, stored(&a)), (2, [Some(9); 3]));
        assert_eq!(channels(&a.shown), [Some(9); 3]);
        // A single changed channel: the driver's own rollback is enough.
        let mut a = lamp(1, true);
        assert!(a.set_many(&rgb(9, 9, 3)).is_err());
        assert_eq!((a.writes, channels(&a.shown)), (1, [Some(9); 3]));
        // Sending it again fails too: the error says so.
        let mut a = lamp(2, true);
        let e = a.set_many(&rgb(1, 9, 3)).unwrap_err();
        assert!(
            format!("{e:#}").contains("restoring the previous colour also failed"),
            "{e:#}"
        );
        assert_eq!(stored(&a), [Some(9); 3]);
        // A driver that keeps a failed value keeps the whole colour.
        let mut a = lamp(1, false);
        assert!(a.set_many(&rgb(1, 9, 3)).is_err());
        assert_eq!((a.writes, stored(&a)), (1, [Some(1), Some(9), Some(3)]));

        // Anything else is one `set` per value.
        let mut a = lamp(0, true);
        let mixed = [
            (SettingKey::Brightness, int(50)),
            (SettingKey::ColorR, int(1)),
        ];
        a.set_many(&mixed).unwrap();
        a.set_many(&[(SettingKey::ColorR, int(2)), (SettingKey::ColorR, int(3))])
            .unwrap();
        assert_eq!((a.writes, stored(&a)[0]), (4, Some(3)));
    }
}
