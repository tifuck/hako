//! HyperX mice.
//!
//! - Universal: NGENUITY's "universal" protocol (ngenuity-linux-cli
//!   `docs/protocol/universal.md`): 64-byte `<cmd> <sub> <payload>` reports on
//!   the vendor interface, replies `cmd+1`, `ff` acks, `fb` events. Every write
//!   targets profile slot 0 (live); a mouse power cycle reloads slot 1 (onboard)
//!   into it. Saga Pro IDs, interfaces, the live `32 01 00 ..` table, `40 01`
//!   and `50 02` from HyperX Saga Control `docs/protocol-notes.md`.
//!   Save to device memory (owner opt-in) does what NGENUITY's Save does for
//!   the DPI table and brightness: the live slot-0 value is copied to slot 1
//!   (`32 01 01 00 ..`, `40 01 01 00 ..`). ngenuity-linux-cli (`cli.py`
//!   `target_slots`, tested on the Haste 2 Wireless) and Saga Control
//!   (`protocol.py` `build_dpi_packet` / `save_rgb_profile`, Saga Pro) agree on
//!   both; both slots are read and checked first and slot 1 is read back after.
//!   NGENUITY's Save also sends the lift-off sensor packet to slot 1 on the
//!   Haste 2 Wireless (saved the same way) but only to the live slot on the
//!   Saga Pro (not saved); lighting presets are never written by NGENUITY and
//!   stay live (docs/onboard-writes/hyperx.md). NGENUITY waits for the `ff`
//!   ack of every packet: the first one decides, status 1 means send again
//!   (three times at most); a mouse's `fb 0a` / `53 01` link flag re-applies
//!   everything after a wake.
//!   DPI stages 1-5 and the active stage are fields of the same live table
//!   (`[5]` enabled-stage mask, `[6]` active stage, 0-based; universal.md
//!   §3.3); changing them only writes slot 0.
//! - Dart: OpenRGB `HyperXPulsefireDartController` layout, `d2 <led> <mode> 08
//!   RGB RGB <brightness> <speed>`; `d0` polling rate and the `51` heartbeat
//!   (battery) from the santeri3700 notes and PlasmaNGenuity; DPI stages
//!   `d3 02 <stage> 02 <DPI/50 u16 LE>` and active stage `d3 00 00 01 <stage>`
//!   from the same notes and their `ngenuity_initialization_2` capture; the
//!   enabled-stage mask `d3 01 00 01 <mask>` and the `ff 03` status report
//!   (stage, charging, link, reset) from NGENUITY. Volatile until a `de ff`
//!   save, which NGENUITY sends too (always `ff`): an owner opt-in.
//!
//! Surge, FPS Pro, Core, Raid and the original Haste stream their lighting:
//! see `pulsefire.rs`.

use super::{
    exchange, int, lighting_controls, open_node, pad, read_reports, rgb, text, Node, Spec,
};
use super::{HP, KINGSTON};
use crate::drivers::{DeviceAdapter, DriverCtx, Opened};
use crate::hid::HidrawDevice;
use anyhow::{bail, Context, Result};
use hako_core::catalog::{SettingKey, SettingMeta, SettingOption, SettingValue, SettingsMap};
use hako_core::config::{get_setting, merge_setting, ConfigPaths};
use hako_core::device::{BatteryState, DeviceId, DeviceKind, DeviceSnapshot};
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Family {
    Universal {
        links: &'static [Link],
        caps: Caps,
    },
    /// Pulsefire Dart and its relatives (`d2` lighting, `d0` rate, `51` heartbeat).
    Dart {
        /// DPI stages (`d3`); the Haste Wireless takes raw register values.
        dpi: bool,
        /// Per-LED ids for the static, breathing and reactive modes.
        leds: &'static [u8],
        /// Interface of the cable PID (the dongle is interface 2).
        cable_iface: u32,
        /// Why the `de ff` save is not offered (`None`: researched).
        save_blocked: Option<&'static str>,
    },
}

const DART_LEDS: &[u8] = &[DART_LED_SCROLL, DART_LED_LOGO];

/// One PID of a universal-protocol mouse: its vendor interface, whether it is
/// the cable (always linked) and how many [`RATE_CODES`] it offers over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Link {
    pid: u16,
    iface: u32,
    cabled: bool,
    rates: usize,
}

const fn link(pid: u16, iface: u32, cabled: bool, rates: usize) -> Link {
    Link {
        pid,
        iface,
        cabled,
        rates,
    }
}

/// Per-model features of a universal-protocol mouse (NGENUITY's
/// `NGenuity2.Devices.Universals.Mouses` classes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Caps {
    kind: DeviceKind,
    /// DPI table, report rate (mice); keyboards only have brightness.
    dpi: bool,
    /// Answers `50 02` (battery).
    battery: bool,
    /// The `42 02` firmware presets (only tested on the Haste 2 Wireless).
    presets: bool,
    /// Highest DPI (lowest is 200).
    max_dpi: u32,
    /// Lift-off distance setting (`36 01`).
    lift: bool,
    /// NGENUITY's Save copies lift-off to the onboard slot (Haste 2 Wireless
    /// only; the Saga Pro's save sends it to the live slot).
    save_lift: bool,
    /// Why the slot-1 save is not offered (`None`: researched for the model).
    save_blocked: Option<&'static str>,
}

/// docs/onboard-writes/hyperx.md rates the slot-1 copy for two models only.
const SAVE_UNRESEARCHED: &str = "the onboard profile (slot 1) write is only researched for the \
Haste 2 Wireless and the Saga Pro, not for this model";

const HASTE_2_WIRELESS_CAPS: Caps = Caps {
    presets: true,
    save_lift: true,
    save_blocked: None,
    ..STANDARD
};

/// What most models share: 200-26000 DPI, lift-off, brightness only.
const STANDARD: Caps = Caps {
    kind: DeviceKind::Mouse,
    dpi: true,
    battery: true,
    presets: false,
    max_dpi: 26000,
    lift: true,
    save_lift: false,
    save_blocked: Some(SAVE_UNRESEARCHED),
};

/// NGENUITY's universal keyboards (Alloy Rise family): the same report space,
/// with brightness (`40 01`) as the one control hako can set; their lighting
/// is per-key frame uploads that are not documented here. Rise and Rise 75 are
/// cable-only (no battery); the Rise 75 Wireless has a dongle and a cable PID.
const KEYBOARD: Caps = Caps {
    kind: DeviceKind::Keyboard,
    dpi: false,
    battery: false,
    presets: false,
    max_dpi: 0,
    lift: false,
    save_lift: false,
    save_blocked: Some(SAVE_UNRESEARCHED),
};
const KEYBOARD_WIRELESS: Caps = Caps {
    battery: true,
    ..KEYBOARD
};

/// Rates over a cable or a dongle: [`RATE_CODES`] up to 1000, 4000 or 8000 Hz.
const R1K: usize = 4;
const R4K: usize = 6;
const R8K: usize = 7;

/// Dongle 03f0:0f98, vendor interface 2 (usage page ff00); cable 0d97 (NGENUITY
/// `HyperXDeviceUtils`).
pub(super) const HASTE_2_WIRELESS: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste 2 Wireless",
    vid: HP,
    pids: &[0x0f98, 0x0d97],
    family: Family::Universal {
        links: &[link(0x0f98, 2, false, R1K), link(0x0d97, 2, true, R1K)],
        caps: HASTE_2_WIRELESS_CAPS,
    },
};
/// Dongle 06bf (config node on interface 3), cable 04bf (interface 2).
/// 2000 / 4000 Hz only over the dongle.
pub(super) const SAGA_PRO: Spec<Family> = Spec {
    name: "HyperX Pulsefire Saga Pro",
    vid: HP,
    pids: &[0x06bf, 0x04bf],
    family: Family::Universal {
        links: &[link(0x06bf, 3, false, R4K), link(0x04bf, 2, true, R1K)],
        caps: Caps {
            save_blocked: None,
            ..STANDARD
        },
    },
};
/// NGENUITY's universal mice with no extra protocol: PIDs, interfaces, rate
/// and DPI limits from `NGenuity2.Devices.Universals.Mouses` and
/// `HyperXDeviceUtils` (`docs/vendor-re/hyperx.md` §3). Dongle first.
pub(super) const HASTE_2: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste 2",
    vid: HP,
    pids: &[0x0b97],
    family: Family::Universal {
        links: &[link(0x0b97, 2, true, R8K)],
        caps: STANDARD,
    },
};
pub(super) const HASTE_2_MINI_WIRELESS: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste 2 Mini Wireless",
    vid: HP,
    pids: &[0x0da0, 0x0ba0],
    family: Family::Universal {
        links: &[link(0x0da0, 2, false, R1K), link(0x0ba0, 2, true, R1K)],
        caps: STANDARD,
    },
};
pub(super) const HASTE_2_S_WIRELESS: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste 2 S Wireless",
    vid: HP,
    pids: &[0x0bb8, 0x0ab8],
    family: Family::Universal {
        links: &[link(0x0bb8, 2, false, R1K), link(0x0ab8, 2, true, R1K)],
        caps: STANDARD,
    },
};
pub(super) const HASTE_2_CORE: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste 2 Core",
    vid: HP,
    pids: &[0x04b5],
    family: Family::Universal {
        links: &[link(0x04b5, 2, true, R1K)],
        caps: Caps {
            max_dpi: 8000,
            lift: false,
            ..STANDARD
        },
    },
};
pub(super) const HASTE_2_CORE_WIRELESS: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste 2 Core Wireless",
    vid: HP,
    pids: &[0x0ab5],
    family: Family::Universal {
        links: &[link(0x0ab5, 2, false, R1K)],
        caps: Caps {
            max_dpi: 12000,
            lift: false,
            ..STANDARD
        },
    },
};
/// Dongle on interface 3, cable on 2; 4000 Hz only over the dongle.
pub(super) const HASTE_2_PRO: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste 2 Pro",
    vid: HP,
    pids: &[0x0cbd, 0x0abd],
    family: Family::Universal {
        links: &[link(0x0cbd, 3, false, R4K), link(0x0abd, 2, true, R1K)],
        caps: STANDARD,
    },
};
pub(super) const FUSE_WIRELESS: Spec<Family> = Spec {
    name: "HyperX Pulsefire Fuse Wireless",
    vid: HP,
    pids: &[0x0fbd],
    family: Family::Universal {
        links: &[link(0x0fbd, 2, false, R1K)],
        caps: Caps {
            max_dpi: 12000,
            lift: false,
            ..STANDARD
        },
    },
};
pub(super) const ALLOY_RISE: Spec<Family> = Spec {
    name: "HyperX Alloy Rise",
    vid: HP,
    pids: &[0x0fa0],
    family: Family::Universal {
        links: &[link(0x0fa0, 2, true, 0)],
        caps: KEYBOARD,
    },
};
pub(super) const ALLOY_RISE_75: Spec<Family> = Spec {
    name: "HyperX Alloy Rise 75",
    vid: HP,
    pids: &[0x02a1],
    family: Family::Universal {
        links: &[link(0x02a1, 2, true, 0)],
        caps: KEYBOARD,
    },
};
/// Dongle 01b9, keyboard on its cable 0eb8 (both interface 2).
pub(super) const ALLOY_RISE_75_WIRELESS: Spec<Family> = Spec {
    name: "HyperX Alloy Rise 75 Wireless",
    vid: HP,
    pids: &[0x01b9, 0x0eb8],
    family: Family::Universal {
        links: &[link(0x01b9, 2, false, 0), link(0x0eb8, 2, true, 0)],
        caps: KEYBOARD_WIRELESS,
    },
};
pub(super) const SAGA: Spec<Family> = Spec {
    name: "HyperX Pulsefire Saga",
    vid: HP,
    pids: &[0x0ebe],
    family: Family::Universal {
        links: &[link(0x0ebe, 2, true, R8K)],
        caps: STANDARD,
    },
};
/// Wireless dongle first (interface 2), cable second (interface 1).
pub(super) const DART: Spec<Family> = Spec {
    name: "HyperX Pulsefire Dart",
    vid: KINGSTON,
    pids: &[0x16e1, 0x16e2],
    family: DART_FAMILY,
};
pub(super) const DART_HP: Spec<Family> = Spec {
    name: "HyperX Pulsefire Dart",
    vid: HP,
    pids: &[0x068e, 0x088e],
    family: DART_FAMILY,
};
/// NGENUITY's `MousePulsefireHasteWireless` mirrors the Dart's command classes
/// (lighting `d2`, rate `d0`, battery `51`, link `46 00`) with one LED (id 0, the
/// wheel) and DPI stages as raw register bytes (not documented here, so none).
/// Dongle 028e and cable 048e are both interface 2.
pub(super) const HASTE_WIRELESS: Spec<Family> = Spec {
    name: "HyperX Pulsefire Haste Wireless",
    vid: HP,
    pids: &[0x028e, 0x048e],
    family: Family::Dart {
        dpi: false,
        leds: &[DART_LED_LOGO],
        cable_iface: 2,
        save_blocked: Some(
            "the Dart's `de ff` save is not verified on the Haste Wireless: NGENUITY's save for \
             it carries a SaveType byte whose payload was not compared (docs/vendor-re/hyperx.md)",
        ),
    },
};

const DART_FAMILY: Family = Family::Dart {
    dpi: true,
    leds: DART_LEDS,
    cable_iface: 1,
    save_blocked: None,
};

#[cfg(test)]
pub(super) const ALL: &[&Spec<Family>] = &[
    &HASTE_2_WIRELESS,
    &SAGA_PRO,
    &HASTE_2,
    &HASTE_2_MINI_WIRELESS,
    &HASTE_2_S_WIRELESS,
    &HASTE_2_CORE,
    &HASTE_2_CORE_WIRELESS,
    &HASTE_2_PRO,
    &FUSE_WIRELESS,
    &SAGA,
    &ALLOY_RISE,
    &ALLOY_RISE_75,
    &ALLOY_RISE_75_WIRELESS,
    &DART,
    &DART_HP,
    &HASTE_WIRELESS,
];

pub(super) fn open(spec: &'static Spec<Family>, pid: u16, ctx: &DriverCtx) -> Opened {
    let paths = ctx.paths.clone();
    Ok(vec![match spec.family {
        Family::Universal { .. } => Box::new(UniversalMouse::open(spec, pid, paths)?),
        Family::Dart { .. } => {
            Box::new(DartMouse::open(spec, pid, paths)?) as Box<dyn DeviceAdapter>
        }
    }])
}

// ── Universal protocol ──────────────────────────────────────────────────────

/// Profile slot 0 = live. Slot 1 is the onboard profile, written only by the
/// owner's save-to-device mode.
const LIVE: [u8; 2] = [0x00, 0x00];
const SAVED: [u8; 2] = [0x01, 0x00];

/// DPI codes of 200..=26000 DPI (DPI / 50 - 1).
const DPI_CODES: std::ops::RangeInclusive<u16> = 3..=519;

const STAGES: [SettingKey; 5] = [
    SettingKey::DpiStage1,
    SettingKey::DpiStage2,
    SettingKey::DpiStage3,
    SettingKey::DpiStage4,
    SettingKey::DpiStage5,
];

/// Every setting held in the `32 01` DPI table.
const TABLE_KEYS: [SettingKey; 8] = [
    SettingKey::Dpi,
    SettingKey::ReportRate,
    SettingKey::DpiStageActive,
    SettingKey::DpiStage1,
    SettingKey::DpiStage2,
    SettingKey::DpiStage3,
    SettingKey::DpiStage4,
    SettingKey::DpiStage5,
];

/// UniversalPollingRate codes.
const RATE_CODES: [(i64, u8); 7] = [
    (125, 0x40),
    (250, 0x20),
    (500, 0x10),
    (1000, 0x08),
    (2000, 0x04),
    (4000, 0x02),
    (8000, 0x01),
];

fn uni(cmd: u8, sub: u8, payload: &[u8]) -> Vec<u8> {
    let mut p = pad(&[cmd, sub], 64);
    p[2..2 + payload.len()].copy_from_slice(payload);
    p
}

fn is_reply(r: &[u8], cmd: u8, sub: u8) -> bool {
    matches!(r, [c, s, ..] if *c == cmd + 1 && *s == sub)
}

/// `ff 01 <12-byte device id> <cmd> <sub> <status>`: the status of the ack for
/// `cmd, sub` (NGENUITY `SetCommandsAck` reads bytes 14..=16 and ignores the id).
fn ack_status(r: &[u8], cmd: u8, sub: u8) -> Option<u8> {
    match r {
        [0xff, 0x01, rest @ ..] if rest.get(12..14) == Some(&[cmd, sub]) => rest.get(14).copied(),
        _ => None,
    }
}

/// NGENUITY's `AckResult`: 0 success, 1 failure (resent up to three times).
const ACK_FAILURE: u8 = 1;
const ACK_RETRIES: usize = 3;
/// NGENUITY's `AckChannel.ReadAsync` default.
const ACK_WAIT: Duration = Duration::from_millis(500);

/// Writes whose only answer is the dongle's ack (`32 01` DPI table, `36 01`
/// sensor, `40 01` brightness); everything else is waited for to its reply.
fn is_write(cmd: u8, sub: u8) -> bool {
    sub == 0x01 && matches!(cmd, 0x32 | 0x36 | 0x40)
}

/// `33 02`: \[2\] rate, \[3\] stage mask, \[4\] active stage, [5 + 5i] stage i =
/// u16 LE (DPI / 50 - 1) + RGB. Returns (active DPI, rate in Hz).
fn parse_dpi(r: &[u8]) -> Option<(i64, Option<i64>)> {
    let [0x33, 0x02, rate, _, active, ..] = r else {
        return None;
    };
    let at = 5 + 5 * usize::from(*active);
    let code = u16::from_le_bytes(r.get(at..at + 2)?.try_into().ok()?);
    let hz = RATE_CODES
        .iter()
        .find(|(_, c)| c == rate)
        .map(|(hz, _)| *hz);
    Some(((i64::from(code) + 1) * 50, hz))
}

/// `33 02`: enabled-stage mask, active stage (0-based) and the DPI of
/// stages 1-5 (`None` when disabled).
fn parse_stages(r: &[u8]) -> Option<(u8, u8, [Option<i64>; 5])> {
    let [0x33, 0x02, _, mask, active, ..] = r else {
        return None;
    };
    let mut stages = [None; 5];
    for i in (0..STAGES.len()).filter(|&i| mask & (1 << i) != 0) {
        let at = 5 + 5 * i;
        let code = u16::from_le_bytes(r.get(at..at + 2)?.try_into().ok()?);
        stages[i] = Some((i64::from(code) + 1) * 50);
    }
    Some((*mask, *active, stages))
}

/// What a table write changes; `None` keeps the mouse's value.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct TableEdit {
    /// DPI of stages 1-5.
    stages: [Option<i64>; 5],
    /// 0-based; must be enabled in the mask.
    active: Option<u8>,
    /// DPI of the (new) active stage, applied after `stages`.
    dpi: Option<i64>,
    hz: Option<i64>,
}

/// Live `32 01` table rebuilt from a `33 02` reply: mask and colors kept,
/// the edited fields replaced.
fn dpi_write(r: &[u8], edit: &TableEdit) -> Option<Vec<u8>> {
    table_write(r, LIVE, edit)
}

/// [`dpi_write`] into profile `slot`.
fn table_write(r: &[u8], slot: [u8; 2], edit: &TableEdit) -> Option<Vec<u8>> {
    let [0x33, 0x02, rate, mask, active, ..] = r else {
        return None;
    };
    if edit.active.is_some_and(|a| a >= 8 || mask & (1 << a) == 0) {
        return None;
    }
    let active = edit.active.unwrap_or(*active);
    let mut p = uni(0x32, 0x01, &slot);
    p[4] = edit
        .hz
        .and_then(|hz| RATE_CODES.iter().find(|(h, _)| *h == hz))
        .map_or(*rate, |(_, c)| *c);
    p[5] = *mask;
    p[6] = active;
    // Eleven 5-byte stage slots.
    p[7..62].copy_from_slice(r.get(5..60)?);
    let stages = (0..).zip(edit.stages).filter_map(|(i, d)| Some((i, d?)));
    for (i, dpi) in stages.chain(edit.dpi.map(|d| (usize::from(active), d))) {
        let at = 7 + 5 * i;
        let code = u16::try_from(dpi / 50 - 1).ok()?;
        p.get_mut(at..at + 2)?.copy_from_slice(&code.to_le_bytes());
    }
    Some(p)
}

/// Keep `dpi` equal to the active stage's DPI after `key` changed.
fn link_dpi(s: &mut SettingsMap, key: SettingKey) {
    use SettingKey::*;
    let Some(&stage) = get_setting(s, DpiStageActive)
        .and_then(|v| v.as_int())
        .and_then(|n| STAGES.get(usize::try_from(n - 1).ok()?))
    else {
        return;
    };
    let (from, to) = match key {
        Dpi => (Dpi, stage),
        k if k == stage || k == DpiStageActive => (stage, Dpi),
        _ => return,
    };
    if let Some(v) = get_setting(s, from).cloned() {
        merge_setting(s, to, v);
    }
}

/// Set `key` in the saved (`user`) and shown (`settings`) values. Chosen
/// stages imply the DPI: a stale one (saved or shown, which the re-apply
/// writes) would land in the active stage, so it goes; the shown one is
/// refilled from the active stage when its DPI is known.
fn record(
    user: &mut SettingsMap,
    settings: &mut SettingsMap,
    key: SettingKey,
    value: &SettingValue,
) {
    // The DPI button changes the live stage, not the saved one. A DPI edit
    // must target that same live stage when the profile is reopened.
    if key == SettingKey::Dpi {
        if let Some(active) = get_setting(settings, SettingKey::DpiStageActive) {
            merge_setting(user, SettingKey::DpiStageActive, active.clone());
        }
    }
    let stages = key == SettingKey::DpiStageActive || STAGES.contains(&key);
    if stages {
        user.remove(SettingKey::Dpi.as_str());
        settings.remove(SettingKey::Dpi.as_str());
    }
    for s in [&mut *user, &mut *settings] {
        merge_setting(s, key, value.clone());
        link_dpi(s, key);
    }
    if stages {
        link_dpi(settings, SettingKey::DpiStageActive);
    }
}

/// A `33 02` reply that is a plausible DPI table: known rate code, the active
/// stage enabled, every enabled stage's DPI in range.
fn check_table(r: &[u8]) -> Result<()> {
    let &[0x33, 0x02, rate, mask, active, ..] = r else {
        bail!("not a DPI table reply");
    };
    if !RATE_CODES.iter().any(|&(_, c)| c == rate) {
        bail!("unknown report-rate code {rate:02x}");
    }
    let mask = u16::from(mask);
    if active >= 8 || mask & (1 << active) == 0 {
        bail!("active stage {active} is not enabled (mask {mask:02x})");
    }
    for i in (0..8).filter(|i| mask & (1 << i) != 0) {
        let at = 5 + 5 * i;
        let code = u16::from_le_bytes(r.get(at..at + 2).context("short DPI table")?.try_into()?);
        if !DPI_CODES.contains(&code) {
            bail!("stage {} holds DPI code {code}", i + 1);
        }
    }
    Ok(())
}

/// Send a request, return its `cmd+1, sub` reply (if one arrived).
type Query<'a> = dyn FnMut(&[u8]) -> Result<Option<Vec<u8>>> + 'a;

/// NGENUITY's Save for the DPI table and report rate: the live table copied
/// to slot 1. Both tables are read and checked first; slot 1 is read back.
fn store_table(q: &mut Query) -> Result<()> {
    let live = q(&uni(0x32, 0x02, &[0]))?.context("no live DPI table")?;
    check_table(&live).context("live DPI table")?;
    let saved = q(&uni(0x32, 0x02, &[1]))?.context("no onboard DPI table")?;
    check_table(&saved).context("onboard DPI table")?;
    let w = table_write(&live, SAVED, &TableEdit::default()).context("bad DPI table")?;
    q(&w)?;
    let back = q(&uni(0x32, 0x02, &[1]))?.context("onboard DPI table not read back")?;
    if back.get(2..60) != w.get(4..62) {
        bail!("the onboard DPI table reads back different from what was written");
    }
    Ok(())
}

/// Read back a live DPI-table or sensor write `w` (the same reads the write
/// was built from), and a brightness write that got no ack (`acked`: NGENUITY
/// never reads brightness back from a mouse); other writes are not checked.
fn check_live(q: &mut Query, w: &[u8], acked: bool) -> Result<()> {
    let (read, got, sent) = match w {
        [0x32, 0x01, ..] => (0x32, 2..60, 4..62),
        [0x36, 0x01, ..] => (0x36, 2..7, 4..9),
        [0x40, 0x01, ..] if !acked => (0x40, 2..3, 4..5),
        _ => return Ok(()),
    };
    let back = q(&uni(read, 0x02, &[0]))?.context("the mouse did not answer")?;
    if back.get(got) != w.get(sent) {
        bail!("the mouse reads back different settings from what was written");
    }
    Ok(())
}

/// NGENUITY's Save for brightness: the live value copied to slot 1, read back.
fn store_brightness(q: &mut Query) -> Result<()> {
    fn read(q: &mut Query, slot: u8) -> Result<u8> {
        match q(&uni(0x40, 0x02, &[slot]))?.as_deref() {
            Some([0x41, 0x02, b, ..]) => Ok(*b),
            _ => bail!("no brightness reply for profile slot {slot}"),
        }
    }
    let b = read(q, 0)?;
    read(q, 1)?;
    q(&brightness_raw(SAVED, b))?;
    let back = read(q, 1)?;
    if back != b {
        bail!("onboard brightness reads back {back:02x}, wrote {b:02x}");
    }
    Ok(())
}

/// `37 02`: \[2\] angle snap, \[3\] angle tune, \[4\] tune enable, \[5\] lift-off
/// (00 = 1 mm, 02 = 2 mm), \[6\] motion sync.
fn parse_lift(r: &[u8]) -> Option<i64> {
    match r {
        [0x37, 0x02, _, _, _, lift, ..] => Some(if *lift == 0x02 { 2 } else { 1 }),
        _ => None,
    }
}

fn lift_write(r: &[u8], mm: i64) -> Option<Vec<u8>> {
    sensor_write(r, LIVE, Some(mm))
}

/// `36 01 <slot u16> <the five bytes of a 37 02 reply>`, with the lift-off
/// replaced when `mm` is given.
fn sensor_write(r: &[u8], slot: [u8; 2], mm: Option<i64>) -> Option<Vec<u8>> {
    let [0x37, 0x02, ..] = r else {
        return None;
    };
    let mut p = uni(0x36, 0x01, &slot);
    p[4..9].copy_from_slice(r.get(2..7)?);
    if let Some(mm) = mm {
        p[7] = if mm == 2 { 0x02 } else { 0x00 };
    }
    Some(p)
}

/// NGENUITY's Save for lift-off (Haste 2 Wireless: the sensor packet goes to
/// the onboard slot with the DPI table): the live sensor bytes copied to slot
/// 1. Both slots must read as a known lift-off code; slot 1 is read back.
fn store_lift(q: &mut Query) -> Result<()> {
    fn read(q: &mut Query, slot: u8) -> Result<Vec<u8>> {
        let r = q(&uni(0x36, 0x02, &[slot]))?
            .with_context(|| format!("no sensor settings for profile slot {slot}"))?;
        // 00 = 1 mm, 02 = 2 mm are the only codes seen.
        if !matches!(r.get(5), Some(0x00 | 0x02)) || parse_lift(&r).is_none() {
            bail!("sensor settings of slot {slot} hold an unknown lift-off code");
        }
        Ok(r)
    }
    let live = read(q, 0)?;
    read(q, 1)?;
    let w = sensor_write(&live, SAVED, None).context("bad sensor settings")?;
    q(&w)?;
    let back = read(q, 1)?;
    if back.get(2..7) != live.get(2..7) {
        bail!("the onboard sensor settings read back different from what was written");
    }
    Ok(())
}

/// NGENUITY sends floor(percent * 255 / 100).
fn brightness_write(pct: i64) -> Vec<u8> {
    brightness_raw(LIVE, (pct.clamp(0, 100) * 255 / 100) as u8)
}

/// `40 01 <slot u16> <brightness 0-255>`.
fn brightness_raw(slot: [u8; 2], b: u8) -> Vec<u8> {
    uni(0x40, 0x01, &[slot[0], slot[1], b])
}

fn parse_brightness(r: &[u8]) -> Option<i64> {
    match r {
        [0x41, 0x02, b, ..] => Some((i64::from(*b) * 100 + 127) / 255),
        _ => None,
    }
}

/// Firmware preset duration: one byte, lower is faster (50 = NGENUITY default).
fn duration(speed: &str) -> u8 {
    match speed {
        "slow" => 150,
        "fast" => 10,
        _ => 50,
    }
}

/// `42 02` firmware presets that work live on the Haste 2 Wireless: 0 off,
/// 1 solid, 2 breath, 4 color cycle; \[8\] = 01 one color / fe spectrum.
fn preset_write(effect: &str, [r, g, b]: [u8; 3], speed: &str) -> Vec<u8> {
    let d = duration(speed);
    let payload: &[u8] = match effect {
        "off" => &[0, 0, 0],
        "breathing" => &[0, 0, 2, d, 0, 0, 1, r, g, b],
        "spectrum" => &[0, 0, 4, d, 0, 0, 0xfe],
        _ => &[0, 0, 1, 0, 0, 0, 1, r, g, b],
    };
    uni(0x42, 0x02, payload)
}

fn parse_effect(r: &[u8]) -> Option<&'static str> {
    match r {
        [0x43, 0x03, mode, ..] => match mode {
            0 => Some("off"),
            1 => Some("static"),
            2 => Some("breathing"),
            4 => Some("spectrum"),
            // 6 = FrameLight (NGENUITY's stored software effect).
            _ => None,
        },
        _ => None,
    }
}

const UNI_EFFECTS: [(&str, &str); 4] = [
    ("off", "Off"),
    ("static", "Static"),
    ("breathing", "Breathing"),
    ("spectrum", "Spectrum"),
];

/// Stage sliders (stages outside `mask` hidden) and the active-stage choice
/// among the enabled ones; nothing for an empty mask.
fn stage_controls(mask: u8, max_dpi: f64) -> Vec<SettingMeta> {
    let on: Vec<i64> = (1..=STAGES.len() as i64)
        .filter(|n| mask & (1 << (n - 1)) != 0)
        .collect();
    if on.is_empty() {
        return Vec::new();
    }
    let mut c: Vec<_> = STAGES
        .iter()
        .zip(1..)
        .map(|(&key, n)| {
            SettingMeta::slider(key, &format!("DPI stage {n}"), 200.0, max_dpi, 50.0)
                .unit("dpi")
                .hidden(!on.contains(&n))
        })
        .collect();
    c.push(SettingMeta::dropdown(
        SettingKey::DpiStageActive,
        "Active DPI stage",
        on.iter()
            .map(|&n| SettingOption::int(n, &n.to_string()))
            .collect(),
    ));
    c
}

/// `rates`: how many [`RATE_CODES`] to offer; `caps`: the model's features;
/// `mask`: the enabled DPI stages last read.
fn universal_controls(effect: &str, rates: usize, caps: Caps, mask: u8) -> Vec<SettingMeta> {
    use SettingKey::*;
    let max_dpi = f64::from(caps.max_dpi);
    let mut c = Vec::new();
    if caps.dpi {
        // 200 DPI in steps of 50 up to the model's maximum.
        c.push(SettingMeta::slider(Dpi, "DPI", 200.0, max_dpi, 50.0).unit("dpi"));
        c.extend(stage_controls(mask, max_dpi));
        c.push(SettingMeta::dropdown(
            ReportRate,
            "Report rate",
            RATE_CODES[..rates]
                .iter()
                .map(|&(hz, _)| SettingOption::int(hz, &format!("{hz} Hz")))
                .collect(),
        ));
    }
    if caps.lift {
        c.push(SettingMeta::dropdown(
            LiftOffDistance,
            "Lift-off",
            vec![SettingOption::int(1, "1 mm"), SettingOption::int(2, "2 mm")],
        ));
    }
    if caps.presets {
        c.extend(lighting_controls(
            &UNI_EFFECTS,
            effect,
            &["breathing", "spectrum"],
            &["static", "breathing"],
        ));
    } else {
        c.push(SettingMeta::slider(Brightness, "Brightness", 0.0, 100.0, 1.0).unit("%"));
    }
    if !caps.dpi {
        return c;
    }
    let save = SettingMeta::toggle(
        SaveToDevice,
        if caps.save_lift {
            "Save DPI, report rate, brightness and lift-off to device memory"
        } else {
            "Save DPI, report rate and brightness to device memory"
        },
    )
    .persistent();
    c.push(match caps.save_blocked {
        Some(why) => save.blocked(why),
        None => save,
    });
    c
}

/// Settings the save-to-device mode stores in slot 1.
fn saved_by(key: SettingKey, caps: Caps) -> bool {
    match key {
        SettingKey::Dpi | SettingKey::ReportRate | SettingKey::Brightness => true,
        SettingKey::LiftOffDistance => caps.save_lift,
        _ => false,
    }
}

const REPLY_WAIT: Duration = Duration::from_millis(300);
/// How long a Dart waits for the `de` report after a save (NGENUITY: 1000 ms).
const SAVE_WAIT: Duration = Duration::from_millis(1000);
/// Dart heartbeat.
const POLL: Duration = Duration::from_secs(30);
/// NGENUITY asks a dongle for the link every 5 s and the battery every 60 s
/// (`MousePulsefireHaste2Wireless.InitDevice`).
const LINK_POLL: Duration = Duration::from_secs(5);
const BATTERY_POLL: Duration = Duration::from_secs(60);
/// How often a failed re-apply after link-up is tried again.
const RESYNC_RETRY: Duration = Duration::from_secs(10);

struct UniversalMouse {
    spec: &'static Spec<Family>,
    id: DeviceId,
    dev: Option<HidrawDevice>,
    /// On the cable: always linked, no connection query.
    cabled: bool,
    rates: usize,
    caps: Caps,
    /// What the user chose; re-applied whenever the mouse links up.
    user: SettingsMap,
    settings: SettingsMap,
    battery: BatteryState,
    online: bool,
    /// The user's choices still have to be re-applied (cleared once done).
    sync: bool,
    last_resync: Option<Instant>,
    /// Why the last re-apply failed, shown until one succeeds.
    resync_error: Option<String>,
    /// Enabled DPI stages from the last table read (0 = not read yet).
    mask: u8,
    last_link: Option<Instant>,
    last_battery: Option<Instant>,
    failures: u8,
    last_error: Option<String>,
    paths: ConfigPaths,
}

impl UniversalMouse {
    fn open(spec: &'static Spec<Family>, pid: u16, paths: ConfigPaths) -> Result<Self> {
        let Family::Universal { links, caps } = spec.family else {
            bail!("{} is not a universal-protocol mouse", spec.name);
        };
        let &Link {
            iface,
            cabled,
            rates,
            ..
        } = links
            .iter()
            .find(|l| l.pid == pid)
            .with_context(|| format!("{} has no PID {pid:04x}", spec.name))?;
        let (dev, instance) = open_node(spec.vid, pid, Node::Iface(iface))?;
        info!("{} open via {}", spec.name, dev.path.display());
        let mut user = hako_core::config::load_device_settings(&paths, spec.vid, spec.pids[0])?;
        // Every stage until the table is read, as `snapshot` offers them.
        let offered = universal_controls(text(&user, SettingKey::Effect, ""), rates, caps, 0x1f);
        crate::drivers::sanitize_saved(&mut user, &offered);
        Ok(Self {
            spec,
            id: DeviceId {
                vendor_id: spec.vid,
                product_id: pid,
                instance,
            },
            dev: Some(dev),
            cabled,
            rates,
            caps,
            settings: user.clone(),
            user,
            battery: BatteryState {
                label: "Mouse".into(),
                percent: None,
                charging: false,
                present: false,
            },
            online: cabled,
            sync: true,
            last_resync: None,
            resync_error: None,
            mask: 0,
            last_link: None,
            last_battery: None,
            failures: 0,
            last_error: None,
            paths,
        })
    }

    /// Send `req` and return its `cmd+1, sub` reply if one arrives in time.
    /// Like NGENUITY: the first `ff` ack for the packet decides; status 1
    /// means failure and the packet is sent again (at most [`ACK_RETRIES`]
    /// times), any other status is accepted. A write without a mouse reply
    /// is done at its ack, and an error when every try was refused; no ack
    /// within [`ACK_WAIT`] is not an error here (the read-backs check what
    /// matters).
    fn query(&mut self, req: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.query_acked(req)?.0)
    }

    /// [`Self::query`], and whether an accepting ack arrived.
    fn query_acked(&mut self, req: &[u8]) -> Result<(Option<Vec<u8>>, bool)> {
        let (cmd, sub) = (req[0], req[1]);
        let mut acked = false;
        let write = is_write(cmd, sub);
        for attempt in 0..=ACK_RETRIES {
            let dev = self.dev.as_mut().context("not connected")?;
            let reports = exchange(dev, req, ACK_WAIT, |r| {
                is_reply(r, cmd, sub)
                    || ack_status(r, cmd, sub).is_some_and(|status| write || status == ACK_FAILURE)
            })?;
            for r in &reports {
                self.event(r);
            }
            if let Some(reply) = reports.iter().find(|r| is_reply(r, cmd, sub)) {
                return Ok((Some(reply.clone()), true));
            }
            let first = reports.iter().find_map(|r| ack_status(r, cmd, sub));
            if first != Some(ACK_FAILURE) {
                acked = first.is_some();
                break;
            }
            if attempt == ACK_RETRIES {
                if write {
                    bail!(
                        "the mouse refused {cmd:02x} {sub:02x} (ack status 1, sent {} times)",
                        ACK_RETRIES + 1
                    );
                }
                break;
            }
            warn!(
                "{}: {cmd:02x} {sub:02x} failed (ack status 1), sending it again",
                self.spec.name
            );
        }
        Ok((None, acked))
    }

    fn event(&mut self, r: &[u8]) {
        match r {
            [0xfb, 0x0a, s, ..] | [0x53, 0x01, s, ..] => {
                // 0 = lost / asleep, anything else = linked (NGENUITY).
                let online = *s != 0x00;
                // The mouse sends 51 02 by itself after waking; NGENUITY also asks
                // for the battery again, then re-applies its settings.
                if online && !self.online {
                    self.sync = true;
                    self.last_resync = None;
                    self.last_battery = None;
                }
                self.online = online;
                self.battery.present = online;
            }
            // DPI button: fb 08 <stage> <code u16 LE>.
            [0xfb, 0x08, stage, lo, hi, ..] => {
                let dpi = (i64::from(u16::from_le_bytes([*lo, *hi])) + 1) * 50;
                if !(200..=i64::from(self.caps.max_dpi)).contains(&dpi) {
                    return;
                }
                let dpi = SettingValue::Int(dpi);
                let s = &mut self.settings;
                merge_setting(s, SettingKey::Dpi, dpi.clone());
                if let Some(&key) = STAGES.get(usize::from(*stage)) {
                    merge_setting(s, key, dpi);
                    merge_setting(
                        s,
                        SettingKey::DpiStageActive,
                        SettingValue::Int(i64::from(*stage) + 1),
                    );
                }
            }
            // [3]: 0 not charging, 1 charging, 2 full, 3 error, ff unknown.
            [0x51, 0x02, level, status, ..] if *level <= 100 => {
                self.battery.present = true;
                self.battery.percent = Some(*level);
                self.battery.charging = *status == 0x01;
            }
            _ => {}
        }
    }

    /// A sleeping mouse offered all five stages. On wake discard disabled
    /// choices, including the DPI alias of a now-disabled active stage.
    fn reconcile_stages(&mut self, reply: &[u8]) -> Result<()> {
        use SettingKey::*;
        let (mask, active, _) = parse_stages(reply).context("bad DPI table")?;
        if active >= 8 || mask & (1 << active) == 0 {
            bail!("invalid live DPI stage");
        }
        self.mask = mask;
        for s in [&mut self.user, &mut self.settings] {
            for (i, key) in STAGES.into_iter().enumerate() {
                if mask & (1 << i) == 0 {
                    s.remove(key.as_str());
                    if get_setting(s, DpiStageActive).and_then(|v| v.as_int()) == Some(i as i64 + 1)
                    {
                        s.remove(DpiStageActive.as_str());
                        s.remove(Dpi.as_str());
                    }
                }
            }
        }
        Ok(())
    }

    fn apply_key(&mut self, key: SettingKey, restoring: bool) -> Result<()> {
        use SettingKey::*;
        let s = &self.settings;
        let packet = match key {
            k if TABLE_KEYS.contains(&k) => {
                let reply = self
                    .query(&uni(0x32, 0x02, &[0]))?
                    .context("no DPI table from the mouse")?;
                let s = if restoring {
                    self.reconcile_stages(&reply)?;
                    &self.user
                } else {
                    &self.settings
                };
                let get = |k| get_setting(s, k).and_then(|v| v.as_int());
                let edit = TableEdit {
                    stages: STAGES.map(get),
                    active: get(DpiStageActive).and_then(|n| u8::try_from(n - 1).ok()),
                    dpi: get(Dpi),
                    hz: get(ReportRate),
                };
                if restoring && edit == TableEdit::default() {
                    return Ok(());
                }
                dpi_write(&reply, &edit).context("bad DPI table")?
            }
            LiftOffDistance => {
                let mm = int(s, LiftOffDistance, 1);
                let reply = self
                    .query(&uni(0x36, 0x02, &[0]))?
                    .context("no sensor settings from the mouse")?;
                lift_write(&reply, mm).context("bad sensor settings")?
            }
            Brightness => brightness_write(int(s, Brightness, 100)),
            Effect | Speed | ColorR | ColorG | ColorB if self.caps.presets => {
                preset_write(text(s, Effect, "static"), rgb(s), text(s, Speed, "medium"))
            }
            _ => bail!("unsupported setting {}", key.as_str()),
        };
        // Wait for the mouse's own reply (e.g. 43 02) so RF does not drop the next packet.
        let (reply, acked) = self.query_acked(&packet)?;
        // A preset write is answered by the mouse itself (universal.md §5.3);
        // other writes may get only the dongle's ack.
        if packet.starts_with(&[0x42, 0x02]) && reply.is_none() {
            bail!("the mouse did not answer the lighting write");
        }
        check_live(&mut |req: &[u8]| self.query(req), &packet, acked)
    }

    fn saving(&self) -> bool {
        self.caps.save_blocked.is_none()
            && get_setting(&self.user, SettingKey::SaveToDevice).and_then(|v| v.as_bool())
                == Some(true)
    }

    /// Copy the live value(s) behind `key` to the onboard slot (`None`: all).
    fn store(&mut self, key: Option<SettingKey>) -> Result<()> {
        use SettingKey::*;
        if let Some(why) = self.caps.save_blocked {
            bail!("not saved to device memory: {why}");
        }
        let save_lift = self.caps.save_lift;
        let mut q = |req: &[u8]| self.query(req);
        // Storing everything (`None`) stops at the first failure: say what
        // is already saved.
        let partly = |e: anyhow::Error, saved: &str| match key {
            None => e.context(format!("{saved} saved to device memory, the rest not")),
            Some(_) => e,
        };
        if matches!(key, None | Some(Dpi | ReportRate)) {
            store_table(&mut q)?;
        }
        if matches!(key, None | Some(Brightness)) {
            store_brightness(&mut q).map_err(|e| partly(e, "DPI table"))?;
        }
        if save_lift && matches!(key, None | Some(LiftOffDistance)) {
            store_lift(&mut q).map_err(|e| partly(e, "DPI table and brightness"))?;
        }
        Ok(())
    }

    /// Re-apply the user's choices, then read the live state back.
    fn resync(&mut self) -> Result<()> {
        use SettingKey::*;
        let has = |k: SettingKey| get_setting(&self.user, k).is_some();
        let lighting =
            self.caps.presets && [Effect, Speed, ColorR, ColorG, ColorB].into_iter().any(has);
        let pending: Vec<_> = [
            (Dpi, TABLE_KEYS.into_iter().any(has)),
            (LiftOffDistance, self.caps.lift && has(LiftOffDistance)),
            (Brightness, has(Brightness)),
            (Effect, lighting),
        ]
        .into_iter()
        .filter_map(|(k, want)| want.then_some(k))
        .collect();
        for k in pending {
            self.apply_key(k, true)?;
        }
        // Read requests take the profile slot as one byte.
        let reads = [
            self.caps.dpi.then_some((0x32, 0x02)),
            self.caps.lift.then_some((0x36, 0x02)),
            Some((0x40, 0x02)),
            self.caps.presets.then_some((0x42, 0x03)),
        ];
        for (cmd, sub) in reads.into_iter().flatten() {
            let Some(r) = self.query(&uni(cmd, sub, &[0]))? else {
                continue;
            };
            let s = &mut self.settings;
            if let Some((dpi, hz)) = parse_dpi(&r) {
                merge_setting(s, Dpi, SettingValue::Int(dpi));
                if let Some(hz) = hz {
                    merge_setting(s, ReportRate, SettingValue::Int(hz));
                }
            }
            if let Some((mask, active, stages)) = parse_stages(&r) {
                self.mask = mask;
                for (key, dpi) in STAGES.into_iter().zip(stages) {
                    if let Some(dpi) = dpi {
                        merge_setting(s, key, SettingValue::Int(dpi));
                    }
                }
                if usize::from(active) < STAGES.len() {
                    merge_setting(s, DpiStageActive, SettingValue::Int(i64::from(active) + 1));
                }
            }
            if let Some(mm) = parse_lift(&r) {
                merge_setting(s, LiftOffDistance, SettingValue::Int(mm));
            }
            if let Some(b) = parse_brightness(&r) {
                merge_setting(s, Brightness, SettingValue::Int(b));
            }
            if let Some(e) = parse_effect(&r) {
                merge_setting(s, Effect, SettingValue::Text(e.into()));
            }
        }
        Ok(())
    }

    fn poll(&mut self) -> Result<()> {
        let dev = self.dev.as_mut().context("not connected")?;
        // Link, DPI-button and battery events arrive unsolicited.
        for r in read_reports(dev, Duration::ZERO, |_| false)? {
            self.event(&r);
        }
        if !self.cabled && self.last_link.is_none_or(|t| t.elapsed() >= LINK_POLL) {
            self.last_link = Some(Instant::now());
            self.query(&uni(0x52, 0x01, &[]))?;
        }
        if self.caps.battery
            && self.online
            && self
                .last_battery
                .is_none_or(|t| t.elapsed() >= BATTERY_POLL)
        {
            self.last_battery = Some(Instant::now());
            self.query(&uni(0x50, 0x02, &[]))?;
        }
        if self.online && self.sync && self.last_resync.is_none_or(|t| t.elapsed() >= RESYNC_RETRY)
        {
            self.last_resync = Some(Instant::now());
            // Done only once it worked: a failed re-apply is tried again.
            match self.resync() {
                Ok(()) => {
                    self.sync = false;
                    self.resync_error = None;
                }
                Err(e) => {
                    warn!("{}: re-apply settings: {e}", self.spec.name);
                    self.resync_error = Some(format!("re-applying settings: {e}"));
                }
            }
        }
        Ok(())
    }
}

impl DeviceAdapter for UniversalMouse {
    fn id(&self) -> &DeviceId {
        &self.id
    }

    fn snapshot(&self) -> DeviceSnapshot {
        DeviceSnapshot {
            id: self.id.clone(),
            kind: self.caps.kind,
            name: self.spec.name.into(),
            connected: self.dev.is_some(),
            batteries: if self.caps.battery {
                vec![self.battery.clone()]
            } else {
                vec![]
            },
            settings: self.settings.clone(),
            controls: universal_controls(
                text(&self.settings, SettingKey::Effect, ""),
                self.rates,
                self.caps,
                // All five until the table is read (e.g. a profile applied to a
                // sleeping mouse); `table_write` refuses a disabled active stage.
                if self.mask == 0 { 0x1f } else { self.mask },
            ),
            last_error: self.last_error.clone(),
        }
    }

    fn set(&mut self, key: SettingKey, value: SettingValue) -> Result<()> {
        // Turning save mode on stores the live table and brightness once;
        // off writes nothing.
        if key == SettingKey::SaveToDevice && value.as_bool() == Some(true) {
            if !self.online {
                bail!("the mouse is asleep or off: wake it to save to its memory");
            }
            self.store(None)?;
        }
        let before = (self.user.clone(), self.settings.clone());
        record(&mut self.user, &mut self.settings, key, &value);
        // An asleep mouse gets everything on its next link-up instead.
        let applied = key != SettingKey::SaveToDevice && self.online;
        if applied {
            if let Err(e) = self.apply_key(key, false) {
                // The mouse kept its old value; so do the UI and the file.
                (self.user, self.settings) = before;
                return Err(e);
            }
        }
        hako_core::config::save_device_settings(
            &self.paths,
            self.spec.vid,
            self.spec.pids[0],
            &self.user,
        )
        .map_err(|e| match applied {
            true => anyhow::anyhow!("applied, but not saved: {e:#}"),
            false => e,
        })?;
        if key == SettingKey::SaveToDevice {
            return Ok(());
        }
        let store = self.saving() && saved_by(key, self.caps);
        if !self.online {
            // The link-up re-apply never saves.
            if store {
                bail!("the mouse is asleep: changed when it wakes, but not saved to its memory");
            }
            return Ok(());
        }
        if store {
            self.store(Some(key))
                .context("changed, but not saved to device memory")?;
        }
        Ok(())
    }

    fn set_many(&mut self, values: &[(SettingKey, SettingValue)]) -> Result<()> {
        crate::drivers::set_colors(self, values, |a| vec![&mut a.settings, &mut a.user])
    }

    fn tick(&mut self) -> Result<()> {
        if self.dev.is_none() {
            return Ok(());
        }
        match self.poll() {
            Ok(()) => {
                self.failures = 0;
                self.last_error = self.resync_error.clone();
                Ok(())
            }
            Err(e) => {
                self.failures = self.failures.saturating_add(1);
                self.last_error = Some(e.to_string());
                if self.failures >= 3 {
                    self.dev = None;
                }
                Err(e)
            }
        }
    }

    fn shutdown(&mut self) {
        self.dev = None;
    }
}

// ── Pulsefire Dart ──────────────────────────────────────────────────────────

const DART_LED_LOGO: u8 = 0x00;
const DART_LED_SCROLL: u8 = 0x10;
const DART_LED_ALL: u8 = 0x20;

/// 65 bytes: report id 0, then `d2 <led> <mode> 08 RGB RGB <brightness 0-100> <speed>`.
fn dart_packet(led: u8, mode: u8, [r, g, b]: [u8; 3], brightness: u8, speed: u8) -> [u8; 65] {
    let mut p = [0u8; 65];
    p[1..13].copy_from_slice(&[0xd2, led, mode, 0x08, r, g, b, r, g, b, brightness, speed]);
    p
}

/// Modes 00 static, 12 cycle, 20 breathing, 30 reactive; speed 0x64 slowest
/// .. 0x00 fastest. Color modes go per LED (scroll wheel, then logo).
fn dart_packets(
    leds: &[u8],
    effect: &str,
    rgb: [u8; 3],
    brightness: i64,
    speed: &str,
) -> Vec<[u8; 65]> {
    let b = brightness.clamp(0, 100) as u8;
    let spd = match speed {
        "slow" => 0x64,
        "fast" => 0x00,
        _ => 0x32,
    };
    let (mode, spd) = match effect {
        "spectrum" => return vec![dart_packet(DART_LED_ALL, 0x12, rgb, b, spd)],
        "breathing" => (0x20, spd),
        "reactive" => (0x30, spd),
        _ => (0x00, 0x00),
    };
    leds.iter()
        .map(|&led| dart_packet(led, mode, rgb, b, spd))
        .collect()
}

/// 65 bytes: report id 0, then `cmd` and its payload.
fn dart_cmd(cmd: &[u8]) -> [u8; 65] {
    let mut p = [0u8; 65];
    p[1..1 + cmd.len()].copy_from_slice(cmd);
    p
}

/// `d0 00 00 01 <code>`: 0 = 125, 1 = 250, 2 = 500, 3 = 1000 Hz.
const DART_RATES: [i64; 4] = [125, 250, 500, 1000];

fn dart_rate(hz: i64) -> Option<[u8; 65]> {
    let code = DART_RATES.iter().position(|&r| r == hz)?;
    Some(dart_cmd(&[0xd0, 0x00, 0x00, 0x01, code as u8]))
}

/// `d3 02 <stage 0-4> 02 <DPI / 50, u16 LE>`.
fn dart_stage(stage: u8, dpi: i64) -> [u8; 65] {
    let [lo, hi] = ((dpi / 50).clamp(1, 0xffff) as u16).to_le_bytes();
    dart_cmd(&[0xd3, 0x02, stage, 0x02, lo, hi])
}

/// `d3 00 00 01 <stage 0-4>`: select the active stage.
fn dart_active(stage: u8) -> [u8; 65] {
    dart_cmd(&[0xd3, 0x00, 0x00, 0x01, stage])
}

/// `d3 01 00 01 <mask>`: the enabled stages. NGENUITY (`CMDMSPulsefireDartApplyDPISettings`)
/// writes the stage DPIs and colors, then this with the low bits set for
/// as many stages as the profile has, then the active stage.
fn dart_stage_mask(count: u8) -> [u8; 65] {
    dart_cmd(&[0xd3, 0x01, 0x00, 0x01, (1u8 << count.clamp(1, 5)) - 1])
}

/// `de ff`: store the live profile (NGENUITY `CMDMSPulsefireDartSave`; the
/// second byte is always `ff` there). Answered with a `de` report.
fn dart_save() -> [u8; 65] {
    dart_cmd(&[0xde, 0xff])
}

/// The `ff 03` status report: `[2]` DPI stage, `[3]` charging, `[4]` link
/// (the dongle's view of the mouse), `[6] == 1` the mouse reset itself to its
/// onboard profile (NGENUITY `Device_InputReportReceived`; its buffer index is
/// one higher because it counts the report id).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DartStatus {
    stage: u8,
    charging: bool,
    linked: bool,
    reset: bool,
}

fn parse_dart_status(r: &[u8]) -> Option<DartStatus> {
    match r {
        [0xff, 0x03, stage, charging, link, _, reset, ..] => Some(DartStatus {
            stage: *stage,
            charging: *charging == 0x01,
            linked: *link == 0x01,
            reset: *reset == 0x01,
        }),
        _ => None,
    }
}

/// Heartbeat reply `51 00 00 03 <battery %> <1 = charging> ..`.
fn parse_heartbeat(r: &[u8]) -> Option<(u8, bool)> {
    match r {
        [0x51, _, _, _, level, chg, ..] if *level <= 100 => Some((*level, *chg == 0x01)),
        _ => None,
    }
}

const DART_LIGHTING: [SettingKey; 6] = {
    use SettingKey::*;
    [Effect, Brightness, Speed, ColorR, ColorG, ColorB]
};

const DART_EFFECTS: [(&str, &str); 4] = [
    ("static", "Static"),
    ("breathing", "Breathing"),
    ("spectrum", "Spectrum"),
    ("reactive", "Reactive"),
];

/// The `de ff` save is sent by NGENUITY itself (exact PID, always `ff`) and
/// is documented by santeri3700 / OpenRGB: shown as an owner opt-in, blocked
/// with `save_blocked` on a model it is not researched for.
/// The enabled stages cannot be read back, so the count is the user's choice;
/// until chosen the stage sliders show all five and the mouse keeps its mask.
fn dart_controls(
    effect: &str,
    stages: u8,
    dpi: bool,
    save_blocked: Option<&str>,
) -> Vec<SettingMeta> {
    let mut c = Vec::new();
    if dpi {
        // Five stages up to 16000 DPI (santeri3700).
        c.extend(stage_controls((1u8 << stages.clamp(1, 5)) - 1, 16000.0));
        c.push(SettingMeta::dropdown(
            SettingKey::DpiStageCount,
            "DPI stages",
            (1..=5)
                .map(|n| SettingOption::int(n, &n.to_string()))
                .collect(),
        ));
    }
    c.push(SettingMeta::dropdown(
        SettingKey::ReportRate,
        "Report rate",
        DART_RATES
            .iter()
            .map(|&hz| SettingOption::int(hz, &format!("{hz} Hz")))
            .collect(),
    ));
    c.extend(lighting_controls(
        &DART_EFFECTS,
        effect,
        &["breathing", "spectrum", "reactive"],
        &["static", "breathing", "reactive"],
    ));
    let save =
        SettingMeta::toggle(SettingKey::SaveToDevice, "Save changes to device memory").persistent();
    c.push(match save_blocked {
        Some(why) => save.blocked(why),
        None => save,
    });
    c
}

/// Stages shown (`dpi_stage_count`, all five until chosen).
fn dart_stage_count(s: &SettingsMap) -> u8 {
    int(s, SettingKey::DpiStageCount, 5).clamp(1, 5) as u8
}

fn dart_active_index(stage: i64, count: i64) -> Result<u8> {
    if !(1..=count).contains(&stage) {
        bail!("DPI stage {stage} is not enabled (1 to {count})");
    }
    Ok((stage - 1) as u8)
}

struct DartMouse {
    spec: &'static Spec<Family>,
    id: DeviceId,
    dev: Option<HidrawDevice>,
    settings: SettingsMap,
    battery: BatteryState,
    last_poll: Option<Instant>,
    last_error: Option<String>,
    paths: ConfigPaths,
}

/// DPI stages, LED ids and the cable's interface of a Dart-family model.
fn dart_parts(spec: &Spec<Family>) -> (bool, &'static [u8], u32) {
    match spec.family {
        Family::Dart {
            dpi,
            leds,
            cable_iface,
            ..
        } => (dpi, leds, cable_iface),
        Family::Universal { .. } => (false, &[], 0),
    }
}

/// Why a Dart-family model gets no `de ff` save.
fn dart_save_blocked(spec: &Spec<Family>) -> Option<&'static str> {
    match spec.family {
        Family::Dart { save_blocked, .. } => save_blocked,
        Family::Universal { .. } => Some("not a Dart-family mouse"),
    }
}

impl DartMouse {
    fn open(spec: &'static Spec<Family>, pid: u16, paths: ConfigPaths) -> Result<Self> {
        // OpenRGB: dongle interface 2 (usage page ff00), cable interface 1 (ff13).
        let (dpi, _, cable_iface) = dart_parts(spec);
        let iface = if pid == spec.pids[0] { 2 } else { cable_iface };
        let (dev, instance) = open_node(spec.vid, pid, Node::Iface(iface))?;
        info!("{} open via {}", spec.name, dev.path.display());
        let mut settings = hako_core::config::load_device_settings(&paths, spec.vid, spec.pids[0])?;
        let offered = dart_controls(
            text(&settings, SettingKey::Effect, "static"),
            dart_stage_count(&settings),
            dpi,
            dart_save_blocked(spec),
        );
        crate::drivers::sanitize_saved(&mut settings, &offered);
        let mut a = Self {
            spec,
            id: DeviceId {
                vendor_id: spec.vid,
                product_id: pid,
                instance,
            },
            dev: Some(dev),
            settings,
            battery: BatteryState {
                label: "Mouse".into(),
                percent: None,
                charging: false,
                present: false,
            },
            last_poll: None,
            last_error: None,
            paths,
        };
        a.restore();
        Ok(a)
    }

    /// Everything is volatile: the saved choices are sent on open and
    /// whenever the heartbeat finds the mouse again.
    fn restore(&mut self) {
        let dpi = dart_parts(self.spec).0;
        // Any lighting key sends the whole effect, once per LED.
        let lighting = DART_LIGHTING
            .into_iter()
            .find(|&key| get_setting(&self.settings, key).is_some());
        let keys = [SettingKey::DpiStageCount]
            .into_iter()
            .chain(STAGES)
            .chain([SettingKey::DpiStageActive])
            .filter(|_| dpi)
            .chain([SettingKey::ReportRate])
            .chain(lighting);
        let mut errors = Vec::new();
        for key in keys {
            if get_setting(&self.settings, key).is_some() {
                if let Err(e) = self.apply(key) {
                    warn!("{} restore {}: {e}", self.spec.name, key.as_str());
                    errors.push(format!("{}: {e}", key.as_str()));
                }
            }
        }
        self.last_error = (!errors.is_empty()).then(|| errors.join("; "));
    }

    fn persist(&self) -> Result<()> {
        hako_core::config::save_device_settings(
            &self.paths,
            self.spec.vid,
            self.spec.pids[0],
            &self.settings,
        )
        .map_err(|e| anyhow::anyhow!("applied, but not saved: {e:#}"))
    }

    fn saving(&self) -> bool {
        dart_save_blocked(self.spec).is_none()
            && get_setting(&self.settings, SettingKey::SaveToDevice).and_then(|v| v.as_bool())
                == Some(true)
    }

    /// NGENUITY's Save: `de ff`, answered with a `de` report (it waits up to a
    /// second, the mouse writes flash).
    fn save(&mut self) -> Result<()> {
        if let Some(why) = dart_save_blocked(self.spec) {
            bail!("not saved to device memory: {why}");
        }
        let dev = self.dev.as_mut().context("not connected")?;
        let reports = exchange(dev, &dart_save(), SAVE_WAIT, |r| r.first() == Some(&0xde))?;
        let acked = reports.iter().any(|r| r.first() == Some(&0xde));
        for r in &reports {
            self.status(r);
        }
        if !acked {
            bail!("the mouse did not acknowledge the save command");
        }
        Ok(())
    }

    /// An `ff 03` status report: charging, the active stage, and the link
    /// and reset flags (the volatile settings are lost on both).
    fn status(&mut self, r: &[u8]) {
        let Some(s) = parse_dart_status(r) else {
            return;
        };
        self.battery.charging = s.charging;
        if usize::from(s.stage) < STAGES.len() {
            merge_setting(
                &mut self.settings,
                SettingKey::DpiStageActive,
                SettingValue::Int(i64::from(s.stage) + 1),
            );
        }
        // Only the dongle reports the mouse's link.
        let dongle = self.id.product_id == self.spec.pids[0];
        let mut resend = s.reset;
        if dongle && s.linked != self.battery.present {
            resend |= s.linked;
            self.battery.present = s.linked;
            if !s.linked {
                self.battery.percent = None;
            }
        }
        if resend {
            self.restore();
        }
    }

    fn apply(&mut self, key: SettingKey) -> Result<()> {
        if key == SettingKey::DpiStageCount {
            let n = dart_stage_count(&self.settings);
            let active = int(&self.settings, SettingKey::DpiStageActive, 1) - 1;
            let dev = self.dev.as_mut().context("not connected")?;
            dev.write(&dart_stage_mask(n))?;
            // A stage that is no longer enabled cannot stay active.
            if active >= i64::from(n) {
                dev.write(&dart_active(n - 1))?;
                merge_setting(
                    &mut self.settings,
                    SettingKey::DpiStageActive,
                    SettingValue::Int(i64::from(n)),
                );
            }
            return Ok(());
        }
        let s = &self.settings;
        let single = if key == SettingKey::ReportRate {
            let hz = int(s, SettingKey::ReportRate, 1000);
            Some(dart_rate(hz).with_context(|| format!("unsupported rate {hz}"))?)
        } else if key == SettingKey::DpiStageActive {
            let stage = dart_active_index(int(s, key, 1), i64::from(dart_stage_count(s)))?;
            Some(dart_active(stage))
        } else {
            STAGES
                .iter()
                .position(|&k| k == key)
                .map(|i| dart_stage(i as u8, int(s, key, 800)))
        };
        if let Some(p) = single {
            return self.dev.as_mut().context("not connected")?.write(&p);
        }
        let packets = dart_packets(
            dart_parts(self.spec).1,
            text(s, SettingKey::Effect, "static"),
            rgb(s),
            int(s, SettingKey::Brightness, 100),
            text(s, SettingKey::Speed, "medium"),
        );
        let dev = self.dev.as_mut().context("not connected")?;
        for p in packets {
            dev.write(&p)?;
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

impl DeviceAdapter for DartMouse {
    fn id(&self) -> &DeviceId {
        &self.id
    }

    fn snapshot(&self) -> DeviceSnapshot {
        DeviceSnapshot {
            id: self.id.clone(),
            kind: DeviceKind::Mouse,
            name: self.spec.name.into(),
            connected: self.dev.is_some(),
            batteries: vec![self.battery.clone()],
            settings: self.settings.clone(),
            controls: dart_controls(
                text(&self.settings, SettingKey::Effect, "static"),
                dart_stage_count(&self.settings),
                dart_parts(self.spec).0,
                dart_save_blocked(self.spec),
            ),
            last_error: self.last_error.clone(),
        }
    }

    fn set(&mut self, key: SettingKey, value: SettingValue) -> Result<()> {
        let before = self.settings.clone();
        merge_setting(&mut self.settings, key, value);
        // Turning save mode on stores the live profile once; off writes nothing.
        if key == SettingKey::SaveToDevice {
            if self.saving() {
                if let Err(e) = self.save() {
                    self.settings = before;
                    return Err(e);
                }
            }
            return self.persist();
        }
        if let Err(mut e) = self.apply(key) {
            // The mouse kept its old value; so do the UI and the file.
            self.settings = before;
            if DART_LIGHTING.contains(&key) {
                // An LED written before the failure gets the old lighting back.
                if let Err(re) = self.apply(key) {
                    e = anyhow::anyhow!(
                        "{e:#}; restoring the previous value also failed ({re:#}), the mouse may show part of the change"
                    );
                }
            }
            self.last_error = Some(e.to_string());
            return Err(e);
        }
        self.last_error = None;
        self.persist()?;
        if self.saving() {
            self.save()
                .context("changed, but not saved to device memory")?;
        }
        Ok(())
    }

    fn set_many(&mut self, values: &[(SettingKey, SettingValue)]) -> Result<()> {
        // The worker checked the active stage against the old mask. Check
        // the requested pair before applying even unrelated settings.
        let requested = |key| {
            values
                .iter()
                .find(|(k, _)| *k == key)
                .and_then(|(_, v)| v.as_int())
        };
        if let Some(active) = requested(SettingKey::DpiStageActive) {
            let count = requested(SettingKey::DpiStageCount)
                .unwrap_or_else(|| i64::from(dart_stage_count(&self.settings)));
            dart_active_index(active, count)?;
        }
        crate::drivers::set_colors(self, values, |a| vec![&mut a.settings])
    }

    /// Heartbeat every [`POLL`]; silence means the mouse is off or asleep.
    fn tick(&mut self) -> Result<()> {
        let Some(dev) = self.dev.as_mut() else {
            return Ok(());
        };
        // Status reports (DPI button, link, reset) arrive unsolicited.
        for r in read_reports(dev, Duration::ZERO, |_| false)? {
            self.status(&r);
        }
        let Some(dev) = self.dev.as_mut() else {
            return Ok(());
        };
        if self.last_poll.is_some_and(|t| t.elapsed() < POLL) {
            return Ok(());
        }
        self.last_poll = Some(Instant::now());
        let reports = exchange(dev, &dart_cmd(&[0x51]), REPLY_WAIT, |r| {
            parse_heartbeat(r).is_some()
        })?;
        for r in &reports {
            self.status(r);
        }
        let b = &mut self.battery;
        let was_present = b.present;
        match reports.iter().find_map(|r| parse_heartbeat(r)) {
            Some((level, charging)) => {
                (b.present, b.percent, b.charging) = (true, Some(level), charging)
            }
            None => (b.present, b.percent, b.charging) = (false, None, false),
        }
        if self.battery.present && !was_present {
            // Back from off or asleep: its volatile settings are lost.
            self.restore();
        }
        Ok(())
    }

    fn shutdown(&mut self) {
        self.dev = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `33 02` read back from a Haste 2 Wireless (ngenuity-linux-cli §5.4).
    const TABLE: [u8; 30] = [
        0x33, 0x02, 0x08, 0x1f, 0x02, 0x07, 0x00, 0xff, 0x00, 0x00, 0x0f, 0x00, 0x00, 0x00, 0xff,
        0x1f, 0x00, 0xff, 0xff, 0x00, 0x3f, 0x00, 0x00, 0xff, 0x00, 0x7f, 0x00, 0xff, 0xff, 0xff,
    ];

    #[test]
    fn dpi_table_read_and_rewrite() {
        let reply = pad(&TABLE, 64);
        assert_eq!(parse_dpi(&reply), Some((1600, Some(1000))));
        let edit = TableEdit {
            dpi: Some(3600),
            hz: Some(250),
            ..TableEdit::default()
        };
        let w = dpi_write(&reply, &edit).unwrap();
        assert_eq!(w[..7], [0x32, 0x01, 0x00, 0x00, 0x20, 0x1f, 0x02]);
        // Stage 2 = 3600 / 50 - 1 = 0x47; the others and every color kept.
        let mut stages = TABLE[5..20].to_vec();
        stages[10] = 0x47;
        assert_eq!(w[7..22], stages[..]);
        assert_eq!(w[22..32], TABLE[20..30]);
        assert_eq!(w.len(), 64);
        // Unchanged rewrite reproduces the table.
        assert_eq!(
            dpi_write(&reply, &TableEdit::default()).unwrap()[4..32],
            reply[2..30]
        );
    }

    #[test]
    fn dpi_stages_read_and_rewrite() {
        let reply = pad(&TABLE, 64);
        // Mask 1f, active stage index 2: 400, 800, 1600, 3200, 6400 DPI.
        let (mask, active, stages) = parse_stages(&reply).unwrap();
        assert_eq!((mask, active), (0x1f, 2));
        assert_eq!(stages, [400, 800, 1600, 3200, 6400].map(Some));
        // Stage 4 to 1000 DPI (code 19) and stage 1 active; the rest kept.
        let mut edit = TableEdit {
            active: Some(0),
            ..TableEdit::default()
        };
        edit.stages[3] = Some(1000);
        let w = dpi_write(&reply, &edit).unwrap();
        assert_eq!(w[..7], [0x32, 0x01, 0x00, 0x00, 0x08, 0x1f, 0x00]);
        assert_eq!(w[22..24], [19, 0]);
        assert_eq!(w[7..22], TABLE[5..20]);
        assert_eq!(w[24..32], TABLE[22..30]);
        // `dpi` lands in the new active stage, after the stage edits.
        edit.dpi = Some(900);
        assert_eq!(dpi_write(&reply, &edit).unwrap()[7..9], [17, 0]);
        // A stage outside the mask cannot become active.
        let mut two = reply.clone();
        two[3] = 0x03;
        assert_eq!(
            parse_stages(&two).unwrap().2,
            [Some(400), Some(800), None, None, None]
        );
        let to_third = TableEdit {
            active: Some(2),
            ..TableEdit::default()
        };
        assert!(dpi_write(&two, &to_third).is_none());
        let c = stage_controls(0x03, 26000.0);
        let pick = c
            .iter()
            .find(|m| m.key == SettingKey::DpiStageActive)
            .unwrap();
        assert!(pick.validate(&SettingValue::Int(2)).is_ok());
        assert!(pick.validate(&SettingValue::Int(3)).is_err());
        assert!(
            c.iter()
                .find(|m| m.key == SettingKey::DpiStage3)
                .unwrap()
                .hidden
        );
        assert!(stage_controls(0, 26000.0).is_empty());
    }

    #[test]
    fn dpi_follows_the_active_stage() {
        let int = SettingValue::Int;
        let mut s = SettingsMap::new();
        merge_setting(&mut s, SettingKey::DpiStage2, int(800));
        merge_setting(&mut s, SettingKey::DpiStage3, int(1600));
        merge_setting(&mut s, SettingKey::DpiStageActive, int(3));
        link_dpi(&mut s, SettingKey::DpiStageActive);
        assert_eq!(get_setting(&s, SettingKey::Dpi), Some(&int(1600)));
        merge_setting(&mut s, SettingKey::Dpi, int(2000));
        link_dpi(&mut s, SettingKey::Dpi);
        assert_eq!(get_setting(&s, SettingKey::DpiStage3), Some(&int(2000)));
        merge_setting(&mut s, SettingKey::DpiStage2, int(500));
        link_dpi(&mut s, SettingKey::DpiStage2);
        assert_eq!(get_setting(&s, SettingKey::Dpi), Some(&int(2000)));
    }

    #[test]
    fn editing_another_stage_keeps_the_shown_dpi() {
        let int = SettingValue::Int;
        let mut shown = SettingsMap::new();
        merge_setting(&mut shown, SettingKey::DpiStage3, int(1600));
        merge_setting(&mut shown, SettingKey::DpiStageActive, int(3));
        merge_setting(&mut shown, SettingKey::Dpi, int(1600));
        let mut user = SettingsMap::new();
        merge_setting(&mut user, SettingKey::Dpi, int(1600));
        record(&mut user, &mut shown, SettingKey::DpiStage2, &int(500));
        assert_eq!(get_setting(&shown, SettingKey::Dpi), Some(&int(1600)));
        // The saved one has no active stage to follow: dropped.
        assert_eq!(get_setting(&user, SettingKey::Dpi), None);
        record(&mut user, &mut shown, SettingKey::DpiStage3, &int(800));
        assert_eq!(get_setting(&shown, SettingKey::Dpi), Some(&int(800)));
    }

    #[test]
    fn stage_pick_before_the_table_read_keeps_the_stage_dpi() {
        // Saved DPI 800, mouse asleep at start (no table read), stage 4 picked.
        let int = SettingValue::Int;
        let mut user = SettingsMap::new();
        merge_setting(&mut user, SettingKey::Dpi, int(800));
        let mut shown = user.clone();
        record(&mut user, &mut shown, SettingKey::DpiStageActive, &int(4));
        assert_eq!(get_setting(&shown, SettingKey::Dpi), None);
        // The wake-up re-apply uses only the user's choices.
        let get = |k| get_setting(&user, k).and_then(|v| v.as_int());
        let edit = TableEdit {
            stages: STAGES.map(get),
            active: get(SettingKey::DpiStageActive).and_then(|n| u8::try_from(n - 1).ok()),
            dpi: get(SettingKey::Dpi),
            hz: get(SettingKey::ReportRate),
        };
        let w = dpi_write(&pad(&TABLE, 64), &edit).unwrap();
        assert_eq!(w[6], 3);
        // Stage 4 keeps 3200 DPI (code 63).
        assert_eq!(w[7..32], TABLE[5..30]);
    }

    #[test]
    fn sensor_brightness_and_presets() {
        let reply = pad(&[0x37, 0x02, 0x00, 0x00, 0x00, 0x02], 64);
        assert_eq!(parse_lift(&reply), Some(2));
        assert_eq!(
            lift_write(&reply, 1).unwrap(),
            pad(&[0x36, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00], 64)
        );
        assert_eq!(
            lift_write(&reply, 2).unwrap()[..9],
            [0x36, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00]
        );
        // Captured values: 1 % -> 02, 51 % -> 82, 100 % -> ff.
        assert_eq!(brightness_write(1)[..5], [0x40, 0x01, 0x00, 0x00, 0x02]);
        assert_eq!(brightness_write(51)[4], 0x82);
        assert_eq!(brightness_write(100)[4], 0xff);
        assert_eq!(parse_brightness(&[0x41, 0x02, 0x82]), Some(51));
        assert_eq!(parse_brightness(&[0x41, 0x02, 0xff]), Some(100));
        // Live preset tests from the Haste 2 Wireless notes.
        assert_eq!(
            preset_write("off", [0; 3], "medium"),
            pad(&[0x42, 0x02, 0, 0, 0], 64)
        );
        assert_eq!(
            preset_write("static", [0xff, 0, 0], "medium"),
            pad(&[0x42, 0x02, 0, 0, 0x01, 0, 0, 0, 0x01, 0xff, 0, 0], 64)
        );
        assert_eq!(
            preset_write("breathing", [0, 0xff, 0], "medium"),
            pad(&[0x42, 0x02, 0, 0, 0x02, 0x32, 0, 0, 0x01, 0, 0xff, 0], 64)
        );
        assert_eq!(
            preset_write("spectrum", [0; 3], "medium"),
            pad(&[0x42, 0x02, 0, 0, 0x04, 0x32, 0, 0, 0xfe], 64)
        );
        assert_eq!(parse_effect(&[0x43, 0x03, 0x06, 0x32, 0x00]), None);
        assert_eq!(parse_effect(&[0x43, 0x03, 0x02]), Some("breathing"));
        assert!(is_reply(&[0x43, 0x02], 0x42, 0x02));
        assert!(!is_reply(&[0xff, 0x01], 0x42, 0x02));
    }

    /// A universal-protocol mouse with a live (0) and an onboard (1) slot.
    struct TwoSlots {
        table: [Vec<u8>; 2],
        bright: [u8; 2],
        /// `37 02` replies of slot 0 and 1.
        sensor: [Vec<u8>; 2],
        drop_writes: bool,
        writes: Vec<Vec<u8>>,
    }

    impl TwoSlots {
        fn new() -> Self {
            let mut saved = pad(&TABLE, 64);
            saved[10] = 0x1f; // stage 2 differs on the onboard slot
            Self {
                table: [pad(&TABLE, 64), saved],
                bright: [0x82, 0xff],
                sensor: [
                    pad(&[0x37, 0x02, 0x00, 0x01, 0x00, 0x02, 0x01], 64),
                    pad(&[0x37, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00], 64),
                ],
                drop_writes: false,
                writes: vec![],
            }
        }

        fn query(&mut self, req: &[u8]) -> Result<Option<Vec<u8>>> {
            let keep = !self.drop_writes;
            Ok(Some(match *req {
                [0x32, 0x02, slot, ..] => self.table[usize::from(slot)].clone(),
                [0x40, 0x02, slot, ..] => pad(&[0x41, 0x02, self.bright[usize::from(slot)]], 64),
                [0x36, 0x02, slot, ..] => self.sensor[usize::from(slot)].clone(),
                [0x36, 0x01, slot, 0x00, ..] => {
                    self.writes.push(req.to_vec());
                    if keep {
                        self.sensor[usize::from(slot)][2..7].copy_from_slice(&req[4..9]);
                    }
                    pad(&[0x37, 0x01], 64)
                }
                [0x32, 0x01, slot, 0x00, ..] => {
                    self.writes.push(req.to_vec());
                    if keep {
                        let t = &mut self.table[usize::from(slot)];
                        t[2..60].copy_from_slice(&req[4..62]);
                    }
                    pad(&[0x33, 0x01], 64)
                }
                [0x40, 0x01, slot, 0x00, b, ..] => {
                    self.writes.push(req.to_vec());
                    if keep {
                        self.bright[usize::from(slot)] = b;
                    }
                    pad(&[0x41, 0x01], 64)
                }
                _ => bail!("unexpected {:02x?}", &req[..4]),
            }))
        }
    }

    #[test]
    fn save_copies_live_slot_to_onboard_slot() {
        let mut m = TwoSlots::new();
        store_table(&mut |r: &[u8]| m.query(r)).unwrap();
        // ngenuity-linux-cli encode_dpi_table(slot=1) / Saga Control
        // build_dpi_packet(profile=True): 32 01 01 00 <rate> <mask> <active> <stages>.
        assert_eq!(m.writes.len(), 1);
        assert_eq!(m.writes[0][..7], [0x32, 0x01, 0x01, 0x00, 0x08, 0x1f, 0x02]);
        assert_eq!(m.writes[0][7..32], TABLE[5..30]);
        assert_eq!(m.table[1], m.table[0]);

        store_brightness(&mut |r: &[u8]| m.query(r)).unwrap();
        assert_eq!(m.writes[1][..6], [0x40, 0x01, 0x01, 0x00, 0x82, 0x00]);
        assert_eq!(m.bright, [0x82, 0x82]);
    }

    #[test]
    fn save_aborts_on_bad_tables_and_checks_read_back() {
        // Invalid onboard table (unknown rate code): nothing written.
        let mut m = TwoSlots::new();
        m.table[1][2] = 0x03;
        assert!(store_table(&mut |r: &[u8]| m.query(r)).is_err());
        assert!(m.writes.is_empty());
        // Invalid live table (enabled stage with DPI code 0): nothing written.
        let mut m = TwoSlots::new();
        m.table[0][5] = 0x00;
        assert!(store_table(&mut |r: &[u8]| m.query(r)).is_err());
        assert!(m.writes.is_empty());
        // Active stage not enabled.
        let mut m = TwoSlots::new();
        m.table[0][4] = 0x06;
        assert!(store_table(&mut |r: &[u8]| m.query(r)).is_err());
        // A write the mouse dropped is reported, not assumed.
        let mut m = TwoSlots::new();
        m.drop_writes = true;
        let err = store_table(&mut |r: &[u8]| m.query(r)).unwrap_err();
        assert!(err.to_string().contains("reads back"), "{err}");
        assert!(store_brightness(&mut |r: &[u8]| m.query(r)).is_err());
        // No reply at all.
        assert!(store_table(&mut |_: &[u8]| Ok(None)).is_err());
    }

    #[test]
    fn lift_off_save_copies_the_live_sensor_bytes() {
        // NGENUITY (Haste 2 Wireless) sends the sensor packet to the onboard
        // slot in its Save: `36 01 01 00 <snap> <tune> <tune_en> <lift> <motion>`.
        let mut m = TwoSlots::new();
        store_lift(&mut |r: &[u8]| m.query(r)).unwrap();
        assert_eq!(
            m.writes[0][..9],
            [0x36, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x02, 0x01]
        );
        assert_eq!(m.sensor[1][2..7], m.sensor[0][2..7]);
        // An unknown lift-off code on either slot aborts before any write.
        for slot in 0..2 {
            let mut m = TwoSlots::new();
            m.sensor[slot][5] = 0x05;
            assert!(store_lift(&mut |r: &[u8]| m.query(r)).is_err());
            assert!(m.writes.is_empty());
        }
        // A dropped write is reported; so is no answer.
        let mut m = TwoSlots::new();
        m.drop_writes = true;
        let err = store_lift(&mut |r: &[u8]| m.query(r)).unwrap_err();
        assert!(err.to_string().contains("read back"), "{err}");
        assert!(store_lift(&mut |_: &[u8]| Ok(None)).is_err());
        // Only the Haste 2 Wireless saves lift-off; the Saga Pro's NGENUITY
        // Save sends it to the live slot.
        assert!(saved_by(SettingKey::LiftOffDistance, HASTE_2_WIRELESS_CAPS));
        let Family::Universal { caps, .. } = SAGA_PRO.family else {
            unreachable!()
        };
        assert!(!saved_by(SettingKey::LiftOffDistance, caps));
    }

    #[test]
    fn ack_status_follows_ngenuity() {
        // `ff 01 <12-byte id> <cmd> <sub> <status>`.
        let mut ack = pad(&[0xff, 0x01], 64);
        ack[14..17].copy_from_slice(&[0x32, 0x01, 0x00]);
        assert_eq!(ack_status(&ack, 0x32, 0x01), Some(0));
        ack[16] = 0x01;
        assert_eq!(ack_status(&ack, 0x32, 0x01), Some(ACK_FAILURE));
        // Another command's ack, or another report, is not this one's.
        assert_eq!(ack_status(&ack, 0x36, 0x01), None);
        assert_eq!(ack_status(&pad(&[0x33, 0x01], 64), 0x32, 0x01), None);
        assert!(is_write(0x32, 0x01) && is_write(0x40, 0x01) && is_write(0x36, 0x01));
        // Reads and the `42 02` preset (the mouse answers) wait for the reply.
        assert!(!is_write(0x32, 0x02) && !is_write(0x42, 0x02) && !is_write(0x52, 0x01));
    }

    #[test]
    fn model_data_matches_ngenuity() {
        let caps = |s: &Spec<Family>| match s.family {
            Family::Universal { caps, .. } => caps,
            Family::Dart { .. } => unreachable!(),
        };
        let links = |s: &Spec<Family>| match s.family {
            Family::Universal { links, .. } => links,
            Family::Dart { .. } => unreachable!(),
        };
        for s in ALL
            .iter()
            .filter(|s| matches!(s.family, Family::Universal { .. }))
        {
            // Every PID has exactly one link and vice versa.
            assert_eq!(links(s).len(), s.pids.len(), "{}", s.name);
            assert!(links(s).iter().zip(s.pids).all(|(l, p)| l.pid == *p));
            assert!(links(s).iter().all(|l| l.rates <= RATE_CODES.len()));
            assert!(caps(s).max_dpi <= 26000 && caps(s).max_dpi % 50 == 0);
        }
        assert_eq!(caps(&HASTE_2_CORE).max_dpi, 8000);
        assert_eq!(caps(&HASTE_2_CORE_WIRELESS).max_dpi, 12000);
        assert_eq!(caps(&FUSE_WIRELESS).max_dpi, 12000);
        assert!(!caps(&HASTE_2_CORE).lift && !caps(&FUSE_WIRELESS).lift);
        assert!(caps(&HASTE_2).lift);
        // A cable keeps NGENUITY's cable rates; 8000 Hz only on Haste 2 / Saga.
        assert_eq!(links(&SAGA_PRO)[0].rates, R4K);
        assert_eq!(links(&SAGA_PRO)[1].rates, R1K);
        assert_eq!(links(&HASTE_2_PRO)[0], link(0x0cbd, 3, false, R4K));
        assert_eq!(links(&HASTE_2)[0].rates, R8K);
        assert_eq!(links(&SAGA)[0].rates, R8K);
        assert_eq!(RATE_CODES[R8K - 1].0, 8000);
        assert_eq!(RATE_CODES[R4K - 1].0, 4000);
        assert_eq!(RATE_CODES[R1K - 1].0, 1000);
        // The slider follows the model's maximum; no lift-off control without it.
        let c = universal_controls("", R1K, caps(&HASTE_2_CORE), 0x03);
        let dpi = c.iter().find(|m| m.key == SettingKey::Dpi).unwrap();
        assert!(dpi.validate(&SettingValue::Int(8000)).is_ok());
        assert!(dpi.validate(&SettingValue::Int(8050)).is_err());
        assert!(c.iter().all(|m| m.key != SettingKey::LiftOffDistance));
        // The Haste 2 Wireless cable is a second PID of the same model.
        assert_eq!(HASTE_2_WIRELESS.pids, [0x0f98, 0x0d97]);
    }

    #[test]
    fn live_table_write_is_read_back() {
        let mut m = TwoSlots::new();
        let edit = TableEdit {
            hz: Some(250),
            ..TableEdit::default()
        };
        let w = dpi_write(&pad(&TABLE, 64), &edit).unwrap();
        m.query(&w).unwrap();
        check_live(&mut |r: &[u8]| m.query(r), &w, true).unwrap();
        // A write the mouse dropped, or no answer at all, is an error.
        let mut m = TwoSlots::new();
        m.drop_writes = true;
        m.query(&w).unwrap();
        let err = check_live(&mut |r: &[u8]| m.query(r), &w, true).unwrap_err();
        assert!(err.to_string().contains("reads back"), "{err}");
        let err = check_live(&mut |_: &[u8]| Ok(None), &w, true).unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");
        // An acked brightness write is done at its ack; presets have no read-back here.
        let b = brightness_write(50);
        check_live(&mut |_: &[u8]| Ok(None), &b, true).unwrap();
        check_live(
            &mut |_: &[u8]| Ok(None),
            &preset_write("off", [0; 3], ""),
            false,
        )
        .unwrap();
        // Without an ack the brightness is read back.
        let mut m = TwoSlots::new();
        m.query(&b).unwrap();
        check_live(&mut |r: &[u8]| m.query(r), &b, false).unwrap();
        let mut m = TwoSlots::new();
        m.drop_writes = true;
        m.query(&b).unwrap();
        let err = check_live(&mut |r: &[u8]| m.query(r), &b, false).unwrap_err();
        assert!(err.to_string().contains("reads back"), "{err}");
        let err = check_live(&mut |_: &[u8]| Ok(None), &b, false).unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");
    }

    #[test]
    fn save_controls() {
        let save = |c: Vec<SettingMeta>| {
            c.into_iter()
                .find(|c| c.key == SettingKey::SaveToDevice)
                .unwrap()
        };
        // Offered where docs/onboard-writes/hyperx.md rates it (Haste 2
        // Wireless with presets, Saga Pro without), blocked on the rest.
        for s in ALL {
            let Family::Universal { caps, .. } = s.family else {
                continue;
            };
            if !caps.dpi {
                continue;
            }
            let m = save(universal_controls("static", 4, caps, 0x1f));
            let researched = [HASTE_2_WIRELESS.name, SAGA_PRO.name].contains(&s.name);
            assert!(m.persistent, "{}", s.name);
            assert_eq!(m.blocked.is_none(), researched, "{}", s.name);
        }
        assert!(saved_by(SettingKey::Dpi, STANDARD) && saved_by(SettingKey::Brightness, STANDARD));
        assert!(!saved_by(SettingKey::LiftOffDistance, STANDARD));
        assert!(!saved_by(SettingKey::Effect, STANDARD));
        // NGENUITY sends `de ff` itself to the Dart: an owner opt-in, not a
        // placeholder; the Haste Wireless's save is not researched.
        for (spec, researched) in [(&DART, true), (&DART_HP, true), (&HASTE_WIRELESS, false)] {
            let m = save(dart_controls("static", 5, true, dart_save_blocked(spec)));
            assert!(m.persistent, "{}", spec.name);
            assert_eq!(m.blocked.is_none(), researched, "{}", spec.name);
        }
    }

    #[test]
    fn alloy_rise_keyboards_only_have_brightness() {
        // NGENUITY `UniversalKeyboardBase.ChangeBrightness`: the generic `40 01`.
        for (spec, battery) in [
            (&ALLOY_RISE, false),
            (&ALLOY_RISE_75, false),
            (&ALLOY_RISE_75_WIRELESS, true),
        ] {
            let Family::Universal { links, caps } = spec.family else {
                unreachable!()
            };
            assert_eq!(caps.kind, DeviceKind::Keyboard, "{}", spec.name);
            assert_eq!(caps.battery, battery, "{}", spec.name);
            assert_eq!(links.len(), spec.pids.len());
            let c = universal_controls("", 0, caps, 0x1f);
            assert_eq!(
                c.iter().map(|m| m.key).collect::<Vec<_>>(),
                [SettingKey::Brightness],
                "{}",
                spec.name
            );
        }
        assert_eq!(ALLOY_RISE_75_WIRELESS.pids, [0x01b9, 0x0eb8]);
        // Mice keep their battery and DPI controls and the kind.
        let Family::Universal { caps, .. } = HASTE_2.family else {
            unreachable!()
        };
        assert!(caps.battery && caps.dpi && caps.kind == DeviceKind::Mouse);
    }

    #[test]
    fn haste_wireless_is_a_single_led_dart_without_dpi() {
        // NGENUITY `CMDMSPulsefireHasteWirelessShowLighting`: led 0, mode 0.
        let (dpi, leds, cable) = dart_parts(&HASTE_WIRELESS);
        assert!(!dpi && cable == 2);
        let p = dart_packets(leds, "static", [1, 2, 3], 100, "medium");
        assert_eq!(p.len(), 1);
        assert_eq!(
            p[0][1..13],
            [0xd2, 0x00, 0x00, 0x08, 1, 2, 3, 1, 2, 3, 100, 0]
        );
        assert_eq!(
            dart_packets(leds, "spectrum", [0; 3], 100, "medium").len(),
            1
        );
        let c = dart_controls("static", 5, dpi, dart_save_blocked(&HASTE_WIRELESS));
        assert!(c.iter().all(|m| !matches!(
            m.key,
            SettingKey::DpiStage1 | SettingKey::DpiStageActive | SettingKey::DpiStageCount
        )));
        assert!(c.iter().any(|m| m.key == SettingKey::ReportRate));
        assert_eq!(HASTE_WIRELESS.pids, [0x028e, 0x048e]);
        // The Dart keeps two LEDs and its stages.
        assert_eq!(dart_parts(&DART), (true, DART_LEDS, 1));
    }

    #[test]
    fn dart_stage_mask_save_and_status() {
        // NGENUITY: `d3 01 00 01 <low bits for the profile's stage count>`.
        assert_eq!(
            dart_stage_mask(3)[..6],
            [0x00, 0xd3, 0x01, 0x00, 0x01, 0x07]
        );
        assert_eq!(dart_stage_mask(5)[5], 0x1f);
        assert_eq!(dart_stage_mask(0)[5], 0x01);
        assert_eq!(dart_save()[..4], [0x00, 0xde, 0xff, 0x00]);
        // `ff 03 <stage> <charging> <link> .. <reset>`.
        assert_eq!(
            parse_dart_status(&[0xff, 0x03, 2, 1, 1, 0, 0, 0]),
            Some(DartStatus {
                stage: 2,
                charging: true,
                linked: true,
                reset: false
            })
        );
        assert_eq!(
            parse_dart_status(&[0xff, 0x03, 0, 0, 0, 0, 1, 0]).map(|s| (s.linked, s.reset)),
            Some((false, true))
        );
        assert_eq!(parse_dart_status(&[0x51, 0x03, 0, 0, 0, 0, 0]), None);
        // The stage count hides the stages above it and limits the active one.
        let c = dart_controls("static", 3, true, None);
        let hidden = |k| c.iter().find(|m| m.key == k).unwrap().hidden;
        assert!(!hidden(SettingKey::DpiStage3) && hidden(SettingKey::DpiStage4));
        let active = c
            .iter()
            .find(|m| m.key == SettingKey::DpiStageActive)
            .unwrap();
        assert!(active.validate(&SettingValue::Int(3)).is_ok());
        assert!(active.validate(&SettingValue::Int(4)).is_err());
        let count = c
            .iter()
            .find(|m| m.key == SettingKey::DpiStageCount)
            .unwrap();
        assert!(count.validate(&SettingValue::Int(5)).is_ok());
        assert!(count.validate(&SettingValue::Int(6)).is_err());
        assert_eq!(dart_stage_count(&SettingsMap::new()), 5);
    }

    #[test]
    fn dart_packets_match_layout() {
        let p = dart_packets(DART_LEDS, "static", [1, 2, 3], 100, "fast");
        assert_eq!(p.len(), 2);
        assert_eq!(
            p[0][..13],
            [0x00, 0xd2, 0x10, 0x00, 0x08, 1, 2, 3, 1, 2, 3, 0x64, 0x00]
        );
        assert_eq!(p[1][2], DART_LED_LOGO);
        let p = dart_packets(DART_LEDS, "breathing", [1, 2, 3], 50, "slow");
        assert_eq!(p[0][3..13], [0x20, 0x08, 1, 2, 3, 1, 2, 3, 50, 0x64]);
        let p = dart_packets(DART_LEDS, "spectrum", [0; 3], 100, "medium");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0][1..5], [0xd2, 0x20, 0x12, 0x08]);
        assert_eq!(p[0][12], 0x32);
        assert!(p.iter().all(|p| p.len() == 65));
    }

    #[test]
    fn every_model_has_controls() {
        assert!(!universal_controls("static", 4, STANDARD, 0).is_empty());
        for (e, _) in UNI_EFFECTS {
            assert!(universal_controls(e, 4, HASTE_2_WIRELESS_CAPS, 0)
                .iter()
                .find(|c| c.key == SettingKey::Effect)
                .unwrap()
                .validate(&SettingValue::Text(e.into()))
                .is_ok());
        }
        for (e, _) in DART_EFFECTS {
            let c = dart_controls(e, 5, true, None);
            let color = c.iter().find(|c| c.key == SettingKey::ColorR).unwrap();
            assert_eq!(color.hidden, e == "spectrum");
        }
        // Saga Pro: brightness only; cable capped at 1000 Hz.
        let saga = universal_controls("", 6, STANDARD, 0x0f);
        assert!(saga.iter().all(|c| !matches!(
            c.key,
            SettingKey::Effect | SettingKey::ColorR | SettingKey::Speed
        )));
        let rate = saga
            .iter()
            .find(|c| c.key == SettingKey::ReportRate)
            .unwrap();
        assert!(rate.validate(&SettingValue::Int(4000)).is_ok());
        assert!(rate.validate(&SettingValue::Int(8000)).is_err());
        let Family::Universal { links, .. } = SAGA_PRO.family else {
            unreachable!()
        };
        assert_eq!(links.len(), SAGA_PRO.pids.len());
        assert!(links.iter().all(|l| SAGA_PRO.pids.contains(&l.pid)));
    }

    #[test]
    fn dart_rate_and_heartbeat() {
        assert_eq!(
            dart_rate(1000).unwrap()[..7],
            [0x00, 0xd0, 0x00, 0x00, 0x01, 0x03, 0x00]
        );
        assert_eq!(dart_rate(125).unwrap()[5], 0x00);
        assert!(dart_rate(2000).is_none());
        // Heartbeat example from the santeri3700 notes.
        assert_eq!(
            parse_heartbeat(&[0x51, 0, 0, 0x03, 57, 0x01, 0x0f, 0x8b, 0x10]),
            Some((57, true))
        );
        assert_eq!(parse_heartbeat(&[0x51, 0, 0, 0x03, 0xff, 0]), None);
        let c = dart_controls("static", 5, true, None);
        let rate = c.iter().find(|c| c.key == SettingKey::ReportRate).unwrap();
        assert!(rate.validate(&SettingValue::Int(500)).is_ok());
    }

    #[test]
    fn dart_dpi_stages_match_capture() {
        // santeri3700 ngenuity_initialization_2: stage 1 = 800, stage 2 = 1000 DPI,
        // then stage 1 selected.
        assert_eq!(
            dart_stage(0, 800)[..7],
            [0x00, 0xd3, 0x02, 0x00, 0x02, 0x10, 0x00]
        );
        assert_eq!(
            dart_stage(1, 1000)[1..7],
            [0xd3, 0x02, 0x01, 0x02, 0x14, 0x00]
        );
        // Notes: 16000 DPI = 0x0140 -> 40 01.
        assert_eq!(dart_stage(4, 16000)[5..7], [0x40, 0x01]);
        assert_eq!(dart_active(0)[..6], [0x00, 0xd3, 0x00, 0x00, 0x01, 0x00]);
        let c = dart_controls("static", 5, true, None);
        let stage = c.iter().find(|m| m.key == SettingKey::DpiStage5).unwrap();
        assert!(stage.validate(&SettingValue::Int(16000)).is_ok());
        assert!(stage.validate(&SettingValue::Int(16050)).is_err());
        let active = c
            .iter()
            .find(|m| m.key == SettingKey::DpiStageActive)
            .unwrap();
        assert!(active.validate(&SettingValue::Int(5)).is_ok());
    }

    #[test]
    fn saved_values_are_sanitized_before_they_are_sent() {
        let mut s = SettingsMap::new();
        merge_setting(&mut s, SettingKey::DpiStage1, SettingValue::Int(40_000));
        merge_setting(&mut s, SettingKey::DpiStageActive, SettingValue::Int(9));
        merge_setting(&mut s, SettingKey::ReportRate, SettingValue::Int(8000));
        crate::drivers::sanitize_saved(&mut s, &dart_controls("static", 5, true, None));
        assert_eq!(
            get_setting(&s, SettingKey::DpiStage1),
            Some(&SettingValue::Int(16_000))
        );
        assert_eq!(get_setting(&s, SettingKey::DpiStageActive), None);
        assert_eq!(get_setting(&s, SettingKey::ReportRate), None);
        // Universal mice: checked against every stage until the table is read.
        let mut s = SettingsMap::new();
        merge_setting(&mut s, SettingKey::LiftOffDistance, SettingValue::Int(7));
        merge_setting(&mut s, SettingKey::DpiStageActive, SettingValue::Int(5));
        crate::drivers::sanitize_saved(&mut s, &universal_controls("", 4, STANDARD, 0x1f));
        assert_eq!(get_setting(&s, SettingKey::LiftOffDistance), None);
        assert_eq!(
            get_setting(&s, SettingKey::DpiStageActive),
            Some(&SettingValue::Int(5))
        );
    }

    /// A Haste 2 Wireless adapter on `dev` (a plain file in place of hidraw).
    fn universal_on(dev: Option<HidrawDevice>, root: &std::path::Path) -> UniversalMouse {
        let Family::Universal { caps, .. } = HASTE_2_WIRELESS.family else {
            unreachable!()
        };
        UniversalMouse {
            spec: &HASTE_2_WIRELESS,
            id: DeviceId {
                vendor_id: HP,
                product_id: 0x0f98,
                instance: "fake".into(),
            },
            dev,
            cabled: false,
            rates: R1K,
            caps,
            user: SettingsMap::new(),
            settings: SettingsMap::new(),
            battery: BatteryState {
                label: "Mouse".into(),
                percent: None,
                charging: false,
                present: true,
            },
            online: true,
            sync: false,
            last_resync: None,
            resync_error: None,
            mask: 0,
            last_link: None,
            last_battery: None,
            failures: 0,
            last_error: None,
            paths: ConfigPaths {
                root: root.to_path_buf(),
                config_toml: root.join("config.toml"),
                devices_dir: root.join("devices"),
                profiles_dir: root.join("profiles"),
                remaps_dir: root.join("remaps"),
            },
        }
    }

    #[test]
    fn disabled_stage_picked_asleep_does_not_block_restore() {
        use SettingKey::*;
        let root = std::env::temp_dir().join(format!("hako-universal-wake-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let node = root.join("hidraw");
        let mut table = pad(&TABLE, 64);
        table[3] = 0x07; // Stages 1..3 only, third active.
        let mut ack = pad(&[0xff, 0x01], 64);
        ack[14..16].copy_from_slice(&[0x40, 0x01]);
        let mut records = Vec::new();
        for reply in [
            table.clone(),
            ack,
            table,
            uni(0x37, 2, &[]),
            uni(0x41, 2, &[127]),
            uni(0x43, 3, &[]),
        ] {
            records.extend([0; 64]);
            records.extend(reply);
        }
        std::fs::write(&node, records).unwrap();
        let mut m = universal_on(Some(HidrawDevice::open(&node).unwrap()), &root);
        for (k, v) in [(DpiStageActive, 5), (Dpi, 3200), (Brightness, 50)] {
            record(&mut m.user, &mut m.settings, k, &SettingValue::Int(v));
        }
        m.resync().unwrap();
        assert_eq!(m.mask, 7);
        assert_eq!(int(&m.settings, DpiStageActive, 0), 3);
        assert_eq!(int(&m.settings, Dpi, 0), 1600);
        assert!(get_setting(&m.user, DpiStageActive).is_none());
        assert_eq!(
            &std::fs::read(&node).unwrap()[128..192],
            brightness_write(50)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_write_refused_on_every_try_is_an_error() {
        let root = std::env::temp_dir().join(format!("hako-universal-nak-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let node = root.join("hidraw");
        let mut nak = pad(&[0xff, 0x01], 64);
        nak[14..17].copy_from_slice(&[0x40, 0x01, ACK_FAILURE]);
        // Each try writes its request over one record and reads the next.
        std::fs::write(&node, nak.repeat(2 * (ACK_RETRIES + 1))).unwrap();
        let mut m = universal_on(Some(HidrawDevice::open(&node).unwrap()), &root);
        let err = m.query(&brightness_write(50)).unwrap_err();
        assert!(err.to_string().contains("refused"), "{err}");
        // Acked at once: done.
        let mut ok = nak.clone();
        ok[16] = 0x00;
        std::fs::write(&node, [nak, ok].concat()).unwrap();
        let mut m = universal_on(Some(HidrawDevice::open(&node).unwrap()), &root);
        assert_eq!(m.query(&brightness_write(50)).unwrap(), None);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A save mode left on in an older file sends nothing where the save is
    /// blocked.
    #[test]
    fn a_blocked_save_never_writes() {
        let mut m = universal_on(None, &std::env::temp_dir());
        m.caps = STANDARD;
        merge_setting(
            &mut m.user,
            SettingKey::SaveToDevice,
            SettingValue::Bool(true),
        );
        assert!(!m.saving());
        let err = m.store(None).unwrap_err();
        assert!(err.to_string().contains("researched"), "{err}");

        let mut settings = SettingsMap::new();
        merge_setting(
            &mut settings,
            SettingKey::SaveToDevice,
            SettingValue::Bool(true),
        );
        let mut d = DartMouse {
            spec: &HASTE_WIRELESS,
            id: m.id.clone(),
            dev: None,
            settings,
            battery: m.battery.clone(),
            last_poll: None,
            last_error: None,
            paths: m.paths.clone(),
        };
        assert!(!d.saving());
        let err = d.save().unwrap_err();
        assert!(err.to_string().contains("Haste Wireless"), "{err}");
    }

    #[test]
    fn dpi_edit_after_button_press_saves_the_live_stage() {
        use SettingKey::*;
        let int = SettingValue::Int;
        let mut m = universal_on(None, &std::env::temp_dir());
        record(&mut m.user, &mut m.settings, DpiStageActive, &int(1));
        record(&mut m.user, &mut m.settings, Dpi, &int(400));
        m.event(&[0xfb, 0x08, 1, 15, 0]); // Stage 2, 800 DPI.
        assert_eq!(get_setting(&m.user, DpiStageActive), Some(&int(1)));
        record(&mut m.user, &mut m.settings, Dpi, &int(1200));
        for s in [&m.user, &m.settings] {
            assert_eq!(get_setting(s, DpiStageActive), Some(&int(2)));
            assert_eq!(get_setting(s, DpiStage1), Some(&int(400)));
            assert_eq!(get_setting(s, DpiStage2), Some(&int(1200)));
            assert_eq!(get_setting(s, Dpi), Some(&int(1200)));
        }
    }

    fn dart_on_file(name: &str) -> DartMouse {
        let root = std::env::temp_dir().join(format!("hako-dart-{name}-{}", std::process::id()));
        let m = universal_on(None, &root);
        m.paths.ensure().unwrap();
        let node = root.join("hidraw");
        std::fs::write(&node, []).unwrap();
        DartMouse {
            spec: &DART,
            id: DeviceId {
                vendor_id: DART.vid,
                product_id: DART.pids[0],
                instance: "fake".into(),
            },
            dev: Some(HidrawDevice::open(&node).unwrap()),
            settings: SettingsMap::new(),
            battery: m.battery,
            last_poll: None,
            last_error: None,
            paths: m.paths,
        }
    }

    #[test]
    fn dart_restores_lighting_once_without_an_explicit_effect() {
        use SettingKey::*;
        let mut m = dart_on_file("restore");
        let node = m.paths.root.join("hidraw");
        m.restore();
        assert!(std::fs::read(&node).unwrap().is_empty());
        merge_setting(&mut m.settings, Brightness, SettingValue::Int(25));
        m.restore();
        let packets = std::fs::read(&node).unwrap();
        assert_eq!(packets.len(), 2 * 65);
        assert_eq!((packets[11], packets[65 + 11]), (25, 25));
        merge_setting(&mut m.settings, ColorR, SettingValue::Int(42));
        m.restore();
        let packets = std::fs::read(&node).unwrap();
        assert_eq!(packets.len(), 4 * 65);
        assert_eq!(packets[2 * 65 + 5], 42);
        std::fs::remove_dir_all(m.paths.root).unwrap();
    }

    #[test]
    fn dart_checks_the_final_stage_mask_before_writing() {
        use SettingKey::*;
        let int = SettingValue::Int;
        let mut m = dart_on_file("stages");
        let node = m.paths.root.join("hidraw");
        merge_setting(&mut m.settings, DpiStageCount, int(5));
        merge_setting(&mut m.settings, DpiStageActive, int(5));
        let before = m.settings.clone();
        let mut pair = [(DpiStageCount, int(2)), (DpiStageActive, int(5))];
        for _ in 0..2 {
            assert!(m
                .set_many(&[(ReportRate, int(500)), pair[0].clone(), pair[1].clone()])
                .is_err());
            assert_eq!(m.settings, before);
            assert!(std::fs::read(&node).unwrap().is_empty());
            pair.reverse();
        }
        m.set(DpiStageCount, int(2)).unwrap();
        assert_eq!(get_setting(&m.settings, DpiStageActive), Some(&int(2)));
        let packets = std::fs::read(&node).unwrap();
        assert!(m.set(DpiStageActive, int(3)).is_err());
        assert_eq!(std::fs::read(&node).unwrap(), packets);
        m.set_many(&[(DpiStageCount, int(1)), (DpiStageActive, int(1))])
            .unwrap();
        assert_eq!(get_setting(&m.settings, DpiStageActive), Some(&int(1)));
        std::fs::remove_dir_all(m.paths.root).unwrap();
    }

    #[test]
    fn a_dpi_event_outside_the_models_range_is_ignored() {
        let mut m = universal_on(None, &std::env::temp_dir());
        // `fb 08 <stage> <code u16 LE>`: stage 2 at 1600 DPI (code 31).
        m.event(&[0xfb, 0x08, 0x01, 31, 0x00]);
        let dpi = |m: &UniversalMouse| get_setting(&m.settings, SettingKey::Dpi).cloned();
        assert_eq!(dpi(&m), Some(SettingValue::Int(1600)));
        // Code ffff would read as 3.2 million DPI.
        m.event(&[0xfb, 0x08, 0x01, 0xff, 0xff]);
        assert_eq!(dpi(&m), Some(SettingValue::Int(1600)));
    }

    /// Read-only probe: connection, battery and the live DPI table.
    #[test]
    #[ignore]
    fn hw_haste_2_wireless_read() {
        let paths = ConfigPaths::xdg().unwrap();
        let mut m = UniversalMouse::open(&HASTE_2_WIRELESS, 0x0f98, paths).unwrap();
        m.query(&uni(0x52, 0x01, &[])).unwrap();
        m.query(&uni(0x50, 0x02, &[])).unwrap();
        let t = m.query(&uni(0x32, 0x02, &[0])).unwrap();
        eprintln!(
            "online={} battery={:?} dpi={:?}",
            m.online,
            m.battery,
            t.as_deref().and_then(parse_dpi)
        );
    }
}
