<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="branding/logo/hako-logo-dark.svg">
  <img src="branding/logo/hako-logo.svg" alt="hako" height="84">
</picture>

### All your gaming gear in one box.

One native control panel for your keyboard, mouse and headset on Linux.<br>
Lighting, DPI, key bindings, macros, ChatMix and line-in, without a single vendor app.

[![CI](https://github.com/tifuck/Hako/actions/workflows/ci.yml/badge.svg)](https://github.com/tifuck/Hako/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/tifuck/Hako?color=FFC94D&label=release)](https://github.com/tifuck/Hako/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-1E293B)](LICENSE)
![Linux](https://img.shields.io/badge/platform-Linux-FFA726?logo=linux&logoColor=white)
![Rust](https://img.shields.io/badge/built_with-Rust-B7410E?logo=rust)

[**Download**](https://github.com/tifuck/Hako/releases/latest) ·
[Features](#features) ·
[Supported devices](#supported-devices) ·
[Install](#install) ·
[Build from source](#build-from-source)

<br>

<img src="docs/screenshots/hero.png" alt="hako key bindings page for a Razer Huntsman V2 TKL: a drawn keyboard with remapped keys highlighted, the Space key set to hold-repeat in the editor, the action library and six assignments" width="900">

</div>

<br>

**hako** (箱, *HAH-koh*, Japanese for *box*) replaces Razer Synapse, Logitech
G HUB, Corsair iCUE, SteelSeries GG, HyperX NGENUITY and Armoury Crate with one
small background service and one fast, native window. It is built for Linux
from the ground up: no Wine, no web view, no account, no telemetry.

Close the window and nothing stops. Your lighting, remaps, macros and audio
routing keep running in `hakod`, a systemd user service that starts with your
session.

<table>
<tr>
<td width="33%" valign="top">

**🎨 Lighting**<br>
Static, spectrum, wave, reactive, breathing, starlight and more, with speed,
direction, brightness and any colour.

</td>
<td width="33%" valign="top">

**🖱️ Mouse tuning**<br>
DPI with stages, polling rate up to 8000 Hz, angle snapping, lift-off
distance, debounce and live battery.

</td>
<td width="33%" valign="top">

**⌨️ Bindings and macros**<br>
Remap any key or button, turbo, toggle-repeat, record or hand-edit macros,
on any mouse or keyboard.

</td>
</tr>
<tr>
<td valign="top">

**🎧 Headsets**<br>
Battery (including hot-swap spares), sidetone, mic level, EQ, auto-off,
wireless range, voice prompts.

</td>
<td valign="top">

**🎚️ ChatMix and line-in**<br>
Real game and chat outputs driven by the headset's dial, plus line-in
as a mixer input with a gate, EQ and compressor.

</td>
<td valign="top">

**🗂️ Profiles**<br>
Save the state of every device and the mixer layout under one name and switch
from the top bar in one click.

</td>
</tr>
<tr>
<td valign="top">

**🌗 Four themes**<br>
Onyx, Graphite, Synthwave and Daylight. Pip, the mascot, follows the accent
colour.

</td>
<td valign="top">

**🔄 Self-updating**<br>
Checks GitHub releases, verifies the download, then asks before it restarts
into the new version.

</td>
<td valign="top">

**🔒 Safe by default**<br>
Never touches firmware. Writes to a device's own memory stay off until you
allow them for that device.

</td>
</tr>
</table>

---

## Features

### Lighting that survives everything

<img src="docs/screenshots/lighting.png" alt="Lighting page: animated effect tiles, brightness in the card header and colour swatches with a custom picker" width="100%">

- Pick an effect from live preview tiles: **off, static, spectrum, wave,
  reactive, breathing, starlight**, plus ripple, pulse, cycle and rainbow on
  devices that have them.
- Brightness, speed and direction where the effect supports them; colour from
  swatches or a full colour picker.
- Settings are **re-applied on every reconnect**: unplug, resume from suspend,
  switch the receiver, and the lighting comes back as you left it.
- Every control is declared by the device's driver, so you only ever see what
  your hardware can actually do.

### Mice, dialled in

<img src="docs/screenshots/mouse-performance.png" alt="Mouse performance page: 800 DPI with a slider and reference marks, and polling rate options" width="100%">

- **DPI**: type an exact value, drag the number, or use the slider and its
  reference marks; up to five **DPI stages** on mice that cycle through them.
- **Polling rate** from 125 Hz up to 8000 Hz on mice that support it.
- **Angle snapping**, **lift-off distance** and **click debounce** where the
  firmware exposes them.
- Battery and charging state in the sidebar for every wireless device.
- Wireless receivers (Logitech Unifying, Lightspeed and Bolt, Razer HyperSpeed,
  Corsair Slipstream, ASUS Omni) are rescanned in the background, so a mouse
  you pair later just shows up.

### Every key and button, your way

<p>
  <img src="docs/screenshots/mouse-buttons.png" alt="Mouse buttons page showing a diagram of a Logitech PRO 2 with remapped side buttons" width="100%">
</p>

- **Visual editors**: a drawn keyboard in full-size, TKL, 75% and 60% layouts,
  and a mouse diagram. Click a key, or press **Detect** and hit any key or
  button, including ones the drawing doesn't show.
- **Five actions** for any key or button:
  - **Remap**: send another key, mouse button or media key.
  - **Hold repeat** (turbo): repeats while held, every 10 ms to 10 s.
  - **Toggle repeat**: press once to start repeating, again to stop.
  - **Macro**: record live or build step by step (press, release, delay), up
    to 256 steps. Play once, repeat while held, or toggle a loop.
  - **Disable**: the key does nothing.
- Drag an action from the searchable library straight onto a key.
- Applied on your computer through the kernel's input layer, so it works with
  **any USB or Bluetooth mouse or keyboard**, even ones hako has no driver
  for, and nothing is written to the device.

### Headsets with the controls you were promised

<img src="docs/screenshots/chatmix.png" alt="Headset audio page: the ChatMix balance between game and chat, microphone controls and two battery gauges" width="100%">

- **Battery** for the headset, and for the hot-swap spare on the Arctis Nova
  Pro Wireless.
- **Microphone**: volume, sidetone, mute-LED brightness and noise filter,
  depending on the model.
- **Audio**: EQ presets and bands, volume limiter, voice prompts, Bluetooth
  call volume and power-on behaviour.
- **Power** (on the Device tab): auto-off timer and wireless range.
- **ChatMix** creates two real PipeWire outputs, `Hako_Game` and `Hako_Chat`.
  Route games to one and Discord to the other, and the dial on the headset
  balances them.

### Mixer, with line-in and a real processing chain

<img src="docs/screenshots/mixer.png" alt="Mixer page: Line-in, Mic and MG-XU hardware inputs, Game and Chat virtual inputs, and Headset and hako Mic outputs as channel strips with meters, faders, mute, solo and A1/B1 routing; below, the Line-in drawer with its sound card, Line jack and input gain, and a processing chain of equalizer, noise gate and compressor" width="100%">

A VoiceMeeter-style console under **Audio → Mixer**: merge several microphones
into one strip, send line-in or apps to several devices at once, and give
Discord or OBS their own virtual microphones. Every strip has one volume (its
fader), meters, mute, solo, routing buttons and its own drag-to-reorder
processing chain. A **profile** (top bar) saves the whole layout together with
your device settings: apply, update or delete one from the same menu (it never
turns the mixer on or off). Turn off save-to-device mode before applying a
profile to a device: profiles never write onboard memory.

| Stage | Controls |
|---|---|
| **Noise gate** | threshold, reduction, attack, hold, release, and a detector high-pass so hum can't open the gate |
| **Compressor** | threshold, ratio, knee, attack, release, make-up gain |
| **Parametric EQ** | up to 8 bands: peaking, low and high shelf, low and high pass |
| **Clean up** | AI noise removal (DeepFilterNet 3 or the lighter RNNoise, on the CPU), de-esser, limiter |
| **Voice and character** | distortion, pitch shift, auto-tune (key and scale), vocoder, robot, bitcrusher |
| **Space** | reverb, delay, chorus, flanger |

Everything but the gate, compressor and EQ runs in hako's own plugin library
(`libhako_fx.so`), installed with hako: no extra package. The gate and
compressor use LSP plugins.

<p align="center">
  <img src="docs/screenshots/mixer-chain.png" alt="Line-in's processing chain opened up: a five-band equalizer with its response curve and band table, a noise gate and a compressor, each with its transfer curve and threshold, ratio, attack, hold, release and gain sliders" width="720">
</p>

**Line-in** (a console, a second PC or a mixer plugged into your sound card)
is a mixer input: the starting layout adds it next to Game, Chat and the
headset mic. Its **Device** row picks the card's **Jack** (e.g. *Line* rather
than *Rear Mic*) and **Input gain**; hako sets them while the mixer runs and
puts the card's previous input back when it stops. If you used the
headset page's old Line-in switch, the first start of this version turns the
mixer on with line-in already in it.

hako only manages its own nodes. It remembers your default output and puts it
back when it stops, and `hakod --reset-audio` is a one-command kill switch.

### Audio between computers

**Audio → Network** streams audio between two Linux computers running hako on
the same network, both ways. Turn it on on both, press **Pair** on one and
**Accept** on the other (both show the same 6-digit code: check it matches).
Each paired computer then appears in the mixer as an output device
(*hako to Desktop*: route any inputs to it) and an input source (*hako from
Laptop*: route it to any outputs); other apps can use them too. Audio is
uncompressed 48 kHz and encrypted end to end (Noise protocol, keys pinned at
pairing); expect about 20 ms on a wired network with the default buffer.
Network is off until you turn it on; a firewall must allow 47820/udp and
47821/tcp+udp.

### Voice: dictation and Jarvis

**Voice** turns speech into text on your own computer: press a hotkey (default
`Ctrl+Space`), a soft ping plays, speak, and the words are typed into whatever
field has focus, live while you talk. Nothing leaves your machine.

- **Your model, your choice**: every model transcribe.cpp publishes (Whisper,
  Parakeet, Moonshine, Canary, Qwen3-ASR, Voxtral and more, 70+), each with its
  size, parameters, languages and whether it streams. Downloads are pinned to
  a checksum.
- **Hotkeys done properly**: hako reads the keyboard itself, so hold-to-talk
  works on every desktop, X11 or Wayland. Hold, Toggle or Smart (tap to latch,
  hold to talk), any 1 to 4 keys or mouse buttons, optionally hidden from the
  focused app. Voice hotkeys show up on each device's Bindings page too.
- **Text the way you want it**: custom words, filler removal, replacements,
  spoken punctuation, trailing space, auto-submit, type or paste.
- **Jarvis** (optional): say a wake word you pick, then a command in the same
  breath: "Jarvis, open Firefox", "Jarvis, mute my mic", "Jarvis, game mode".
  It reaches everything hako controls (profiles, mixer, ChatMix, lighting,
  DPI, battery), apps, media keys, timers and commands you define. The wake
  word is checked twice (a keyword spotter, then your speech model) before
  anything runs. Fullscreen detection is not supported. If you previously
  selected fullscreen pause, clear that preference on the Voice page, then
  explicitly enable wake listening again.

Voice is off until you turn it on; models download only when you ask.
`hako voice toggle` (or `start` / `stop` / `cancel`) controls it from desktop
shortcuts and scripts.

### A top bar for GNOME

**Desktop → Top bar** puts system readings around the GNOME clock. Click the
readings for five minutes of history, network speed and disk use. The clock
still opens the calendar. Requires GNOME Shell 48 to 50. The first time you
turn it on, you may need to log out and back in once.

- **Style** previews your choices with sample data. Pair any bar with any
  dropdown: Island (dials), Meters (levels), Ticker (labelled table), Pillars
  (tiles), Pulse (live traces) or Segments (LED strips). **Match bar** keeps
  them together. Choose the clock position and one of nine themes, or select
  **Custom** to start from a preset and edit surfaces, borders and typography
  colours. **All themes** lets you try presets without losing your custom one.
- **Fine tune** adjusts corners, gaps, padding, border width, number size and
  font, chart fills and secondary details. **Reset sizes** restores each
  layout’s proportions. Styling is scoped to hako, not arbitrary Shell CSS.
- **Readings** puts CPU, RAM, GPU, disk, network or AI usage in the bar.
  The dropdown still shows every available reading. Click a colour to pick a
  swatch or enter `#rrggbb`. Reading colours stay across themes. Optional
  Claude, Grok and ChatGPT usage comes from the `claude`, `grok` and `codex`
  CLIs with the logins already on this computer.
- **Alerts** tints percentages at the warning and critical levels. Use shared
  thresholds, set a custom pair or turn tinting off for an individual reading.
  **Test level** affects the preview only. These are visual cues, not desktop
  notifications.

If another enabled extension may also move the clock, hako lists it by name
and ID before enabling the top bar. Leave hako off to keep your current setup,
or choose **Disable…** and confirm each extension. Nothing is uninstalled.
If you made changes in GNOME Extensions, select **Check again**. Detection is
best-effort: a custom extension may not advertise that it moves the clock.

### Make it yours

<img src="docs/screenshots/themes.png" alt="The same page in the Onyx, Graphite, Synthwave and Daylight themes" width="100%">

Four hand-tuned themes: **Onyx** (near-black), **Graphite**, **Synthwave** and
**Daylight**. Switch from Settings; the change is instant.

### Built to be trusted

- **Firmware is never written.** Ordinary settings are volatile and re-applied
  by the daemon.
- **Device memory is opt-in per device.** A setting that would be stored on
  the device itself (onboard DPI, saved lighting) stays locked until you
  confirm *Allow saving to device memory* for that device. Writes hako isn't
  confident about are shown, but blocked with the reason.
- **No root service.** The daemon runs as you. udev gives your login seat
  access to the supported devices, and read access to keyboards and mice for
  hotkeys and key bindings (the active local session only, never a group:
  like X11, any program you run can then read key presses).
- **Private by design.** The network requests hako makes are the update
  check (you can switch it off) and the speech models you choose to download.
  Voice runs entirely on your hardware; the microphone is open only while you
  dictate, or while Jarvis listens if you turn that on.

---

## Supported devices

**577 models from 13 brands**, plus any mouse or keyboard for remaps and
macros.

| Brand | Mice | Keyboards | Headsets | Receivers |
|---|:-:|:-:|:-:|:-:|
| Razer | 73 | 40 | 7 | |
| Corsair | 43 | 40 | 16 | |
| SteelSeries | 39 | 15 | 35 | |
| Logitech | 19 | 16 | 22 | 24 |
| ASUS ROG / TUF | 43 | 34 | 3 | |
| HyperX | 12 | 13 | 12 | |
| ROCCAT / Turtle Beach | 10 | 15 | 2 | |
| Cooler Master | 5 | 12 | | |
| Redragon | 12 | | | |
| Glorious | 7 | | | |
| Sony INZONE / PULSE | | | 4 | |
| Audeze | | | 2 | |
| MSI | 1 | 1 | | |

The full list with USB IDs and status is in
**[docs/DEVICES.md](docs/DEVICES.md)**.

hako also recognises devices that aren't in the list:

- **Logitech HID++** mice and keyboards are detected from their protocol.
- **QMK / VIA** keyboards get lighting control over raw HID.
- **Any other USB or Bluetooth mouse or keyboard** gets key bindings, macros
  and its kernel-reported battery.

> [!IMPORTANT]
> Three devices are verified on real hardware: **Razer Huntsman V2 TKL**,
> **Logitech PRO 2 LIGHTSPEED** and **SteelSeries Arctis Nova Pro Wireless**
> (every screenshot above is one of them). Everything else is built from
> public protocol documentation and is untested. Tried yours?
> [Open an issue](https://github.com/tifuck/Hako/issues) and say what worked;
> it is the fastest way a device moves to *verified*.

---

## Install

### Ubuntu, Debian, Pop!_OS, Mint (`.deb`, recommended)

Download `hako_<version>_amd64.deb` from the
[latest release](https://github.com/tifuck/Hako/releases/latest), then
double-click it, or:

```bash
sudo apt install ./hako_*_amd64.deb
```

That's it: launch **hako** from your app menu. The package installs the app,
the device permissions (udev rules) and the background service, and starts the
service for you. It works on Ubuntu 22.04 and newer and Debian 12 and newer.

Remove it with `sudo apt remove hako`. Your settings in `~/.config/hako` are
kept.

### Arch, Manjaro, EndeavourOS (`PKGBUILD`)

`packaging/arch/PKGBUILD` (in this repo) repackages the release tarball:

```bash
cd packaging/arch && makepkg -si
```

Same result as the `.deb`: app, udev rules and the service, started for you.
pacman updates it (bump `pkgver` and run `updpkgsums`), not the in-app updater.
Remove it with `sudo pacman -R hako-bin`.

### Any other distribution (tarball)

Prebuilt for **x86_64 Linux** with glibc 2.35 or later (Fedora, Arch,
openSUSE, ...). Installs for your user only.

1. Download `hako-<version>-x86_64-linux.tar.gz` and `SHA256SUMS` from the
   [latest release](https://github.com/tifuck/Hako/releases/latest).
2. Verify, unpack and install:

   ```bash
   sha256sum -c --ignore-missing SHA256SUMS
   tar -xzf hako-*-x86_64-linux.tar.gz
   cd hako-*-x86_64-linux
   ./scripts/install-user.sh
   ```

3. Launch **hako** from your app menu, or run `hako`.

The installer puts `hakod` and `hako` in `~/.local/bin` (and the mixer's
effects library in `~/.local/lib/hako`), adds the systemd user
service, desktop entry and icon, installs the udev rules (it asks for `sudo`
once), and starts the daemon. Nothing else on the system is touched.

<details>
<summary><b>Verify where a release was built</b></summary>

Every `.deb` and tarball carries a GitHub build provenance attestation:

```bash
gh attestation verify hako_*_amd64.deb --repo tifuck/Hako
```

</details>

### Requirements

| | Needed for |
|---|---|
| Linux with **systemd** (user session) and **udev** | everything |
| **PipeWire** (with `pw-loopback` and the `pipewire` binary) and **WirePlumber** | ChatMix and the mixer (line-in) |
| `amixer` (alsa-utils) | line-in input jack and capture level |
| [LSP plugins](https://lsp-plug.in/) (LADSPA), optional | the mixer's gate and compressor (every other stage is built in) |
| `curl`, `ssh-keygen` (openssh-client) | update checks and release signature check |

The `.deb` pulls these in for you. For the tarball on Ubuntu or Debian:

```bash
sudo apt install pipewire-bin wireplumber alsa-utils curl openssh-client lsp-plugins-ladspa
```

### Updates

Release builds look for a new version a minute after the window opens, then
every 6 hours. When one is out, a card offers **Restart and update**. hako
downloads the release, checks it against `SHA256SUMS`, installs it, restarts
the daemon and reopens. A `.deb` install updates through apt, so your desktop
asks for your password; a tarball install only asks when device permissions
change. Turn checks off, or check now, under **Settings → Updates**.

### Uninstall

`.deb`: `sudo apt remove hako`. Tarball install:

```bash
systemctl --user disable --now hakod
hakod --reset-audio 2>/dev/null; rm -rf ~/.local/bin/hako ~/.local/bin/hakod ~/.local/lib/hako \
  ~/.config/systemd/user/hakod.service ~/.local/share/applications/hako.desktop \
  ~/.local/share/icons/hicolor/256x256/apps/hako.png
sudo rm -f /etc/udev/rules.d/70-hako.rules && sudo udevadm control --reload-rules
rm -rf ~/.config/hako   # optional: your settings, profiles and bindings
```

---

## Build from source

Builds on any architecture Rust supports. Source builds never check for
updates; update with `git pull` and the install script.

```bash
# Ubuntu / Debian build dependencies
sudo apt install build-essential pkg-config libxkbcommon-dev libwayland-dev \
  libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev
curl --proto '=https' -sSf https://sh.rustup.rs | sh   # if you have no Rust yet

git clone https://github.com/tifuck/Hako.git && cd Hako
./scripts/install-user.sh          # builds in release mode, then installs
```

Just the binaries:

```bash
cargo build --release --workspace  # target/release/hakod, hako and libhako_fx.so
```

Run the same checks as CI before sending a pull request:

```bash
scripts/check-public.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

---

## Usage

```bash
hako                        # the control panel (needs the daemon)
systemctl --user status hakod
journalctl --user -u hakod -f

hakod --diagnose            # every HID device and which driver handles it
hakod --list-devices        # the supported-device list
hakod --udev-rules          # udev rules for every supported device
hakod --reset-audio         # remove hako's audio nodes, restore the default output
hakod --latency-test        # latency the processing chain adds (software only, silent)
hakod --log-level debug     # run in the foreground with verbose logs

hako voice toggle           # start / stop dictation (also start, stop, cancel; --alt)
```

Settings live in `~/.config/hako/`: `config.toml`, `devices/` (last settings
per device), `mixer.toml` (the live mixer layout), `profiles/` (device
settings and, if saved with the mixer on, its layout), `remaps/`, `hotkeys.toml`
(app hotkeys) and `voice.toml` (dictation and Jarvis). All plain TOML, written
atomically. Speech models and dictation history live in `~/.local/share/hako/`.

### Troubleshooting

<details>
<summary><b>"Permission denied" on a device</b></summary>

The udev rules give the logged-in user (a `uaccess` seat ACL, no group)
access to supported devices. Reinstall them and replug:

```bash
./scripts/fix-hidraw-perms.sh
systemctl --user restart hakod
```

Device nodes should look like `crw-rw----+ root root`; `getfacl` on one lists
your user.

</details>

<details>
<summary><b>A device shows up but doesn't respond</b></summary>

Only one program can drive a device at a time. Stop any of these for devices
hako manages: `openrazer-daemon`, `ratbagd` (Piper), Solaar, `ckb-next`,
OpenRGB, HeadsetControl. Then run `hakod --diagnose` and include its output in
an issue.

</details>

<details>
<summary><b>Remaps don't work on a mouse or keyboard without a driver</b></summary>

Devices hako has no driver for aren't in the generated udev rules, so the
daemon needs read access to their `/dev/input/event*` node, for example by
adding yourself to the `input` group. The bindings page shows the exact error.

</details>

<details>
<summary><b>Audio is stuck after a crash</b></summary>

```bash
hakod --reset-audio
```

</details>

<details>
<summary><b>Line-in or the mixer feels laggy</b></summary>

`hakod --latency-test [--path chain|mixer] [--latency low|balanced|safe] [--seconds N]`
runs the default processing chain (or a mixer strip with it) on private test
nodes (nothing reaches a device) and prints the latency it adds over a direct
link; it exits 1 if that is over one quantum or a link is async. Include its
output in an issue.

</details>

---

## How it works

```mermaid
flowchart LR
  UI["<b>hako</b><br/>egui window"] -- "JSON over a Unix socket<br/>$XDG_RUNTIME_DIR/hakod.sock" --> D
  subgraph D["<b>hakod</b> (systemd user service)"]
    W["one worker thread<br/>per device"]
    R["remaps and macros"]
    A["audio graph"]
  end
  W -- hidraw / usbfs --> HW["keyboard · mouse · headset"]
  R -- "evdev → uinput" --> IN["input devices"]
  A -- "PipeWire / ALSA" --> PW["Hako_Game · Hako_Chat · line-in"]
  D -- atomic TOML --> CFG["~/.config/hako"]
```

- **The window is disposable.** `hako` never opens a device or touches audio.
  It sends requests, and the daemon checks every value against what the
  driver declared before writing it.
- **One driver folder per brand** in `daemon/src/drivers/<vendor>/`. Adding a
  model on a known protocol is usually a single table entry.
- Shared crates in `libs/`: `core` (types and IPC), `ui` (panels and themes),
  `audio` (PipeWire routing).

## Contributing

New devices, hardware test reports and fixes are all welcome.
[CONTRIBUTING.md](CONTRIBUTING.md) covers the checks, how to add a device, and
the rules for anything that writes to device memory.

## License and credits

MIT, see [LICENSE](LICENSE). Device protocols are reimplemented from public
reverse-engineering work; [NOTICE](NOTICE) credits every project consulted,
and no code from them is included.

hako is an independent project, not affiliated with or endorsed by Razer,
Logitech, SteelSeries, Corsair, HyperX, ASUS, Sony or any other manufacturer.
Product names are trademarks of their owners.

<div align="center">
<br>
<img src="branding/out/pip-headset.svg" alt="Pip the penguin wearing a gaming headset" width="120">
<br>
<sub>Pip says hi.</sub>
</div>
