//! SteelSeries headsets, mice and keyboards.
//!
//! - `nova_pro`: Arctis Nova Pro Wireless GameDAC (ChatMix / AUX audio graph).
//! - `headset`: other Arctis / Arctis Nova headsets and GameBuds. Byte
//!   layouts from HeadsetControl `lib/devices/steelseries_*.hpp` and
//!   `lib/devices/protocols/steelseries_protocol.hpp` (github.com/Sapd/HeadsetControl),
//!   cross-checked against Linux-Arctis-Manager `daemon/device-configs/*.yaml`
//!   (github.com/elegos/Linux-Arctis-Manager).
//! - `mouse`: Rival / Aerox / Prime / Sensei / Kana / Kinzu. Byte layouts from
//!   rivalcfg `rivalcfg/devices/*.py`, `rivalcfg/handlers/*.py` and
//!   `rivalcfg/devices/dpi/*.py` (github.com/flozz/rivalcfg).
//! - `keyboard`: Apex. Byte layouts from OpenRGB
//!   `Controllers/SteelSeriesController/SteelSeriesApex*`,
//!   `SteelSeriesOldApexController` and `SteelSeriesDevices.h`
//!   (gitlab.com/CalcProgrammer1/OpenRGB); Apex Pro actuation and rapid tap
//!   from apex-analog `apex_analog.py` (github.com/milescoviello/apex-analog).
//!
//! All are cited as references only; nothing is copied. Setters are
//! volatile. A model's flash "save" (headsets: HeadsetControl "save state" /
//! Linux-Arctis-Manager `save_to_flash`; mice: rivalcfg `save_command`,
//! confirmed by libratbag `driver-steelseries.c` or OpenRGB) is only sent from
//! `set` while the owner-enabled "Save changes to device memory" toggle is on,
//! and only where `docs/onboard-writes/steelseries.md` rates it HIGH; other
//! models list it blocked. Keyboard onboard-profile writes and the Apex Pro
//! flash save are never sent. `nova_pro` follows the same rule: its `06 09`
//! (the save command in both sources) comes after a setter only in save mode,
//! the white `225d` included (same GG base definition).

mod headset;
mod keyboard;
mod models;
mod mouse;
mod nova_pro;

pub use models::MODELS;

use crate::hid::{HidDeviceInfo, HidrawDevice};
use std::time::{Duration, Instant};

const VID: u16 = 0x1038;

/// Zero-pad a report to the length the device expects.
fn pad(cmd: &[u8], len: usize) -> Vec<u8> {
    let mut v = cmd.to_vec();
    v.resize(len.max(cmd.len()), 0);
    v
}

/// Serial when the node has one, else its path (stable while plugged).
fn instance(info: &HidDeviceInfo) -> String {
    if info.uniq.is_empty() {
        info.path.display().to_string()
    } else {
        info.uniq.clone()
    }
}

/// Write `req`, then return the first input report `accept` takes within
/// `timeout`, however many other reports keep arriving. `Ok(None)` = no
/// answer (e.g. a wireless device that is off).
fn request(
    dev: &mut HidrawDevice,
    req: &[u8],
    accept: impl Fn(&[u8]) -> bool,
    timeout: Duration,
) -> anyhow::Result<Option<Vec<u8>>> {
    dev.drain(Duration::ZERO);
    dev.write(req)?;
    wait_for_reply(|buf, left| dev.read_timeout(buf, left), accept, timeout)
}

fn wait_for_reply(
    mut read: impl FnMut(&mut [u8], Duration) -> anyhow::Result<usize>,
    accept: impl Fn(&[u8]) -> bool,
    timeout: Duration,
) -> anyhow::Result<Option<Vec<u8>>> {
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 64];
    loop {
        // `read_timeout` reads before it looks at the time left.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let n = match read(&mut buf, left) {
            Ok(n) => n,
            // `read_timeout` reports only a timeout as a plain message.
            Err(e) if e.is::<std::io::Error>() => return Err(e),
            Err(_) => return Ok(None),
        };
        if accept(&buf[..n]) {
            return Ok(Some(buf[..n].to_vec()));
        }
    }
}

/// `get_setting` as an integer.
fn int(
    settings: &hako_core::catalog::SettingsMap,
    key: hako_core::catalog::SettingKey,
) -> Option<i64> {
    hako_core::config::get_setting(settings, key).and_then(|v| v.as_int())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_reads_are_not_timeouts() {
        let timeout = Duration::from_secs(1);
        let gone = |_: &mut [u8], _| Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        let err = wait_for_reply(gone, |_| true, timeout).unwrap_err();
        assert!(err.is::<std::io::Error>());
        let silent = |_: &mut [u8], _| anyhow::bail!("hid read timeout");
        assert_eq!(wait_for_reply(silent, |_| true, timeout).unwrap(), None);
    }

    #[test]
    fn request_ends_at_its_deadline_under_a_report_flood() {
        // Endless input reports (mouse movement), none of them the reply.
        let mut dev = HidrawDevice::open(std::path::Path::new("/dev/zero")).unwrap();
        let start = Instant::now();
        let got = request(&mut dev, &[0x90], |_| false, Duration::from_millis(50)).unwrap();
        assert_eq!(got, None);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
