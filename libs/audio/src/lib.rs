//! PipeWire ChatMix and the mixer on a native control plane (no PulseAudio,
//! `pw-link`, `pw-cli` or `wpctl`).
//!
//! The `engine` module keeps one PipeWire connection on its own thread with a registry
//! cache; node lookups, links, volumes, DSP parameters and the default sink go
//! through it. Audio itself runs in child processes for crash isolation:
//! `pw-loopback` (the ChatMix sinks) and `pipewire -c` (the mixer's
//! filter-chains). A capture card's input selection and level use `amixer`.

mod engine;
pub mod mixer;

use anyhow::{anyhow, bail, Context, Result};
use engine::{engine, Direction};
use hako_core::{
    get_setting,
    ipc::{AuxEffectChain, AuxEffectKind, EqBandKind},
    load_device_settings,
    protocol::is_new_error,
    AuxConfig, ConfigPaths, SettingKey,
};
use regex::Regex;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};
use tracing::{info, warn};

pub mod latency;
pub mod meters;
pub mod net;
pub mod stt;

pub const CHATMIX_GAME: &str = "Hako_Game";
pub const CHATMIX_CHAT: &str = "Hako_Chat";

/// `node.latency` in samples until `set_latency` (the "balanced" setting).
const DEFAULT_LATENCY: u32 = 256;
const LSP_LADSPA: &str = "lsp-plugins-ladspa.so";
/// hako's own LADSPA library (`libs/fx`), installed next to `hakod`.
const FX_LADSPA: &str = "libhako_fx.so";
/// Searched after `$LADSPA_PATH`.
const LADSPA_DIRS: [&str; 4] = [
    "/usr/lib/ladspa",
    "/usr/lib64/ladspa",
    "/usr/lib/x86_64-linux-gnu/ladspa",
    "/usr/local/lib/ladspa",
];
/// How long a spawned node may take to show its ports.
const NODE_WAIT: Duration = Duration::from_secs(4);
/// How long a killed child may take to exit.
const STOP_WAIT: Duration = Duration::from_secs(2);
/// LSP's UI default. Unset, PipeWire falls back to the LADSPA minimum (0 ms),
/// which makes the gate/compressor detector follow raw peaks and chatter.
const SIDECHAIN_REACTIVITY_MS: f32 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefaultOwner {
    ChatMix,
}

/// Sinks are tracked by node name: PipeWire ids go stale (and get reused)
/// when a node is recreated.
#[derive(Debug, Default)]
struct DefaultState {
    session_original: Option<String>,
    claims: Vec<(DefaultOwner, String)>,
    /// A release whose restore failed: (hako's sink, where the default
    /// goes, next try), retried by `retry_restore` until done or claimed again.
    pending: Option<(String, Restore, Instant)>,
}

/// How long a failed default-output claim or restore waits before it is
/// tried again.
const RESTORE_RETRY: Duration = Duration::from_secs(10);

impl DefaultState {
    /// An original a failed restore left is still the one to go back to.
    /// hako's own sink never is (a crash leaves it the configured default,
    /// so WirePlumber makes it the default again once it is back).
    fn claim(&mut self, owner: DefaultOwner, sink: String, session_default: Option<String>) {
        if self.claims.is_empty() && self.session_original.is_none() {
            self.session_original =
                session_default.filter(|s| *s != sink && !mixer::is_hako_node(s));
        }
        self.claims.retain(|(held, _)| *held != owner);
        self.claims.push((owner, sink));
        self.pending = None;
    }

    /// `None` when `owner` did not hold the default; else the sink to make
    /// the default now that it let go, if known. The session's original is
    /// kept until `restored` (a failed restore can be retried).
    fn release(&mut self, owner: DefaultOwner) -> Option<Option<String>> {
        let was_current = self.claims.last().is_some_and(|(held, _)| *held == owner);
        self.claims.retain(|(held, _)| *held != owner);
        if !was_current {
            return None;
        }
        Some(
            self.claims
                .last()
                .map(|(_, sink)| sink.clone())
                .or_else(|| self.session_original.clone()),
        )
    }

    /// What `release` returned is the default (or the user's pick stands).
    fn restored(&mut self) {
        if self.claims.is_empty() {
            self.session_original = None;
        }
    }

    /// The sink hako made the default, if any.
    fn held(&self) -> Option<&str> {
        self.claims.last().map(|(_, sink)| sink.as_str())
    }

    fn restore(&mut self) -> Option<String> {
        self.claims.clear();
        self.pending = None;
        self.session_original.take()
    }
}

#[derive(Debug, Default)]
struct ChatMixState {
    game: Option<Child>,
    chat: Option<Child>,
    /// The headset sink both loopbacks play into.
    sink: Option<String>,
    /// Last volumes written, so repeated dial reports cost nothing.
    volumes: Option<(f32, f32)>,
}

impl ChatMixState {
    fn active(&self) -> bool {
        self.game.is_some() && self.chat.is_some()
    }
}

#[derive(Debug)]
struct AudioState {
    chatmix: ChatMixState,
    defaults: DefaultState,
    /// Last ChatMix failure.
    chatmix_error: Option<String>,
    /// The error above as last handed to `on_error` or returned to a caller.
    chatmix_reported: Option<String>,
    /// ChatMix takes the default sink when it comes up.
    chatmix_set_default: bool,
    /// Set by `reset_all` (the kill-switch): ChatMix stays down until
    /// `resume_chatmix`.
    chatmix_suppressed: bool,
    /// `node.latency` of hako's nodes, in samples at 48 kHz.
    latency: u32,
    /// The mixer owns ChatMix (`hand_over`): the loopbacks are not built
    /// while set; the ChatMix dial goes to the mixer.
    handed_over: bool,
    /// ChatMix's sink when the mixer took over, to bring it back on that sink.
    parked_sink: Option<String>,
    /// The last ChatMix dial position (game, chat), 0..1.
    dial: Option<(f32, f32)>,
    /// The mixer runs a `Hako_Game` sink (the default-sink preference's target).
    mixer_game: bool,
    /// ChatMix's default-sink claim failed: when it is tried again
    /// (`retry_claim`), while it is still wanted.
    claim_retry: Option<Instant>,
}

/// What status reads see: refreshed each time the audio lock is released,
/// so `GetState` never waits on audio work in progress.
#[derive(Debug, Clone, Default)]
struct Status {
    chatmix_active: bool,
    chatmix_error: Option<String>,
}

impl Status {
    fn of(state: &mut AudioState) -> Self {
        reap_exited(&mut state.chatmix.game);
        reap_exited(&mut state.chatmix.chat);
        Self {
            chatmix_active: state.chatmix.active(),
            chatmix_error: state.chatmix_error.clone(),
        }
    }
}

/// The audio lock; publishes a fresh `Status` when released.
struct StateGuard<'a> {
    state: MutexGuard<'a, AudioState>,
    status: &'a Mutex<Status>,
}

impl Deref for StateGuard<'_> {
    type Target = AudioState;
    fn deref(&self) -> &AudioState {
        &self.state
    }
}

impl DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut AudioState {
        &mut self.state
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = Status::of(&mut self.state);
    }
}

type ErrorHook = Box<dyn Fn(String) + Send + Sync>;
type DialHook = Box<dyn Fn(f32, f32) + Send + Sync>;

pub struct AudioService {
    state: Mutex<AudioState>,
    status: Mutex<Status>,
    on_error: OnceLock<ErrorHook>,
    on_dial: OnceLock<DialHook>,
}

impl AudioService {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(AudioState {
                chatmix: ChatMixState::default(),
                defaults: DefaultState::default(),
                chatmix_error: None,
                chatmix_reported: None,
                chatmix_set_default: true,
                chatmix_suppressed: false,
                latency: DEFAULT_LATENCY,
                handed_over: false,
                parked_sink: None,
                dial: None,
                mixer_game: false,
                claim_retry: None,
            }),
            status: Mutex::new(Status::default()),
            on_error: OnceLock::new(),
            on_dial: OnceLock::new(),
        }
    }

    /// Called with each ChatMix dial position (game, chat) while the mixer
    /// owns ChatMix (under the audio lock: it must not block). Set once.
    pub fn on_dial(&self, hook: impl Fn(f32, f32) + Send + Sync + 'static) {
        let _ = self.on_dial.set(Box::new(hook));
    }

    /// The last ChatMix dial position (game, chat); centred until reported.
    pub fn chatmix_dial(&self) -> (f32, f32) {
        self.state().dial.unwrap_or((1.0, 1.0))
    }

    /// The headset sink ChatMix plays into (or did, before the mixer took over).
    pub fn chatmix_sink(&self) -> Option<String> {
        let state = self.state();
        state.chatmix.sink.clone().or(state.parked_sink.clone())
    }

    /// The mixer takes ChatMix over (`on`) or gives it back. Taking over
    /// stops the ChatMix loopbacks; the default-sink claim stays, so the
    /// mixer's `Hako_Game` picks up where they left off. Giving back
    /// rebuilds them as they were; if they don't come back, the claim goes
    /// (the mixer's `Hako_Game` is gone).
    pub fn hand_over(&self, on: bool) -> Result<()> {
        let mut state = self.state();
        if state.handed_over == on {
            return Ok(());
        }
        state.handed_over = on;
        if on {
            state.parked_sink = state.chatmix.sink.clone();
            cleanup_chatmix_children(&mut state.chatmix);
            info!("ChatMix handed over to the mixer");
            seen(&mut state);
            return Ok(());
        }
        state.mixer_game = false;
        let mut result = Ok(());
        if let Some(sink) = state.parked_sink.take() {
            if !state.chatmix_suppressed && !state.chatmix.active() {
                let chatmix = start_chatmix_locked(&mut state, &sink);
                record_result(&mut state.chatmix_error, &chatmix);
                result = chatmix;
            }
        }
        if !state.chatmix.active() {
            let released = release_default(&mut state.defaults, DefaultOwner::ChatMix);
            match released {
                Err(e) if result.is_ok() => {
                    result = Err(e);
                    record_result(&mut state.chatmix_error, &result);
                }
                Err(e) => warn!("giving the default output back: {e:#}"),
                Ok(()) => {}
            }
        }
        info!("ChatMix back from the mixer");
        seen(&mut state);
        result
    }

    /// While the mixer owns ChatMix: whether it runs a `Hako_Game` sink. With
    /// the default-sink preference on, that sink is claimed like ChatMix's.
    pub fn mixer_default(&self, game: bool) -> Result<()> {
        let mut state = self.state();
        if !state.handed_over {
            return Ok(());
        }
        state.mixer_game = game;
        let held = state.defaults.held() == Some(CHATMIX_GAME);
        let result = if game && state.chatmix_set_default && !held {
            claim_chatmix_default(&mut state)
        } else if !game && held {
            release_default(&mut state.defaults, DefaultOwner::ChatMix)
        } else {
            Ok(())
        };
        record_result(&mut state.chatmix_error, &result);
        seen(&mut state);
        result
    }

    /// Called (under the audio lock: it must not block) with each new ChatMix
    /// failure of background work (retries, the ChatMix dial).
    /// Failures of calls whose caller gets the error are not passed. Set once.
    pub fn on_error(&self, hook: impl Fn(String) + Send + Sync + 'static) {
        let _ = self.on_error.set(Box::new(hook));
    }

    /// After background work: hand a new error to `on_error`.
    fn report(&self, s: &mut AudioState) {
        if is_new_error(&mut s.chatmix_reported, s.chatmix_error.as_deref()) {
            if let (Some(hook), Some(e)) = (self.on_error.get(), &s.chatmix_error) {
                hook(format!("ChatMix: {e}"));
            }
        }
    }

    fn state(&self) -> StateGuard<'_> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| self.recovered(poisoned));
        let mut guard = StateGuard {
            state,
            status: &self.status,
        };
        retry_restore(&mut guard.defaults);
        guard
    }

    /// The state a panic left behind, used as it is; said once.
    fn recovered<'a>(
        &'a self,
        poisoned: PoisonError<MutexGuard<'a, AudioState>>,
    ) -> MutexGuard<'a, AudioState> {
        let mut state = poisoned.into_inner();
        state.chatmix_error = Some("audio state mutex was poisoned; recovered state".into());
        self.state.clear_poison();
        state
    }

    /// The last published status, refreshed first when no audio work runs
    /// (a child may have exited since), after the due retries.
    fn status(&self) -> Status {
        let state = match self.state.try_lock() {
            Ok(state) => Some(state),
            Err(TryLockError::Poisoned(poisoned)) => Some(self.recovered(poisoned)),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(state) = state {
            let mut state = StateGuard {
                state,
                status: &self.status,
            };
            retry_restore(&mut state.defaults);
            retry_claim(&mut state);
            self.report(&mut state);
        }
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn chatmix_active(&self) -> bool {
        self.status().chatmix_active
    }

    pub fn last_error(&self) -> Option<String> {
        self.status().chatmix_error
    }

    pub fn healthy(&self) -> bool {
        self.status().chatmix_error.is_none()
    }

    /// `node.latency` (samples at 48 kHz) of the ChatMix loopbacks. A change
    /// rebuilds them while up (a brief dropout).
    pub fn set_latency(&self, samples: u32) -> Result<()> {
        let mut state = self.state();
        if state.latency == samples {
            return Ok(());
        }
        state.latency = samples;
        // Built with the new latency when the mixer gives them back.
        if state.handed_over {
            return Ok(());
        }
        let mut result = Ok(());
        if state.chatmix.active() {
            result = restart_chatmix_locked(&mut state);
            record_result(&mut state.chatmix_error, &result);
        }
        seen(&mut state);
        result
    }

    /// Bring ChatMix up on the headset's playback sink: the first node name
    /// matching `sink_regexes`, tried in order (most specific first), unless
    /// the kill-switch suppressed it. Already up (for any headset): no-op.
    pub fn ensure_chatmix(&self, sink_regexes: &[&str]) -> Result<()> {
        let mut state = self.state();
        if state.chatmix.active() || state.chatmix_suppressed || state.handed_over {
            return Ok(());
        }

        let result = ensure_chatmix_locked(&mut state, sink_regexes);
        record_result(&mut state.chatmix_error, &result);
        self.report(&mut state);
        result
    }

    /// Allow ChatMix again after `reset_all` (the headset (re)connected).
    pub fn resume_chatmix(&self) {
        self.state().chatmix_suppressed = false;
    }

    /// Whether ChatMix owns the default sink; applied live when it is up.
    pub fn set_chatmix_default(&self, on: bool) -> Result<()> {
        let mut state = self.state();
        if state.chatmix_set_default == on && state.claim_retry.is_none() {
            return Ok(());
        }
        state.chatmix_set_default = on;
        // A claim can outlive the loopbacks (they exited, a restart failed).
        let idle = !state.chatmix.active() && !state.mixer_game;
        if idle && (on || state.defaults.held().is_none()) {
            return Ok(());
        }
        let result = if on {
            claim_chatmix_default(&mut state)
        } else {
            release_default(&mut state.defaults, DefaultOwner::ChatMix)
        };
        record_result(&mut state.chatmix_error, &result);
        seen(&mut state);
        result
    }

    pub fn set_chatmix_volumes(&self, game: f32, chat: f32) -> Result<()> {
        let mut state = self.state();
        // NaN survives `clamp` and would defeat the unchanged-volume check.
        let dial = |v: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let (game, chat) = (dial(game), dial(chat));
        state.dial = Some((game, chat));
        if state.handed_over {
            if let Some(hook) = self.on_dial.get() {
                hook(game, chat);
            }
            return Ok(());
        }
        if !state.chatmix.active() || state.chatmix.volumes == Some((game, chat)) {
            return Ok(());
        }
        let result = set_chatmix_volumes_now(game, chat);
        state.chatmix.volumes = result.is_ok().then_some((game, chat));
        // A failed default-sink claim stays the error until a retry lands.
        if result.is_err() || state.claim_retry.is_none() {
            record_result(&mut state.chatmix_error, &result);
        }
        self.report(&mut state);
        result
    }

    pub fn destroy_chatmix(&self) -> Result<()> {
        let mut state = self.state();
        let result = destroy_chatmix_locked(&mut state);
        record_result(&mut state.chatmix_error, &result);
        seen(&mut state);
        result
    }

    /// Kill-switch: tear down ChatMix, restore the default sink, and keep
    /// ChatMix down until `resume_chatmix`.
    pub fn reset_all(&self) -> Result<()> {
        let mut state = self.state();
        state.chatmix_suppressed = true;
        state.mixer_game = false;
        let mut chatmix = destroy_chatmix_locked(&mut state);
        kill_orphans_locked(&state);
        // Without an original of its own (a crashed hakod's, or `hakod
        // --reset-audio` with none running), the persisted one.
        let original = state.defaults.restore();
        let target = restore_target(
            original.clone(),
            configured_default().as_deref(),
            load_original(),
        );
        match target.map(|target| restore_default_sink(&target)) {
            Some(Err(e)) => {
                state.defaults.session_original = original;
                chatmix = chatmix.and(Err(e));
            }
            _ => persist_original(None),
        }
        record_result(&mut state.chatmix_error, &chatmix);
        seen(&mut state);
        chatmix
    }

    /// Kill ChatMix / mixer processes a crashed hakod left behind (they
    /// match by name, so this also hits another running hakod's), and an
    /// older version's line-in DSP. No-op while this instance owns any.
    /// Startup and the kill-switch only.
    pub fn kill_orphans(&self) {
        kill_orphans_locked(&self.state());
    }

    /// Versions before the native engine made line-in links with `pw-link`,
    /// which outlive their creator: remove capture -> sink links matching the
    /// `[aux]` config. No-op unless a device file has that line-in on (links
    /// the user made are left alone), or when either node is absent.
    pub fn remove_orphan_aux_links(&self, cfg: &AuxConfig) -> Result<()> {
        if !ConfigPaths::xdg().is_ok_and(|paths| legacy_line_in_on(&paths)) {
            return Ok(());
        }
        let (Ok((capture, mono)), Ok(sink)) = (
            find_source_node(&cfg.capture_name_regex),
            find_sink_node_name(&cfg.sink_name_regex),
        ) else {
            return Ok(());
        };
        let engine = engine()?;
        let orphans: Vec<u32> = engine.with_graph(|graph| {
            capture_links(&capture, mono, &sink)
                .iter()
                .filter_map(|(output, input)| {
                    let (_, output) = graph_port(graph, output, Direction::Out)?;
                    let (_, input) = graph_port(graph, input, Direction::In)?;
                    Some(graph.links_between(output, input))
                })
                .flatten()
                .collect()
        });
        for id in orphans {
            engine.destroy(id)?;
        }
        Ok(())
    }
}

impl Default for AudioService {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioService {
    fn drop(&mut self) {
        let state = self
            .state
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Only what this instance owns; process-wide sweeps are `kill_orphans`.
        let _ = destroy_chatmix_locked(state);
        if let Some(original) = state.defaults.restore() {
            if restore_default_sink(&Restore::To(original)).is_ok() {
                persist_original(None);
            }
        }
    }
}

/// A device file has the pre-mixer line-in on (`aux_enabled`): only then
/// can a version before the native engine have linked it.
fn legacy_line_in_on(paths: &ConfigPaths) -> bool {
    let files = std::fs::read_dir(&paths.devices_dir)
        .into_iter()
        .flatten()
        .flatten();
    files
        .filter_map(|file| {
            let name = file.file_name();
            let (vid, pid) = name.to_str()?.strip_suffix(".toml")?.split_once('_')?;
            Some((
                u16::from_str_radix(vid, 16).ok()?,
                u16::from_str_radix(pid, 16).ok()?,
            ))
        })
        .any(|(vid, pid)| {
            load_device_settings(paths, vid, pid).is_ok_and(|settings| {
                get_setting(&settings, SettingKey::AuxEnabled).and_then(|v| v.as_bool())
                    == Some(true)
            })
        })
}

fn kill_orphans_locked(state: &AudioState) {
    if state.chatmix.game.is_none() && state.chatmix.chat.is_none() {
        kill_loopback_orphan(CHATMIX_GAME);
        kill_loopback_orphan(CHATMIX_CHAT);
        kill_aux_dsp_orphan();
        // The caller tore its own mixer down first (startup: none yet).
        mixer::kill_orphans();
    }
}

fn record_result(slot: &mut Option<String>, result: &Result<()>) {
    *slot = result.as_ref().err().map(|error| format!("{error:#}"));
}

/// After a call whose caller gets the error: nothing left to report.
fn seen(state: &mut AudioState) {
    state.chatmix_reported = state.chatmix_error.clone();
}

fn ensure_chatmix_locked(state: &mut AudioState, sink_regexes: &[&str]) -> Result<()> {
    let mut errors = Vec::new();
    for pattern in sink_regexes {
        match find_sink_node_name(pattern) {
            Ok(sink) => return start_chatmix_locked(state, &sink),
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    if errors.is_empty() {
        bail!("no ChatMix sink pattern given");
    }
    bail!("{}", errors.join("; "))
}

/// The loopbacks into `sink` at the last dial position, then the
/// default-sink claim if wanted. Failed volumes take the loopbacks down
/// again (ChatMix is retried while not up); a failed claim is only an
/// error (ChatMix works without it).
fn start_chatmix_locked(state: &mut AudioState, sink: &str) -> Result<()> {
    spawn_chatmix(state, sink)?;
    if let Err(error) = apply_dial(state) {
        cleanup_chatmix_children(&mut state.chatmix);
        return Err(error);
    }
    info!("ChatMix sinks ready -> {sink}");
    if state.chatmix_set_default {
        claim_chatmix_default(state).context("ChatMix default output")?;
    }
    Ok(())
}

/// `claim_default` for ChatMix's `Hako_Game`; a failed claim is tried again
/// (`retry_claim`) while it is wanted.
fn claim_chatmix_default(state: &mut AudioState) -> Result<()> {
    let claimed = claim_default(&mut state.defaults, DefaultOwner::ChatMix, CHATMIX_GAME);
    state.claim_retry = claimed.is_err().then(|| Instant::now() + RESTORE_RETRY);
    claimed
}

/// Try again a ChatMix default-sink claim that failed, while ChatMix (or the
/// mixer's `Hako_Game`) is up and the preference still wants it.
fn retry_claim(state: &mut AudioState) {
    let Some(at) = state.claim_retry else {
        return;
    };
    if Instant::now() < at {
        return;
    }
    let up = if state.handed_over {
        state.mixer_game
    } else {
        state.chatmix.active()
    };
    if !(up && state.chatmix_set_default) {
        state.claim_retry = None;
        return;
    }
    let claimed = claim_chatmix_default(state).context("ChatMix default output");
    record_result(&mut state.chatmix_error, &claimed);
}

/// Fresh loopbacks play at unity: give them the dial's volumes, if reported.
fn apply_dial(state: &mut AudioState) -> Result<()> {
    if let Some((game, chat)) = state.dial {
        set_chatmix_volumes_now(game, chat).context("ChatMix volumes")?;
        state.chatmix.volumes = Some((game, chat));
    }
    Ok(())
}

/// Both loopbacks into `sink`, up once their nodes show their ports.
fn spawn_chatmix(state: &mut AudioState, sink: &str) -> Result<()> {
    cleanup_chatmix_children(&mut state.chatmix);
    let mut game = spawn_loopback(CHATMIX_GAME, "hako Game", sink, state.latency)?;
    let mut chat = match spawn_loopback(CHATMIX_CHAT, "hako Chat", sink, state.latency) {
        Ok(child) => child,
        Err(error) => {
            let _ = stop_or_reap(game);
            return Err(error);
        }
    };
    if let Err(error) = wait_for_chatmix_nodes(&mut game, &mut chat) {
        let _ = stop_or_reap(game);
        let _ = stop_or_reap(chat);
        return Err(error);
    }
    state.chatmix = ChatMixState {
        game: Some(game),
        chat: Some(chat),
        sink: Some(sink.to_string()),
        volumes: None,
    };
    Ok(())
}

/// Respawn the loopbacks on the same sink (a new latency), with the dial's
/// volumes and the default-sink claim made again.
fn restart_chatmix_locked(state: &mut AudioState) -> Result<()> {
    let Some(sink) = state.chatmix.sink.clone() else {
        return Ok(());
    };
    start_chatmix_locked(state, &sink)?;
    info!(
        "ChatMix rebuilt for latency {}",
        node_latency(state.latency)
    );
    Ok(())
}

fn set_chatmix_volumes_now(game: f32, chat: f32) -> Result<()> {
    set_node_volume(resolve_node_id(CHATMIX_GAME)?, game)?;
    set_node_volume(resolve_node_id(CHATMIX_CHAT)?, chat)
}

fn destroy_chatmix_locked(state: &mut AudioState) -> Result<()> {
    let mut first_error = release_default(&mut state.defaults, DefaultOwner::ChatMix).err();
    state.chatmix.sink = None;
    state.chatmix.volumes = None;
    if let Some(child) = state.chatmix.game.take() {
        if let Err(error) = stop_or_reap(child) {
            first_error.get_or_insert(error);
        }
    }
    if let Some(child) = state.chatmix.chat.take() {
        if let Err(error) = stop_or_reap(child) {
            first_error.get_or_insert(error);
        }
    }
    info!("ChatMix destroyed");
    first_error.map_or(Ok(()), Err)
}

fn cleanup_chatmix_children(chatmix: &mut ChatMixState) {
    chatmix.sink = None;
    chatmix.volumes = None;
    for child in [chatmix.game.take(), chatmix.chat.take()]
        .into_iter()
        .flatten()
    {
        let _ = stop_or_reap(child);
    }
}

/// Make `sink` the default for `owner`, remembering the session's configured
/// default (on disk too: a crashed hakod's successor still knows it). Not
/// again while the user has picked another output since hako took it.
fn claim_default(defaults: &mut DefaultState, owner: DefaultOwner, sink: &str) -> Result<()> {
    let configured = configured_default();
    if user_moved_claim(defaults.held(), configured.as_deref()) {
        info!("default output changed by the user; not taking it again");
        return Ok(());
    }
    let first = defaults.claims.is_empty() && defaults.session_original.is_none();
    let original = if first {
        original_default(configured.as_deref(), load_original())
    } else {
        None
    };
    set_default_sink(sink)?;
    defaults.claim(owner, sink.to_string(), original);
    if first {
        persist_original(defaults.session_original.as_deref());
    }
    Ok(())
}

/// The configured default to go back to when hako takes it: the current
/// one, unless a crashed hakod left its own sink configured; then the one
/// that hakod persisted.
fn original_default(configured: Option<&str>, persisted: Option<String>) -> Option<String> {
    match configured {
        Some(sink) if mixer::is_hako_node(sink) => persisted,
        sink => sink.map(str::to_string),
    }
}

/// The user picked another output while hako held `held` (WirePlumber keeps
/// the configured default while hako's sink is respawned).
fn user_moved_claim(held: Option<&str>, configured: Option<&str>) -> bool {
    held.is_some_and(|held| configured.is_some_and(|configured| configured != held))
}

/// Where the configured default goes when hako lets go of it.
#[derive(Debug, PartialEq, Eq)]
enum Restore {
    To(String),
    /// Unset: WirePlumber picks one, as before hako took it.
    Clear,
}

/// `original` if known. Else, while hako's own sink is still configured,
/// what a crashed hakod persisted, or unset (no original was configured,
/// or it is lost). `None` leaves the configured default alone.
fn restore_target(
    original: Option<String>,
    configured: Option<&str>,
    persisted: Option<String>,
) -> Option<Restore> {
    if let Some(sink) = original {
        return Some(Restore::To(sink));
    }
    configured.is_some_and(mixer::is_hako_node).then(|| {
        persisted
            .filter(|sink| !mixer::is_hako_node(sink))
            .map_or(Restore::Clear, Restore::To)
    })
}

fn release_default(defaults: &mut DefaultState, owner: DefaultOwner) -> Result<()> {
    let ours = defaults.held().map(str::to_string);
    let Some(next) = defaults.release(owner) else {
        return Ok(());
    };
    // The mixer may already have removed Game. The configured sink still
    // distinguishes an explicit choice from WirePlumber's fallback.
    let configured = configured_default();
    let moved = user_moved_claim(ours.as_deref(), configured.as_deref())
        || ours.as_deref().is_some_and(|ours| {
            user_moved_default(
                ours,
                resolve_node_id(ours).is_ok(),
                current_default_sink().ok().as_deref(),
            )
        });
    if moved {
        info!("default output changed by the user; not restoring it");
    } else if let Some(target) = restore_target(next, configured.as_deref(), load_original()) {
        if let Err(e) = restore_default_sink(&target) {
            defaults.pending = ours.map(|ours| (ours, target, Instant::now() + RESTORE_RETRY));
            return Err(e);
        }
    }
    defaults.restored();
    if defaults.held().is_none() {
        persist_original(None);
    }
    Ok(())
}

/// Try again what a failed `release_default` could not restore, unless the
/// user picked another output since.
fn retry_restore(defaults: &mut DefaultState) {
    let Some((ours, target, at)) = defaults.pending.take() else {
        return;
    };
    if Instant::now() < at {
        defaults.pending = Some((ours, target, at));
        return;
    }
    let moved = user_moved_claim(Some(&ours), configured_default().as_deref())
        || user_moved_default(
            &ours,
            resolve_node_id(&ours).is_ok(),
            current_default_sink().ok().as_deref(),
        );
    if !moved {
        if let Err(e) = restore_default_sink(&target) {
            warn!("giving the default output back: {e:#}");
            defaults.pending = Some((ours, target, Instant::now() + RESTORE_RETRY));
            return;
        }
    }
    defaults.restored();
    persist_original(None);
}

/// Make a sink the configured default again, present or not (WirePlumber
/// keeps it by name and uses it once it is there), or unset it.
fn restore_default_sink(target: &Restore) -> Result<()> {
    let (name, shown) = match target {
        Restore::To(name) => (Some(name.as_str()), name.as_str()),
        Restore::Clear => (None, "(unset)"),
    };
    engine()?
        .set_default_sink(name)
        .with_context(|| format!("restore default output {shown}"))
}

/// `default.configured.audio.sink`, given the metadata a moment to show in
/// a fresh cache.
#[cfg(not(test))]
fn configured_default() -> Option<String> {
    /// How long the default sink may take to show in a fresh registry cache.
    const DEFAULT_WAIT: Duration = Duration::from_secs(1);
    let engine = engine().ok()?;
    let _ = engine.wait_for(DEFAULT_WAIT, |graph| Ok(graph.default_sink.is_some()));
    engine.with_graph(|graph| graph.configured_sink.clone())
}

/// Unit tests run next to the user's session: its default is never read.
#[cfg(test)]
fn configured_default() -> Option<String> {
    tests::CONFIGURED.with(|configured| configured.borrow().clone())
}

/// Where the original default outlives a crash: `$XDG_STATE_HOME/hako/default-sink`.
#[cfg(not(test))]
fn original_file() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
        .map(|dir| dir.join("hako/default-sink"))
}

/// Unit tests never touch the user's file.
#[cfg(test)]
fn original_file() -> Option<PathBuf> {
    tests::ORIGINAL_FILE.with(|file| file.borrow().clone())
}

fn load_original() -> Option<String> {
    let text = std::fs::read_to_string(original_file()?).ok()?;
    Some(text.trim().to_string()).filter(|name| !name.is_empty())
}

/// Write the original default (temp file + rename), or remove it (`None`).
fn persist_original(original: Option<&str>) {
    let Some(path) = original_file() else {
        return;
    };
    let write = |name: &str| -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        hako_core::config::write_atomic(&path, name)
    };
    let result = match original {
        Some(name) => write(name),
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(Into::into),
        },
    };
    if let Err(e) = result {
        warn!("{}: {e:#}", path.display());
    }
}

/// An effective sink change alone signals a user choice only while `ours`
/// still exists. After removal it may just be the server's fallback.
fn user_moved_default(ours: &str, ours_exists: bool, current: Option<&str>) -> bool {
    ours_exists && current.is_some_and(|current| current != ours)
}

/// `node.latency` for `samples` at 48 kHz.
fn node_latency(samples: u32) -> String {
    format!("{samples}/48000")
}

/// `pw-loopback` capture / playback properties. Values are quoted: an
/// unquoted space (`node.description=hako Game`) is a syntax error and
/// pw-loopback exits 255. WirePlumber links the playback side to its
/// `node.target` (and again after the headset sink is recreated).
fn loopback_props(
    name: &str,
    description: &str,
    playback_target: &str,
    latency: u32,
) -> (String, String) {
    let latency = node_latency(latency);
    (
        format!(
            "media.class=Audio/Sink node.name=\"{}\" node.description=\"{}\" audio.position=[FL FR] node.latency=\"{latency}\"",
            pw_escape(name),
            pw_escape(description)
        ),
        format!(
            "node.target=\"{}\" node.latency=\"{latency}\"",
            pw_escape(playback_target)
        ),
    )
}

fn spawn_loopback(
    name: &str,
    description: &str,
    playback_target: &str,
    latency: u32,
) -> Result<Child> {
    kill_loopback_orphan(name);
    let mut command = loopback_command(name, description, playback_target, latency);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    spawn_owned(command).with_context(|| format!("spawn pw-loopback for {name}"))
}

type SpawnRequest = (Command, mpsc::Sender<io::Result<Child>>);

/// Spawn a child that must not outlive hakod (it gets SIGTERM when hakod
/// dies, also outside systemd's cgroup kill). `PR_SET_PDEATHSIG` fires when
/// the forking *thread* exits, so every such child is forked by one thread
/// that lives as long as the process.
pub fn spawn_owned(mut command: Command) -> io::Result<Child> {
    static SPAWNER: OnceLock<Option<mpsc::Sender<SpawnRequest>>> = OnceLock::new();
    let spawner = SPAWNER.get_or_init(|| {
        let (requests, receiver) = mpsc::channel::<SpawnRequest>();
        std::thread::Builder::new()
            .name("hako-spawner".into())
            .spawn(move || {
                for (mut command, reply) in receiver {
                    let _ = reply.send(command.spawn());
                }
            })
            .ok()
            .map(|_| requests)
    });
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: only async-signal-safe calls (prctl, getppid, _exit).
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) != 0 {
                return Err(io::Error::last_os_error());
            }
            // hakod died before the line above: no signal will come.
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let (reply, answer) = mpsc::channel();
    spawner
        .as_ref()
        .and_then(|spawner| spawner.send((command, reply)).ok())
        .ok_or_else(|| io::Error::other("no spawner thread"))?;
    answer
        .recv()
        .map_err(|_| io::Error::other("spawner thread is gone"))?
}

/// No `-n`: PipeWire 0.3.48 (Ubuntu 22.04) has no such option (exit 255);
/// the capture props name the sink.
fn loopback_command(name: &str, description: &str, playback_target: &str, latency: u32) -> Command {
    let (capture_props, playback_props) =
        loopback_props(name, description, playback_target, latency);
    let mut command = Command::new("pw-loopback");
    command.args(["-i", &capture_props, "-o", &playback_props]);
    command
}

const PLAYBACK: [&str; 2] = ["playback_FL", "playback_FR"];

fn wait_for_chatmix_nodes(game: &mut Child, chat: &mut Child) -> Result<()> {
    let ready = engine()?.wait_for(NODE_WAIT, |graph| {
        ensure_running(game, CHATMIX_GAME)?;
        ensure_running(chat, CHATMIX_CHAT)?;
        Ok([CHATMIX_GAME, CHATMIX_CHAT]
            .iter()
            .all(|node| graph.has_ports(node, Direction::In, &PLAYBACK)))
    })?;
    if !ready {
        bail!("ChatMix nodes did not appear");
    }
    Ok(())
}

fn ensure_running(child: &mut Child, name: &str) -> Result<()> {
    if let Some(status) = child.try_wait().with_context(|| format!("poll {name}"))? {
        bail!("{name} exited early with {status}");
    }
    Ok(())
}

/// Kill `child` and reap it; one that does not exit within `STOP_WAIT`
/// (stuck in the kernel) is an error, not a hang.
fn stop_child(child: &mut Child) -> Result<()> {
    if !matches!(child.try_wait(), Ok(Some(_))) {
        child.kill().context("kill owned audio child")?;
    }
    let deadline = Instant::now() + STOP_WAIT;
    while child
        .try_wait()
        .context("wait for owned audio child")?
        .is_none()
    {
        if Instant::now() >= deadline {
            bail!(
                "audio child {} did not exit within {STOP_WAIT:?}",
                child.id()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// [`stop_child`] for a child nothing keeps: one that did not exit is
/// reaped by a thread whenever it does, not left a zombie.
fn stop_or_reap(mut child: Child) -> Result<()> {
    let result = stop_child(&mut child);
    if result.is_err() {
        std::thread::spawn(move || child.wait());
    }
    result
}

fn reap_exited(child: &mut Option<Child>) {
    // `try_wait()` returns Ok(None) while the child is still running — that is
    // not an exit. Dropping it here used to make ChatMix look dead every tick
    // and respawn pw-loopback in a tight loop.
    let exited = match child.as_mut() {
        Some(process) => matches!(process.try_wait(), Ok(Some(_)) | Err(_)),
        None => false,
    };
    if exited {
        child.take();
    }
}

fn kill_loopback_orphan(name: &str) {
    pkill(&loopback_orphan_pattern(name));
}

/// `pkill -f` pattern for the loopback whose capture props name `name`
/// (also an older version's, spawned with `-n {name}`).
fn loopback_orphan_pattern(name: &str) -> String {
    format!(
        r#"^pw-loopback .*node\.name="{}" "#,
        regex::escape(&pw_escape(name))
    )
}

/// The line-in DSP of versions before the mixer took the line-in over.
fn kill_aux_dsp_orphan() {
    pkill(r"^pipewire -c .*/hako-aux-dsp\.conf$");
}

/// Signals every matching process of the user, a live hakod's children too.
#[cfg(not(test))]
fn pkill(pattern: &str) {
    // Exit 1: nothing matched.
    match output_within(Command::new("pkill").args(["-f", pattern]), CMD_TIMEOUT) {
        Ok(output) if matches!(output.status.code(), Some(0 | 1)) => {}
        Ok(output) => warn!(
            "pkill -f {pattern:?} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(e) => warn!("pkill -f {pattern:?}: {e:#}"),
    }
}

/// Unit tests run next to the user's hakod: count instead of signalling.
#[cfg(test)]
fn pkill(_pattern: &str) {
    tests::PKILLS.with(|count| count.set(count.get() + 1));
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// `$LADSPA_PATH` entries first, then the distributions' usual directories.
fn ladspa_dirs(ladspa_path: Option<&OsStr>) -> Vec<PathBuf> {
    ladspa_path
        .map(|path| std::env::split_paths(path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .chain(LADSPA_DIRS.iter().map(PathBuf::from))
        .collect()
}

/// The executable's directory (a cargo build), then `../lib/hako` beside it
/// (`/usr/bin` -> `/usr/lib/hako`, `~/.local/bin` -> `~/.local/lib/hako`).
fn fx_dirs(exe: &Path) -> Vec<PathBuf> {
    let dir = exe.parent();
    dir.map(Path::to_path_buf)
        .into_iter()
        .chain(dir.and_then(Path::parent).map(|up| up.join("lib/hako")))
        .collect()
}

fn find_library(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

fn require_library(dirs: &[PathBuf], name: &str, what: &str) -> Result<PathBuf> {
    find_library(dirs, name).ok_or_else(|| {
        let searched: Vec<_> = dirs.iter().map(|dir| dir.display().to_string()).collect();
        anyhow!(
            "{what} not installed ({name} not in {})",
            searched.join(", ")
        )
    })
}

/// Where a filter-chain node's plugin comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plugin {
    Builtin,
    Lsp,
    Fx,
}

/// The LADSPA libraries a graph's nodes load.
#[derive(Debug, Default)]
struct Plugins {
    lsp: Option<PathBuf>,
    fx: Option<PathBuf>,
}

impl Plugins {
    fn path(&self, plugin: Plugin) -> Result<&Path> {
        match plugin {
            Plugin::Builtin => bail!("builtin nodes load no library"),
            Plugin::Lsp => self
                .lsp
                .as_deref()
                .context("LSP LADSPA plugins not installed"),
            Plugin::Fx => self
                .fx
                .as_deref()
                .context("hako's effects library not installed"),
        }
    }
}

/// `chain`'s enabled stages run on `plugin`.
fn needs(chain: &AuxEffectChain, plugin: Plugin) -> bool {
    dsp_stages(chain)
        .iter()
        .flat_map(|stage| &stage.nodes)
        .any(|node| node.plugin == plugin)
}

/// The libraries `chain` needs (LSP for a gate or compressor, hako's for
/// its own stages), each looked up only when needed.
fn plugins_for(chain: &AuxEffectChain) -> Result<Plugins> {
    let lsp = needs(chain, Plugin::Lsp)
        .then(|| {
            let dirs = ladspa_dirs(std::env::var_os("LADSPA_PATH").as_deref());
            require_library(&dirs, LSP_LADSPA, "LSP LADSPA plugins")
        })
        .transpose()?;
    let fx = needs(chain, Plugin::Fx)
        .then(|| {
            let exe = std::env::current_exe().context("locate the running executable")?;
            require_library(&fx_dirs(&exe), FX_LADSPA, "hako's effects library")
        })
        .transpose()?;
    Ok(Plugins { lsp, fx })
}

/// One filter-chain node.
struct DspNode {
    name: String,
    plugin: Plugin,
    label: &'static str,
    controls: Vec<(&'static str, f32)>,
}

/// A stereo link unit in the linear graph: its nodes plus L/R entry and exit ports.
struct DspStage {
    nodes: Vec<DspNode>,
    inputs: [String; 2],
    outputs: [String; 2],
}

/// A stereo LADSPA plugin: LSP's ports are `Input L` .. `Output R`, hako's `In L` .. `Out R`.
fn ladspa_stage(
    plugin: Plugin,
    name: String,
    label: &'static str,
    controls: Vec<(&'static str, f32)>,
) -> DspStage {
    let (input, output) = match plugin {
        Plugin::Lsp => ("Input", "Output"),
        _ => ("In", "Out"),
    };
    DspStage {
        inputs: [format!("{name}:{input} L"), format!("{name}:{input} R")],
        outputs: [format!("{name}:{output} L"), format!("{name}:{output} R")],
        nodes: vec![DspNode {
            name,
            plugin,
            label,
            controls,
        }],
    }
}

/// Enabled effects in order; EQ bands become one mono biquad per channel.
/// Node names are positional, so `update_effect_parameters` addresses the same nodes.
fn dsp_stages(chain: &AuxEffectChain) -> Vec<DspStage> {
    let mut stages = Vec::new();
    for (index, effect) in chain
        .effects
        .iter()
        .filter(|effect| effect.enabled)
        .enumerate()
    {
        match &effect.kind {
            AuxEffectKind::NoiseGate {
                threshold_db,
                reduction_db,
                attack_ms,
                hold_ms,
                release_ms,
                detect_hpf_hz,
            } => stages.push(ladspa_stage(
                Plugin::Lsp,
                format!("fx{index}"),
                "http://lsp-plug.in/plugins/ladspa/gate_stereo",
                vec![
                    ("Curve threshold (G)", db_to_gain(*threshold_db)),
                    ("Reduction (G)", db_to_gain(*reduction_db)),
                    ("Attack (ms)", *attack_ms),
                    ("Hold time (ms)", *hold_ms),
                    ("Release (ms)", *release_ms),
                    ("Sidechain reactivity (ms)", SIDECHAIN_REACTIVITY_MS),
                    // Sidechain HPF: mode 2 = 24 dB/oct, 0 = off.
                    (
                        "High-pass filter mode",
                        if *detect_hpf_hz >= 10.0 { 2.0 } else { 0.0 },
                    ),
                    ("High-pass filter frequency (Hz)", detect_hpf_hz.max(10.0)),
                ],
            )),
            AuxEffectKind::Compressor {
                threshold_db,
                ratio,
                attack_ms,
                release_ms,
                knee_db,
                makeup_db,
            } => stages.push(ladspa_stage(
                Plugin::Lsp,
                format!("fx{index}"),
                "http://lsp-plug.in/plugins/ladspa/compressor_stereo",
                vec![
                    ("Attack threshold (G)", db_to_gain(*threshold_db)),
                    ("Ratio", *ratio),
                    ("Attack time (ms)", *attack_ms),
                    ("Release time (ms)", *release_ms),
                    ("Knee (G)", db_to_gain(*knee_db)),
                    ("Makeup gain (G)", db_to_gain(*makeup_db)),
                    ("Sidechain reactivity (ms)", SIDECHAIN_REACTIVITY_MS),
                ],
            )),
            AuxEffectKind::Equalizer { bands } => {
                for (band_index, band) in bands.iter().enumerate() {
                    let label = match band.kind {
                        EqBandKind::Peaking => "bq_peaking",
                        EqBandKind::LowShelf => "bq_lowshelf",
                        EqBandKind::HighShelf => "bq_highshelf",
                        EqBandKind::HighPass => "bq_highpass",
                        EqBandKind::LowPass => "bq_lowpass",
                    };
                    let [left, right] =
                        ["l", "r"].map(|channel| format!("fx{index}_b{band_index}_{channel}"));
                    stages.push(DspStage {
                        inputs: [format!("{left}:In"), format!("{right}:In")],
                        outputs: [format!("{left}:Out"), format!("{right}:Out")],
                        nodes: [left, right]
                            .map(|name| DspNode {
                                name,
                                plugin: Plugin::Builtin,
                                label,
                                controls: vec![
                                    ("Freq", band.freq_hz),
                                    ("Q", band.q),
                                    ("Gain", band.gain_db),
                                ],
                            })
                            .into(),
                    });
                }
            }
            kind => {
                if let Some((label, controls)) = kind.fx_controls() {
                    stages.push(ladspa_stage(
                        Plugin::Fx,
                        format!("fx{index}"),
                        label,
                        controls,
                    ));
                }
            }
        }
    }
    stages
}

/// A `filter.graph`: its nodes, the links between them, and the ports the
/// capture stream's channels enter / the playback stream's channels leave by.
struct FilterGraph {
    nodes: Vec<DspNode>,
    links: Vec<(String, String)>,
    inputs: Vec<String>,
    outputs: Vec<String>,
}

impl FilterGraph {
    /// `stages` one after the other.
    fn chain(stages: Vec<DspStage>) -> Self {
        let mut links = Vec::new();
        for pair in stages.windows(2) {
            links.extend(pair[0].outputs.iter().cloned().zip(pair[1].inputs.clone()));
        }
        Self {
            inputs: stages.first().map_or_else(Vec::new, |s| s.inputs.to_vec()),
            outputs: stages.last().map_or_else(Vec::new, |s| s.outputs.to_vec()),
            nodes: stages.into_iter().flat_map(|stage| stage.nodes).collect(),
            links,
        }
    }
}

/// Write a generated config owner-only (it names the user's devices).
fn write_conf(path: &Path, config: &str) -> Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(config.as_bytes()))
        .with_context(|| format!("write {}", path.display()))
}

/// `pipewire -c conf`: a filter-chain in its own process.
fn spawn_pipewire(conf: &Path) -> Result<Child> {
    let mut command = Command::new("pipewire");
    command
        .arg("-c")
        .arg(conf)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    spawn_owned(command).with_context(|| format!("spawn pipewire -c {}", conf.display()))
}

/// `plugins`: the libraries the chain needs (`plugins_for`).
/// Without a `target` the playback side is never autoconnected (its owner links it).
fn generate_dsp_config(
    sink: &str,
    target: Option<&str>,
    chain: &AuxEffectChain,
    latency: u32,
    plugins: &Plugins,
) -> Result<String> {
    chain.validate().map_err(anyhow::Error::msg)?;
    let graph = FilterGraph::chain(dsp_stages(chain));
    if graph.nodes.is_empty() {
        bail!("cannot generate an empty DSP graph");
    }
    let latency = node_latency(latency);
    let sink = pw_escape(sink);
    let route = match target {
        Some(target) => format!("node.target = \"{}\"", pw_escape(target)),
        None => "node.autoconnect = false node.dont-reconnect = true node.dont-fallback = true"
            .to_string(),
    };
    filter_chain_config(
        "hako processing",
        &graph,
        "",
        &format!("node.name = \"{sink}\" media.class = Audio/Sink node.latency = \"{latency}\""),
        &format!(
            "node.name = \"{sink}_out\" {route} node.passive = true node.latency = \"{latency}\""
        ),
        plugins,
    )
}

/// A `pipewire -c` config hosting `graph` in a filter-chain. `capture` and
/// `playback` are the two streams' props (stereo unless they say otherwise),
/// `args` extra module arguments.
fn filter_chain_config(
    description: &str,
    graph: &FilterGraph,
    args: &str,
    capture: &str,
    playback: &str,
    plugins: &Plugins,
) -> Result<String> {
    let mut nodes = String::new();
    for node in &graph.nodes {
        let kind = match node.plugin {
            Plugin::Builtin => format!("type = builtin name = \"{}\"", pw_escape(&node.name)),
            plugin => format!(
                "type = ladspa name = \"{}\" plugin = \"{}\"",
                pw_escape(&node.name),
                pw_escape(&plugins.path(plugin)?.to_string_lossy())
            ),
        };
        let controls: String = node
            .controls
            .iter()
            .map(|(port, value)| format!(" \"{}\" = {value}", pw_escape(port)))
            .collect();
        nodes.push_str(&format!(
            "          {{ {kind} label = \"{}\" control = {{{controls} }} }}\n",
            pw_escape(node.label),
        ));
    }

    let mut links = String::new();
    for (output, input) in &graph.links {
        links.push_str(&format!(
            "          {{ output = \"{}\" input = \"{}\" }}\n",
            pw_escape(output),
            pw_escape(input),
        ));
    }
    let ports = |ports: &[String]| -> String {
        ports
            .iter()
            .map(|port| format!("\"{}\"", pw_escape(port)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let args = if args.is_empty() {
        String::new()
    } else {
        format!("      {args}\n")
    };

    Ok(format!(
        r#"context.properties = {{ log.level = 1 }}
context.spa-libs = {{ audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }}
context.modules = [
  {{ name = libpipewire-module-rt flags = [ ifexists nofail ] }}
  {{ name = libpipewire-module-protocol-native }}
  {{ name = libpipewire-module-client-node }}
  {{ name = libpipewire-module-adapter }}
  {{ name = libpipewire-module-filter-chain
    args = {{
      node.description = "{description}"
      media.name = "{description}"
{args}      filter.graph = {{
        nodes = [
{nodes}        ]
        links = [
{links}        ]
        inputs = [ {inputs} ]
        outputs = [ {outputs} ]
      }}
      audio.channels = 2
      audio.position = [ FL FR ]
      capture.props = {{ {capture} }}
      playback.props = {{ {playback} }}
    }}
  }}
]
"#,
        description = pw_escape(description),
        inputs = ports(&graph.inputs),
        outputs = ports(&graph.outputs),
    ))
}

fn pw_escape(value: &str) -> String {
    value
        .chars()
        .flat_map(|ch| match ch {
            '\\' => "\\\\".chars().collect::<Vec<_>>(),
            '"' => "\\\"".chars().collect(),
            '\n' => "\\n".chars().collect(),
            '\r' => "\\r".chars().collect(),
            '\t' => "\\t".chars().collect(),
            ch if ch.is_control() => Vec::new(),
            ch => vec![ch],
        })
        .collect()
}

/// Capture -> sink port pairs; a mono source feeds both channels.
fn capture_links(source: &str, mono: bool, sink: &str) -> Vec<(String, String)> {
    ["FL", "FR"]
        .map(|channel| {
            let capture = if mono { "MONO" } else { channel };
            (
                format!("{source}:capture_{capture}"),
                format!("{sink}:playback_{channel}"),
            )
        })
        .into()
}

/// Longest `amixer` may run: a hung tool must not hold the audio lock (and
/// with it daemon shutdown) forever.
const CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// `Command::output` that kills the child after `timeout`.
fn output_within(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    let bin = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn {bin}"))?;
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {}
            Ok(None) => {
                let _ = stop_or_reap(child);
                bail!("{bin} did not finish within {timeout:?}");
            }
            Err(e) => {
                let _ = stop_or_reap(child);
                return Err(e).with_context(|| format!("wait for {bin}"));
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// Read a child pipe to the end on its own thread (a full pipe would stall the child).
fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

fn run_cmd(bin: &str, args: &[&str]) -> Result<String> {
    let output = output_within(Command::new(bin).args(args), CMD_TIMEOUT)?;
    if !output.status.success() {
        bail!(
            "{bin} {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn current_default_sink() -> Result<String> {
    engine()?
        .with_graph(|graph| graph.default_sink.clone())
        .ok_or_else(|| anyhow!("PipeWire reports no default sink"))
}

fn set_default_sink(name: &str) -> Result<()> {
    resolve_node_id(name)?;
    engine()?.set_default_sink(Some(name))
}

/// `wpctl set-volume <id> <linear>`: WirePlumber's cubic scale, applied to
/// the `{:.3}` argument hako passed. Measured on a `hako-test-` node with
/// pw-dump: 0.5 -> 0.125, 0.25 -> 0.015625, 0.8 -> 0.512, 0.123 -> 0.001861.
fn wpctl_volume(linear: f32) -> f32 {
    let linear = (linear.clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
    linear.powi(3)
}

/// `channelVolumes` of a ChatMix sink (stereo); mute is left alone.
fn set_node_volume(id: u32, linear: f32) -> Result<()> {
    engine()?.set_props(id, engine::volume_pod(wpctl_volume(linear), 2)?)
}

fn resolve_node_id(exact_name: &str) -> Result<u32> {
    engine()?
        .with_graph(|graph| graph.node_id(exact_name))
        .ok_or_else(|| anyhow!("node id not found for {exact_name}"))
}

/// A buffer's valid bytes: its chunk's `offset .. offset + size`, clamped
/// to the mapped data.
pub(crate) fn chunk_bytes(bytes: &[u8], offset: u32, size: u32) -> &[u8] {
    let offset = (offset as usize).min(bytes.len());
    let size = (size as usize).min(bytes.len() - offset);
    &bytes[offset..offset + size]
}

/// The ALSA card number behind a PipeWire node, from its props.
fn alsa_card(props: &HashMap<String, String>) -> Option<String> {
    ["api.alsa.card", "alsa.card"]
        .iter()
        .filter_map(|key| props.get(*key))
        .find(|value| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()))
        .cloned()
}

/// `amixer -c <card> -- <args>` (no shell); `card` must be a card number.
/// After `--`, a control item starting with `-` is not taken for an option.
#[cfg(not(test))]
fn amixer(card: &str, args: &[&str]) -> Result<String> {
    valid_card(card)?;
    run_cmd("amixer", &[&["-c", card, "--"], args].concat())
}

/// Unit tests run on the user's machine: they never touch a real card.
#[cfg(test)]
fn amixer(card: &str, args: &[&str]) -> Result<String> {
    valid_card(card)?;
    tests::fake_amixer(card, args)
}

fn valid_card(card: &str) -> Result<()> {
    if card.is_empty() || card.len() > 3 || !card.chars().all(|ch| ch.is_ascii_digit()) {
        bail!("invalid ALSA card {card:?}");
    }
    Ok(())
}

/// What a card offers its capture devices: the "Input Source" items (empty
/// when it has none) and whether it has a "Capture" level (not just a switch).
fn card_capture_controls(card: &str) -> Result<(Vec<String>, bool)> {
    let controls = amixer(card, &["scontrols"])?;
    let items = if has_control(&controls, "Input Source") {
        enum_items(&amixer(card, &["sget", "Input Source"])?)
    } else {
        Vec::new()
    };
    let level =
        has_control(&controls, "Capture") && has_volume(&amixer(card, &["sget", "Capture"])?);
    Ok((items, level))
}

/// An `amixer sget` control whose `Capabilities:` include a volume
/// (`cvolume`, or `volume` shared by playback and capture).
fn has_volume(sget: &str) -> bool {
    sget.lines()
        .find_map(|line| line.trim().strip_prefix("Capabilities:"))
        .is_some_and(|caps| {
            caps.split_whitespace()
                .any(|cap| cap == "cvolume" || cap == "volume")
        })
}

/// `amixer scontrols` lists `Simple mixer control 'NAME',INDEX`.
fn has_control(scontrols: &str, name: &str) -> bool {
    scontrols.lines().any(|line| {
        line.trim()
            .strip_prefix("Simple mixer control '")
            .and_then(|rest| rest.rsplit_once("',"))
            .is_some_and(|(control, _)| control == name)
    })
}

/// The `Items: 'A' 'B'` of an enumerated control in `amixer sget` output.
fn enum_items(sget: &str) -> Vec<String> {
    sget.lines()
        .find_map(|line| line.trim().strip_prefix("Items:"))
        .map(|items| {
            items
                .split('\'')
                .skip(1)
                .step_by(2)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn set_capture_percent(card: &str, percent: u8) -> Result<()> {
    let percent = percent.min(100);
    amixer(card, &["sset", "Capture", &format!("{percent}%")])?;
    for ((_, c), level) in card_levels().iter_mut() {
        if c == card {
            *level = (Some(percent), None);
        }
    }
    Ok(())
}

/// How long a card whose level could not be read shows none before it is
/// asked again (like the mixer's `CARD_RETRY`: status reads wait on `amixer`).
const LEVEL_RETRY: Duration = Duration::from_secs(30);

/// A level read, or none until the instant after a failed read.
type CachedLevel = (Option<u8>, Option<Instant>);

/// Capture level per (node, card), like `CARD_CONTROLS` (card numbers are
/// reused after an unplug): read once, then followed through hako's own writes.
/// ponytail: a level changed in another mixer app shows stale until restart.
static CARD_LEVELS: Mutex<BTreeMap<(String, String), CachedLevel>> = Mutex::new(BTreeMap::new());

fn card_levels() -> MutexGuard<'static, BTreeMap<(String, String), CachedLevel>> {
    CARD_LEVELS.lock().unwrap_or_else(|p| p.into_inner())
}

/// The "Capture" level in percent of `node`'s card, if it reports one.
fn capture_level(node: &str, card: &str) -> Option<u8> {
    let key = (node.to_string(), card.to_string());
    if let Some((level, retry)) = card_levels().get(&key) {
        if retry.is_none_or(|at| Instant::now() < at) {
            return *level;
        }
    }
    let level = amixer(card, &["sget", "Capture"])
        .ok()
        .and_then(|sget| parse_percent(&sget));
    let retry = level.is_none().then(|| Instant::now() + LEVEL_RETRY);
    card_levels().insert(key, (level, retry));
    level
}

/// [`capture_level`] from the cache, never running `amixer`: `None` when not
/// read yet, else the level and whether a failed read is due again.
fn cached_level(node: &str, card: &str) -> Option<(Option<u8>, bool)> {
    let key = (node.to_string(), card.to_string());
    card_levels()
        .get(&key)
        .map(|(level, retry)| (*level, retry.is_some_and(|at| Instant::now() >= at)))
}

/// The first `[NN%]` of an `amixer sget` volume line.
fn parse_percent(sget: &str) -> Option<u8> {
    let (_, rest) = sget.split_once('[')?;
    rest.split_once("%]")?.0.parse().ok().filter(|p| *p <= 100)
}

fn current_input_source(card: &str) -> Result<String> {
    selected_input(card, &amixer(card, &["sget", "Input Source"])?)
}

fn selected_input(card: &str, output: &str) -> Result<String> {
    output
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Item0:")
                .map(|value| value.trim().trim_matches('\'').to_string())
        })
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("ALSA card {card} did not report its input source"))
}

fn set_input_source(card: &str, item: &str) -> Result<()> {
    let output = amixer(card, &["sset", "Input Source", item])?;
    let selected = selected_input(card, &output)?;
    if selected != item {
        bail!("ALSA card {card} selected {selected:?} instead of {item:?}");
    }
    Ok(())
}

fn same_effect_topology(current: &AuxEffectChain, proposed: &AuxEffectChain) -> bool {
    current.effects.len() == proposed.effects.len()
        && current
            .effects
            .iter()
            .zip(&proposed.effects)
            .all(|(left, right)| {
                left.id == right.id
                    && left.enabled == right.enabled
                    && match (&left.kind, &right.kind) {
                        (
                            AuxEffectKind::Equalizer { bands: left },
                            AuxEffectKind::Equalizer { bands: right },
                        ) => {
                            left.len() == right.len()
                                && left.iter().zip(right).all(|(l, r)| l.kind == r.kind)
                        }
                        (left, right) => {
                            std::mem::discriminant(left) == std::mem::discriminant(right)
                        }
                    }
            })
}

/// Every control as filter-chain `params`: `("node:port", value)`.
fn effect_params(chain: &AuxEffectChain) -> Vec<(String, f32)> {
    dsp_stages(chain)
        .iter()
        .flat_map(|stage| &stage.nodes)
        .flat_map(|node| {
            node.controls
                .iter()
                .map(|(port, value)| (format!("{}:{port}", node.name), *value))
        })
        .collect()
}

/// A source (output `capture_FL` + `capture_FR`, or a mono `capture_MONO`)
/// matching `pattern`: `(node name, mono)`.
fn find_source_node(pattern: &str) -> Result<(String, bool)> {
    let regex = Regex::new(pattern).context("bad source regex")?;
    engine()?
        .with_graph(|graph| {
            pick_node(
                &graph.port_names(Direction::Out),
                &regex,
                ["capture_FL", "capture_FR"],
                Some("capture_MONO"),
            )
        })
        .ok_or_else(|| {
            anyhow!("no source matching /{pattern}/ with capture_FL/FR or capture_MONO ports")
        })
}

fn find_sink_node_name(pattern: &str) -> Result<String> {
    let regex = Regex::new(pattern).context("bad sink regex")?;
    engine()?
        .with_graph(|graph| pick_node(&graph.port_names(Direction::In), &regex, PLAYBACK, None))
        .map(|(node, _)| node)
        .ok_or_else(|| anyhow!("no sink matching /{pattern}/ with playback_FL/playback_FR ports"))
}

/// The first node matching `regex` (in port order) with both `stereo`
/// ports, or else its `mono` port: `(node, is_mono)`.
fn pick_node(
    ports: &[(&str, &str)],
    regex: &Regex,
    stereo: [&str; 2],
    mono: Option<&str>,
) -> Option<(String, bool)> {
    let mut candidates: Vec<&str> = Vec::new();
    for (node, _) in ports {
        if regex.is_match(node) && !candidates.contains(node) {
            candidates.push(node);
        }
    }
    let has = |node: &str, port: &str| ports.contains(&(node, port));
    candidates.into_iter().find_map(|node| {
        if stereo.iter().all(|port| has(node, port)) {
            Some((node.to_string(), false))
        } else if mono.is_some_and(|port| has(node, port)) {
            Some((node.to_string(), true))
        } else {
            None
        }
    })
}

/// `node:port` in the cache: `(node id, port id)`.
fn graph_port(graph: &engine::Graph, name: &str, direction: Direction) -> Option<(u32, u32)> {
    let (node, port) = name.rsplit_once(':')?;
    graph.port(node, port, direction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hako_core::ipc::{AuxEffect, AuxEffectKind, EqBand};

    const DSP: &str = "Test_DSP";

    fn chain(effects: Vec<AuxEffect>) -> AuxEffectChain {
        AuxEffectChain { effects }
    }

    fn effect(id: &str, enabled: bool, kind: AuxEffectKind) -> AuxEffect {
        AuxEffect {
            id: id.into(),
            enabled,
            kind,
        }
    }

    fn eq(bands: &[(EqBandKind, f32)]) -> AuxEffectKind {
        AuxEffectKind::Equalizer {
            bands: bands
                .iter()
                .map(|&(kind, freq_hz)| EqBand {
                    kind,
                    freq_hz,
                    gain_db: 3.0,
                    q: 0.7,
                })
                .collect(),
        }
    }

    fn lsp() -> Plugins {
        Plugins {
            lsp: Some("/usr/lib/ladspa/lsp-plugins-ladspa.so".into()),
            fx: Some("/usr/lib/hako/libhako_fx.so".into()),
        }
    }

    fn gate_eq_compressor() -> AuxEffectChain {
        chain(vec![
            effect("gate", true, AuxEffectKind::default_gate()),
            effect(
                "eq",
                true,
                eq(&[(EqBandKind::HighPass, 80.0), (EqBandKind::Peaking, 1000.0)]),
            ),
            effect("compressor", true, AuxEffectKind::default_compressor()),
        ])
    }

    #[test]
    fn db_conversion() {
        assert!((db_to_gain(0.0) - 1.0).abs() < f32::EPSILON);
        assert!((db_to_gain(-20.0) - 0.1).abs() < 0.00001);
    }

    #[test]
    fn config_preserves_enabled_order_and_repeated_effects() {
        let config = generate_dsp_config(
            DSP,
            Some("sink\"name"),
            &chain(vec![
                effect("first-gate", true, AuxEffectKind::default_gate()),
                effect("disabled", false, AuxEffectKind::default_compressor()),
                effect("second-gate", true, AuxEffectKind::default_gate()),
            ]),
            256,
            &lsp(),
        )
        .unwrap();

        assert_eq!(config.matches("gate_stereo").count(), 2);
        assert!(!config.contains("compressor_stereo"));
        assert!(config.contains("output = \"fx0:Output L\" input = \"fx1:Input L\""));
        assert!(config.contains("output = \"fx0:Output R\" input = \"fx1:Input R\""));
        assert!(config.contains("inputs = [ \"fx0:Input L\" \"fx0:Input R\" ]"));
        assert!(config.contains("outputs = [ \"fx1:Output L\" \"fx1:Output R\" ]"));
        assert!(config.contains("node.name = \"Test_DSP\" media.class"));
        assert!(config.contains("node.target = \"sink\\\"name\""));
        // Both sides of the filter-chain request the latency setting.
        assert_eq!(config.matches("node.latency = \"256/48000\"").count(), 2);
        assert!(config.contains("plugin = \"/usr/lib/ladspa/lsp-plugins-ladspa.so\""));
        // Gate and compressor need the LSP library.
        let gate = chain(vec![effect("gate", true, AuxEffectKind::default_gate())]);
        assert!(generate_dsp_config(DSP, Some("t"), &gate, 256, &Plugins::default()).is_err());
        assert!(!config.contains("node.autoconnect"));

        // Untargeted (the latency test): nothing routes the playback side.
        let config = generate_dsp_config("x", None, &gate, 256, &lsp()).unwrap();
        assert!(!config.contains("node.target"));
        assert!(config.contains(
            "node.name = \"x_out\" node.autoconnect = false node.dont-reconnect = true node.dont-fallback = true node.passive = true"
        ));
    }

    #[test]
    fn config_maps_all_gate_and_compressor_params() {
        let config = generate_dsp_config(
            "Test",
            Some("target"),
            &chain(vec![
                effect(
                    "gate",
                    true,
                    AuxEffectKind::NoiseGate {
                        threshold_db: -20.0,
                        reduction_db: -40.0,
                        attack_ms: 2.0,
                        hold_ms: 30.0,
                        release_ms: 250.0,
                        detect_hpf_hz: 0.0,
                    },
                ),
                effect(
                    "compressor",
                    true,
                    AuxEffectKind::Compressor {
                        threshold_db: 0.0,
                        ratio: 4.0,
                        attack_ms: 10.0,
                        release_ms: 120.0,
                        knee_db: -20.0,
                        makeup_db: 20.0,
                    },
                ),
            ]),
            256,
            &lsp(),
        )
        .unwrap();

        assert!(config.contains(
            "control = { \"Curve threshold (G)\" = 0.1 \"Reduction (G)\" = 0.01 \"Attack (ms)\" = 2 \"Hold time (ms)\" = 30 \"Release (ms)\" = 250 \"Sidechain reactivity (ms)\" = 10 \"High-pass filter mode\" = 0 \"High-pass filter frequency (Hz)\" = 10 }"
        ));
        assert!(config.contains(
            "control = { \"Attack threshold (G)\" = 1 \"Ratio\" = 4 \"Attack time (ms)\" = 10 \"Release time (ms)\" = 120 \"Knee (G)\" = 0.1 \"Makeup gain (G)\" = 10 \"Sidechain reactivity (ms)\" = 10 }"
        ));
    }

    #[test]
    fn config_builds_stereo_biquad_chain_for_eq() {
        let config =
            generate_dsp_config(DSP, Some("target"), &gate_eq_compressor(), 256, &lsp()).unwrap();

        let order = [
            "gate_stereo",
            "name = \"fx1_b0_l\" label = \"bq_highpass\"",
            "name = \"fx1_b0_r\" label = \"bq_highpass\"",
            "name = \"fx1_b1_l\" label = \"bq_peaking\"",
            "name = \"fx1_b1_r\" label = \"bq_peaking\"",
            "compressor_stereo",
        ]
        .map(|needle| {
            config
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle}"))
        });
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(config.contains(
            "type = builtin name = \"fx1_b1_r\" label = \"bq_peaking\" control = { \"Freq\" = 1000 \"Q\" = 0.7 \"Gain\" = 3 }"
        ));
        for link in [
            "output = \"fx0:Output L\" input = \"fx1_b0_l:In\"",
            "output = \"fx0:Output R\" input = \"fx1_b0_r:In\"",
            "output = \"fx1_b0_l:Out\" input = \"fx1_b1_l:In\"",
            "output = \"fx1_b0_r:Out\" input = \"fx1_b1_r:In\"",
            "output = \"fx1_b1_l:Out\" input = \"fx2:Input L\"",
            "output = \"fx1_b1_r:Out\" input = \"fx2:Input R\"",
        ] {
            assert!(config.contains(link), "missing link {link}");
        }
        assert_eq!(config.matches("{ output = ").count(), 6);

        let eq_only = chain(vec![effect(
            "eq",
            true,
            eq(&[(EqBandKind::LowShelf, 100.0)]),
        )]);
        // EQ alone needs no LADSPA library.
        let config =
            generate_dsp_config(DSP, Some("target"), &eq_only, 128, &Plugins::default()).unwrap();
        assert!(config.contains("node.latency = \"128/48000\""));
        assert!(config.contains("inputs = [ \"fx0_b0_l:In\" \"fx0_b0_r:In\" ]"));
        assert!(config.contains("outputs = [ \"fx0_b0_l:Out\" \"fx0_b0_r:Out\" ]"));
        assert!(!config.contains("{ output = "));
    }

    #[test]
    fn config_rejects_invalid_or_empty_chain() {
        let config =
            |chain: &AuxEffectChain| generate_dsp_config(DSP, Some("t"), chain, 256, &lsp());
        assert!(config(&AuxEffectChain::default()).is_err());
        let disabled = chain(vec![effect("gate", false, AuxEffectKind::default_gate())]);
        assert!(config(&disabled).is_err());
        let empty_eq = chain(vec![effect("eq", true, eq(&[]))]);
        assert!(config(&empty_eq).is_err());
    }

    #[test]
    fn live_params_cover_every_control() {
        // The pairs as `pw-cli s <id> Props` used to get them.
        let pairs: String = effect_params(&gate_eq_compressor())
            .iter()
            .map(|(key, value)| format!(" \"{key}\" {value}"))
            .collect();
        let params = format!("{{ params = [{pairs} ] }}");
        assert!(params.starts_with("{ params = [ \"fx0:Curve threshold (G)\" "));
        assert!(params.ends_with(" ] }"));
        for key in [
            "\"fx0:Reduction (G)\" ",
            "\"fx0:Attack (ms)\" 1 ",
            "\"fx0:Hold time (ms)\" 5 ",
            "\"fx0:Release (ms)\" 150 ",
            "\"fx1_b0_l:Freq\" 80 ",
            "\"fx1_b0_r:Freq\" 80 ",
            "\"fx1_b1_l:Q\" 0.7 ",
            "\"fx1_b1_r:Gain\" 3 ",
            "\"fx2:Attack threshold (G)\" ",
            "\"fx2:Ratio\" 3 ",
            "\"fx2:Attack time (ms)\" 5 ",
            "\"fx2:Release time (ms)\" 150 ",
            "\"fx2:Knee (G)\" ",
            "\"fx2:Makeup gain (G)\" 1 ",
        ] {
            assert!(params.contains(key), "missing {key} in {params}");
        }
        // 8 gate + 2 bands * 2 channels * 3 + 7 compressor (incl. detector ports)
        assert_eq!(params.matches("\" ").count(), 27);
    }

    /// Every stage the UI offers, in menu order: `fx{i}` is `all()[i]`.
    fn every_stage() -> AuxEffectChain {
        let effects = AuxEffectKind::all()
            .into_iter()
            .enumerate()
            .map(|(i, kind)| effect(&format!("s{i}"), true, kind))
            .collect();
        chain(effects)
    }

    #[test]
    fn config_runs_every_fx_stage_on_hako_plugin() {
        let all = every_stage();
        let config = generate_dsp_config(DSP, Some("t"), &all, 256, &lsp()).unwrap();
        let mut fx_stages = 0;
        for (i, stage) in all.effects.iter().enumerate() {
            let Some((label, controls)) = stage.kind.fx_controls() else {
                continue;
            };
            fx_stages += 1;
            let controls: String = controls
                .iter()
                .map(|(port, value)| format!(" \"{port}\" = {value}"))
                .collect();
            let node = format!(
                "{{ type = ladspa name = \"fx{i}\" plugin = \"/usr/lib/hako/libhako_fx.so\" label = \"{label}\" control = {{{controls} }} }}"
            );
            assert!(config.contains(&node), "missing {node}");
            assert!(config.contains(&format!("\"fx{i}:In L\"")));
            assert!(config.contains(&format!("\"fx{i}:Out R\"")));
        }
        assert_eq!(fx_stages, 13);
        assert_eq!(
            config
                .matches("plugin = \"/usr/lib/hako/libhako_fx.so\"")
                .count(),
            fx_stages
        );
        assert!(config.contains("inputs = [ \"fx0:In L\" \"fx0:In R\" ]"));
        let no_fx = Plugins { fx: None, ..lsp() };
        assert!(generate_dsp_config(DSP, Some("t"), &all, 256, &no_fx).is_err());
    }

    #[test]
    fn live_params_cover_every_fx_control() {
        let all = every_stage();
        let params = effect_params(&all);
        let mut expected = 0;
        for (i, stage) in all.effects.iter().enumerate() {
            for (port, value) in stage.kind.fx_controls().map(|(_, c)| c).unwrap_or_default() {
                expected += 1;
                let key = format!("fx{i}:{port}");
                assert!(params.contains(&(key.clone(), value)), "missing {key}");
            }
        }
        assert!(expected > 13);
    }

    #[test]
    fn chains_need_only_the_libraries_their_enabled_stages_use() {
        let one = |enabled, kind| chain(vec![effect("s", enabled, kind)]);
        let reverb = AuxEffectKind::all()
            .into_iter()
            .find(|kind| kind.fx_label() == Some("reverb"))
            .unwrap();
        let fx_only = one(true, reverb.clone());
        assert!(needs(&fx_only, Plugin::Fx) && !needs(&fx_only, Plugin::Lsp));
        let gate_only = one(true, AuxEffectKind::default_gate());
        assert!(needs(&gate_only, Plugin::Lsp) && !needs(&gate_only, Plugin::Fx));
        let off = chain(vec![
            effect("gate", false, AuxEffectKind::default_gate()),
            effect("reverb", false, reverb),
            effect("eq", true, eq(&[(EqBandKind::Peaking, 1000.0)])),
        ]);
        assert!(!needs(&off, Plugin::Lsp) && !needs(&off, Plugin::Fx));
        // Nothing is looked up for a chain that loads no library.
        let plugins = plugins_for(&off).unwrap();
        assert_eq!((plugins.lsp, plugins.fx), (None, None));
    }

    #[test]
    fn node_picker_requires_exact_stereo_or_mono_ports() {
        let ports = [
            ("other", "capture_FL"),
            ("line", "capture_FL"),
            ("line", "capture_FR"),
            ("line", "capture_AUX"),
            ("mic", "capture_MONO"),
        ];
        let pick =
            |pattern, stereo, mono| pick_node(&ports, &Regex::new(pattern).unwrap(), stereo, mono);
        let capture = ["capture_FL", "capture_FR"];
        assert_eq!(pick("^line$", capture, None), Some(("line".into(), false)));
        assert_eq!(pick("^line$", PLAYBACK, None), None);
        // A half-stereo node is skipped for the next candidate.
        assert_eq!(
            pick("^(other|line)$", capture, None),
            Some(("line".into(), false))
        );
        // Mono sources only where the caller accepts them (AUX capture).
        assert_eq!(pick("^mic$", capture, None), None);
        assert_eq!(
            pick("^mic$", capture, Some("capture_MONO")),
            Some(("mic".into(), true))
        );
        assert_eq!(
            pick("^(line|mic)$", capture, Some("capture_MONO")),
            Some(("line".into(), false))
        );
    }

    #[test]
    fn mono_capture_feeds_both_channels() {
        assert_eq!(
            capture_links("mic", true, "sink"),
            [
                (
                    "mic:capture_MONO".to_string(),
                    "sink:playback_FL".to_string()
                ),
                (
                    "mic:capture_MONO".to_string(),
                    "sink:playback_FR".to_string()
                ),
            ]
        );
        assert_eq!(
            capture_links("line", false, "sink"),
            [
                (
                    "line:capture_FL".to_string(),
                    "sink:playback_FL".to_string()
                ),
                (
                    "line:capture_FR".to_string(),
                    "sink:playback_FR".to_string()
                ),
            ]
        );
    }

    #[test]
    fn config_string_escaping() {
        assert_eq!(pw_escape("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
        // SPA-JSON's own escapes for the whitespace it knows.
        assert_eq!(pw_escape("a\rb\tc"), "a\\rb\\tc");
        // Other control characters (NUL, BEL, ESC, DEL, C1) would end or
        // corrupt the string: dropped.
        assert_eq!(pw_escape("x\u{0}\u{7}\u{1b}[0m\u{7f}\u{85}y"), "x[0my");
        // Non-ASCII is UTF-8 inside the quotes, as is.
        assert_eq!(
            pw_escape("Mikrofon für Ünï 🎤 =}{[]"),
            "Mikrofon für Ünï 🎤 =}{[]"
        );
    }

    #[test]
    fn loopback_props_quote_values_with_spaces() {
        let (capture, playback) = loopback_props("Hako_Game", "hako Game", "alsa_output.x", 256);
        assert!(
            capture.contains("node.description=\"hako Game\""),
            "{capture}"
        );
        assert!(capture.contains("node.name=\"Hako_Game\""), "{capture}");
        assert!(capture.contains("node.latency=\"256/48000\""), "{capture}");
        assert_eq!(
            playback,
            "node.target=\"alsa_output.x\" node.latency=\"256/48000\""
        );
    }

    /// `pkill -f` matches the command line, arguments joined by spaces.
    fn command_line(command: &Command) -> String {
        std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn loopbacks_use_options_pipewire_0_3_48_has_and_orphans_match_by_node_name() {
        let game = loopback_command(CHATMIX_GAME, "hako Game", "alsa_output.x", 256);
        let chat = loopback_command(CHATMIX_CHAT, "hako Chat", "alsa_output.x", 256);
        // 0.3.48's getopt is "hVr:g:c:m:l:C:P:i:o:" (`-n` came in 0.3.52).
        let options: Vec<_> = game
            .get_args()
            .filter_map(|arg| arg.to_str()?.strip_prefix('-'))
            .collect();
        assert_eq!(options, ["i", "o"]);

        let pattern = Regex::new(&loopback_orphan_pattern(CHATMIX_GAME)).unwrap();
        assert!(pattern.is_match(&command_line(&game)));
        assert!(!pattern.is_match(&command_line(&chat)));
        // An older version's loopback (spawned with `-n`) is an orphan too.
        let mut old = Command::new("pw-loopback");
        old.args(["-n", CHATMIX_GAME]).args(game.get_args());
        assert!(pattern.is_match(&command_line(&old)));
    }

    #[test]
    fn parses_selected_alsa_card_only() {
        let props = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>()
        };
        let node = props(&[("api.alsa.card", "3"), ("device.id", "42")]);
        assert_eq!(alsa_card(&node).as_deref(), Some("3"));
        assert_eq!(alsa_card(&props(&[("device.id", "42")])), None);
        assert_eq!(alsa_card(&props(&[("api.alsa.card", "hw:3")])), None);
        assert_eq!(
            alsa_card(&props(&[("alsa.card", "1")])).as_deref(),
            Some("1")
        );
    }

    // amixer output of a Realtek ALC897 (HD-Audio Generic), 2026-11-13.
    const SCONTROLS: &str = "Simple mixer control 'Master',0\nSimple mixer control 'Front Mic',0\nSimple mixer control 'Line',0\nSimple mixer control 'Capture',0\nSimple mixer control 'Capture',1\nSimple mixer control 'Input Source',0\nSimple mixer control 'Input Source',1\nSimple mixer control 'Rear Mic',0\n";
    const INPUT_SOURCE: &str = "Simple mixer control 'Input Source',0\n  Capabilities: cenum\n  Items: 'Rear Mic' 'Front Mic' 'Line'\n  Item0: 'Rear Mic'\n";
    const CAPTURE: &str = "Simple mixer control 'Capture',0\n  Capabilities: cvolume cswitch\n  Capture channels: Front Left - Front Right\n  Limits: Capture 0 - 63\n  Front Left: Capture 30 [48%] [5.25dB] [on]\n  Front Right: Capture 30 [48%] [5.25dB] [on]\n";
    /// A USB headset: no input selection, no capture level.
    const USB_SCONTROLS: &str = "Simple mixer control 'PCM',0\nSimple mixer control 'Mic',0\n";
    /// A card whose "Capture" is only an on/off switch.
    const SWITCH_SCONTROLS: &str =
        "Simple mixer control 'Mic',0\nSimple mixer control 'Capture',0\n";
    const SWITCH_CAPTURE: &str = "Simple mixer control 'Capture',0\n  Capabilities: cswitch cswitch-joined\n  Capture channels: Mono\n  Mono: Capture [on]\n";

    thread_local! {
        /// `amixer` calls of this test thread: `card args...`.
        pub(super) static AMIXER: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
        /// `sset` fails while set.
        pub(crate) static SSET_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// `amixer` for unit tests: card 7 is the ALC897 above, card 8 the USB
    /// headset; every call is recorded, `sset` succeeds (unless `SSET_FAILS`).
    pub(crate) fn fake_amixer(card: &str, args: &[&str]) -> Result<String> {
        AMIXER.with(|calls| {
            calls
                .borrow_mut()
                .push(format!("{card} {}", args.join(" ")))
        });
        match (card, args) {
            ("7", ["scontrols"]) => Ok(SCONTROLS.into()),
            ("7", ["sget", "Input Source"]) => Ok(INPUT_SOURCE.into()),
            ("6" | "7", ["sget", "Capture"]) => Ok(CAPTURE.into()),
            ("8", ["scontrols"]) => Ok(USB_SCONTROLS.into()),
            ("4", ["scontrols"]) => Ok(SWITCH_SCONTROLS.into()),
            ("4", ["sget", "Capture"]) => Ok(SWITCH_CAPTURE.into()),
            (_, ["sset", ..]) if SSET_FAILS.get() => bail!("amixer: card {card} is busy"),
            ("3", ["sset", "Input Source", _]) => Ok(INPUT_SOURCE.into()),
            (_, ["sset", "Input Source", item]) => Ok(format!("Item0: '{item}'")),
            (_, ["sset", ..]) => Ok(String::new()),
            _ => bail!("amixer: no such card {card}"),
        }
    }

    pub(crate) fn amixer_calls() -> Vec<String> {
        AMIXER.with(|calls| std::mem::take(&mut *calls.borrow_mut()))
    }

    #[test]
    fn the_cards_capture_level_is_read_once_then_follows_our_writes() {
        assert_eq!(parse_percent(CAPTURE), Some(48));
        assert_eq!(parse_percent(INPUT_SOURCE), None);
        assert_eq!(parse_percent("  Mono: Capture 9 [300%] [on]"), None);
        // Card 6 is only this test's (the cache is per process).
        assert_eq!(capture_level("line-a", "6"), Some(48));
        set_capture_percent("6", 20).unwrap();
        assert_eq!(capture_level("line-a", "6"), Some(20));
        assert_eq!(capture_level("line-a", "9"), None, "no such card");
        amixer_calls();
        // Another device under that card number (a replug) is read afresh.
        assert_eq!(capture_level("line-b", "6"), Some(48));
        assert_eq!(amixer_calls(), ["6 sget Capture"]);
        // A failed read is not repeated on every status read, only once
        // its retry time has come.
        assert_eq!(capture_level("line-a", "9"), None);
        assert!(amixer_calls().is_empty());
        let key = ("line-a".to_string(), "9".to_string());
        card_levels().get_mut(&key).unwrap().1 = Some(Instant::now());
        assert_eq!(capture_level("line-a", "9"), None);
        assert_eq!(amixer_calls(), ["9 sget Capture"]);
    }

    #[test]
    fn chunk_bytes_honours_the_offset_within_the_data() {
        let data = [0u8, 1, 2, 3, 4, 5, 6, 7];
        assert_eq!(chunk_bytes(&data, 2, 4), [2, 3, 4, 5]);
        assert_eq!(chunk_bytes(&data, 6, 4), [6, 7], "size clamped");
        assert!(chunk_bytes(&data, 9, 4).is_empty(), "offset past the end");
        assert!(chunk_bytes(&data, u32::MAX, u32::MAX).is_empty());
    }

    #[test]
    fn amixer_output_gives_input_sources_and_capture() {
        assert!(has_control(SCONTROLS, "Input Source"));
        assert!(has_control(SCONTROLS, "Capture"));
        assert!(!has_control(SCONTROLS, "Input"), "whole names only");
        assert!(!has_control(USB_SCONTROLS, "Capture"));
        assert_eq!(enum_items(INPUT_SOURCE), ["Rear Mic", "Front Mic", "Line"]);
        assert!(enum_items("Simple mixer control 'Capture',0\n").is_empty());
        assert_eq!(current_input_source("7").unwrap(), "Rear Mic");
        assert!(set_input_source("3", "Line").is_err(), "still on Rear Mic");

        assert_eq!(
            card_capture_controls("7").unwrap(),
            (
                vec!["Rear Mic".into(), "Front Mic".into(), "Line".into()],
                true
            )
        );
        assert_eq!(card_capture_controls("8").unwrap(), (Vec::new(), false));
        assert_eq!(card_capture_controls("4").unwrap(), (Vec::new(), false));
        assert!(has_volume(CAPTURE));
        assert!(has_volume("  Capabilities: volume volume-joined switch\n"));
        assert!(!has_volume(SWITCH_CAPTURE));
        amixer_calls();
        // Card ids are numbers, nothing else reaches amixer.
        for bad in ["", "hw:2", "-1", "2 3", "1234"] {
            assert!(card_capture_controls(bad).is_err(), "{bad:?}");
            assert!(set_input_source(bad, "Line").is_err());
        }
        assert!(amixer_calls().is_empty());
        set_capture_percent("7", 130).unwrap();
        set_input_source("7", "Rear Mic").unwrap();
        assert_eq!(
            amixer_calls(),
            ["7 sset Capture 100%", "7 sset Input Source Rear Mic"]
        );
    }

    #[test]
    fn effect_topology_ignores_parameter_only_changes() {
        let current = gate_eq_compressor();
        let mut changed = current.clone();
        changed.effects[0].kind = AuxEffectKind::NoiseGate {
            threshold_db: -30.0,
            reduction_db: -20.0,
            attack_ms: 3.0,
            hold_ms: 100.0,
            release_ms: 400.0,
            detect_hpf_hz: 150.0,
        };
        if let AuxEffectKind::Equalizer { bands } = &mut changed.effects[1].kind {
            bands[0].freq_hz = 120.0;
            bands[1].gain_db = -6.0;
            bands[1].q = 2.0;
        }
        assert!(same_effect_topology(&current, &changed));

        let mut band_kind = current.clone();
        if let AuxEffectKind::Equalizer { bands } = &mut band_kind.effects[1].kind {
            bands[1].kind = EqBandKind::LowShelf;
        }
        assert!(!same_effect_topology(&current, &band_kind));

        let mut band_count = current.clone();
        if let AuxEffectKind::Equalizer { bands } = &mut band_count.effects[1].kind {
            bands.pop();
        }
        assert!(!same_effect_topology(&current, &band_count));

        changed.effects.swap(0, 1);
        assert!(!same_effect_topology(&current, &changed));

        // A bypassed stage leaves the graph.
        let mut bypassed = current.clone();
        bypassed.effects[0].enabled = false;
        assert!(!same_effect_topology(&current, &bypassed));

        // Another kind under the same id is another plugin.
        let pick = |pick: fn(&AuxEffectKind) -> bool| {
            let mut chain = current.clone();
            chain.effects[0].kind = AuxEffectKind::all().into_iter().find(pick).unwrap();
            chain
        };
        let reverb = pick(|k| matches!(k, AuxEffectKind::Reverb { .. }));
        let delay = pick(|k| matches!(k, AuxEffectKind::Delay { .. }));
        assert!(same_effect_topology(&reverb, &reverb.clone()));
        assert!(!same_effect_topology(&reverb, &delay));
    }

    #[test]
    fn reap_exited_keeps_running_child() {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let mut slot = Some(child);
        reap_exited(&mut slot);
        assert!(slot.is_some(), "running child must not be dropped");
        if let Some(ref mut c) = slot {
            let _ = c.kill();
            let _ = c.wait();
        }
        reap_exited(&mut slot);
        assert!(slot.is_none(), "exited child must be reaped");
    }

    #[test]
    fn owned_child_outlives_the_thread_that_asked() {
        let mut child = std::thread::spawn(|| {
            let mut command = Command::new("sleep");
            command.arg("30");
            spawn_owned(command).expect("spawn sleep")
        })
        .join()
        .unwrap();
        // The death signal is sent a moment after the thread is joinable.
        std::thread::sleep(Duration::from_millis(200));
        let running = child.try_wait().unwrap().is_none();
        let _ = stop_child(&mut child);
        assert!(running, "killed when the spawning thread exited");
    }

    #[test]
    fn owned_child_gets_a_death_signal() {
        let mut command = Command::new("python3");
        command
            .args([
                "-c",
                "import ctypes; s = ctypes.c_int(); \
                 ctypes.CDLL(None).prctl(2, ctypes.byref(s)); print(s.value)",
            ])
            .stdout(Stdio::piped());
        let Ok(child) = spawn_owned(command) else {
            return eprintln!("no python3: PR_GET_PDEATHSIG not checked");
        };
        let out = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "15");
    }

    #[test]
    fn commands_are_killed_at_the_timeout() {
        let t0 = std::time::Instant::now();
        let err =
            output_within(Command::new("sleep").arg("5"), Duration::from_millis(100)).unwrap_err();
        assert!(err.to_string().contains("did not finish"), "{err}");
        assert!(t0.elapsed() < Duration::from_secs(2));
        let out = output_within(Command::new("echo").arg("hi"), Duration::from_secs(5)).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"hi\n");
    }

    #[test]
    fn a_default_the_user_picked_is_kept() {
        assert!(user_moved_default("Hako_Game", true, Some("hdmi")));
        assert!(!user_moved_default("Hako_Game", true, Some("Hako_Game")));
        assert!(!user_moved_default("Hako_Game", false, Some("hdmi")));
        assert!(!user_moved_default("Hako_Game", true, None));
    }

    #[test]
    fn a_released_default_goes_back_to_the_sessions() {
        let s = |n: &str| Some(n.to_string());
        let mut defaults = DefaultState::default();
        defaults.claim(DefaultOwner::ChatMix, "game".into(), s("speakers"));
        assert_eq!(defaults.held(), Some("game"));
        assert_eq!(defaults.release(DefaultOwner::ChatMix), Some(s("speakers")));
        defaults.restored();
        assert_eq!(defaults.release(DefaultOwner::ChatMix), None);
        defaults.claim(DefaultOwner::ChatMix, "game".into(), s("hdmi"));
        assert_eq!(defaults.restore(), s("hdmi"));
        assert_eq!(defaults.held(), None);
    }

    /// After a crash WirePlumber keeps `Hako_Game` as the configured default:
    /// it is no original to go back to (the server picks a fallback).
    #[test]
    fn hakos_own_sink_is_never_the_original() {
        let s = |n: &str| Some(n.to_string());
        for original in ["game", CHATMIX_GAME, CHATMIX_CHAT, "hako_in_music"] {
            let mut defaults = DefaultState::default();
            defaults.claim(DefaultOwner::ChatMix, "game".into(), s(original));
            assert_eq!(
                defaults.release(DefaultOwner::ChatMix),
                Some(None),
                "{original}"
            );
        }
    }

    #[test]
    fn an_original_whose_restore_failed_is_kept() {
        let s = |n: &str| Some(n.to_string());
        let mut defaults = DefaultState::default();
        defaults.claim(DefaultOwner::ChatMix, "game".into(), s("speakers"));
        // Restoring "speakers" failed: no `restored`.
        assert_eq!(defaults.release(DefaultOwner::ChatMix), Some(s("speakers")));
        assert_eq!(defaults.held(), None);
        // A new claim does not take the fallback the server picked meanwhile.
        defaults.claim(DefaultOwner::ChatMix, "game".into(), s("hdmi"));
        assert_eq!(defaults.release(DefaultOwner::ChatMix), Some(s("speakers")));
        defaults.restored();
        assert_eq!(defaults.restore(), None);
    }

    /// A release whose restore failed is retried until a new claim or the
    /// kill-switch takes over.
    #[test]
    fn a_failed_restore_stays_pending_until_claimed_or_reset() {
        let later = Instant::now() + RESTORE_RETRY;
        let pending = || Some(("game".to_string(), Restore::To("speakers".into()), later));
        let mut defaults = DefaultState {
            pending: pending(),
            ..DefaultState::default()
        };
        defaults.claim(DefaultOwner::ChatMix, "game".into(), None);
        assert_eq!(defaults.pending, None);
        defaults.pending = pending();
        defaults.restore();
        assert_eq!(defaults.pending, None);
        // Nothing pending: no PipeWire call.
        retry_restore(&mut defaults);
        assert_eq!(defaults.pending, None);
        // Not due yet: no PipeWire call either, still pending.
        defaults.pending = pending();
        retry_restore(&mut defaults);
        assert_eq!(defaults.pending, pending());
    }

    thread_local! {
        /// `default.configured.audio.sink` as unit tests see it.
        pub(super) static CONFIGURED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
        /// The persisted original default, if a test wants one.
        pub(super) static ORIGINAL_FILE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    /// The configured default (what the user chose, present or not) is the
    /// original; hako's own, left by a crash, is replaced by the persisted one.
    #[test]
    fn the_original_is_the_configured_default_or_what_a_crash_left() {
        let s = |n: &str| Some(n.to_string());
        assert_eq!(original_default(Some("bt"), s("old")), s("bt"));
        assert_eq!(original_default(Some(CHATMIX_GAME), s("bt")), s("bt"));
        assert_eq!(original_default(Some(CHATMIX_GAME), None), None);
        assert_eq!(original_default(None, s("bt")), None);

        assert_eq!(
            restore_target(s("bt"), Some(CHATMIX_GAME), s("x")),
            Some(Restore::To("bt".into()))
        );
        // No original: hako's sink is not left configured.
        assert_eq!(
            restore_target(None, Some(CHATMIX_GAME), None),
            Some(Restore::Clear)
        );
        assert_eq!(
            restore_target(None, Some(CHATMIX_GAME), s("bt")),
            Some(Restore::To("bt".into()))
        );
        assert_eq!(
            restore_target(None, Some(CHATMIX_GAME), s(CHATMIX_CHAT)),
            Some(Restore::Clear)
        );
        // The user's own pick (or none) stands.
        assert_eq!(restore_target(None, Some("speakers"), s("bt")), None);
        assert_eq!(restore_target(None, None, s("bt")), None);
    }

    #[test]
    fn a_default_the_user_moved_away_is_not_claimed_again() {
        assert!(user_moved_claim(Some(CHATMIX_GAME), Some("hdmi")));
        assert!(!user_moved_claim(Some(CHATMIX_GAME), Some(CHATMIX_GAME)));
        assert!(!user_moved_claim(None, Some("hdmi")));
        assert!(!user_moved_claim(Some(CHATMIX_GAME), None));

        // A held claim is kept as it is: no PipeWire call is made (claiming
        // a sink that does not exist would fail).
        const GAME: &str = "hako-test-no-such-game";
        CONFIGURED.with(|c| *c.borrow_mut() = Some("hdmi".into()));
        let mut defaults = DefaultState::default();
        defaults.claim(DefaultOwner::ChatMix, GAME.into(), None);
        claim_default(&mut defaults, DefaultOwner::ChatMix, GAME).unwrap();
        assert_eq!(defaults.held(), Some(GAME));
        CONFIGURED.with(|c| *c.borrow_mut() = None);
    }

    #[test]
    fn an_explicit_pick_survives_a_mixer_sink_that_is_already_gone() {
        CONFIGURED.with(|c| *c.borrow_mut() = Some("hdmi".into()));
        let mut defaults = DefaultState::default();
        defaults.claim(
            DefaultOwner::ChatMix,
            CHATMIX_GAME.into(),
            Some("speakers".into()),
        );
        release_default(&mut defaults, DefaultOwner::ChatMix).unwrap();
        assert!(defaults.pending.is_none() && defaults.session_original.is_none());
        defaults.pending = Some((
            CHATMIX_GAME.into(),
            Restore::To("speakers".into()),
            Instant::now(),
        ));
        retry_restore(&mut defaults);
        assert!(defaults.pending.is_none());
        CONFIGURED.with(|c| *c.borrow_mut() = None);
    }

    #[test]
    fn the_original_default_is_persisted_until_released() {
        let dir = std::env::temp_dir().join(format!("hako-default-test-{}", std::process::id()));
        let file = dir.join("hako/default-sink");
        ORIGINAL_FILE.with(|f| *f.borrow_mut() = Some(file.clone()));
        assert_eq!(load_original(), None);
        persist_original(Some("bluez_output.headphones"));
        assert_eq!(load_original().as_deref(), Some("bluez_output.headphones"));
        persist_original(Some("speakers"));
        assert_eq!(load_original().as_deref(), Some("speakers"));
        persist_original(None);
        assert!(!file.exists());
        persist_original(None);

        // Let go with nothing to restore (the user's own default stands):
        // the file goes too.
        persist_original(Some("speakers"));
        let mut defaults = DefaultState::default();
        defaults.claim(DefaultOwner::ChatMix, "hako-test-no-such-sink".into(), None);
        release_default(&mut defaults, DefaultOwner::ChatMix).unwrap();
        assert_eq!(defaults.held(), None);
        assert!(!file.exists());
        ORIGINAL_FILE.with(|f| *f.borrow_mut() = None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_device_file_with_the_old_line_in_on_counts() {
        let root = std::env::temp_dir().join(format!("hako-line-in-test-{}", std::process::id()));
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root: root.clone(),
        };
        assert!(!legacy_line_in_on(&paths), "no devices dir");
        let save = |pid, on| {
            let mut settings = hako_core::SettingsMap::new();
            hako_core::merge_setting(
                &mut settings,
                SettingKey::AuxEnabled,
                hako_core::SettingValue::Bool(on),
            );
            hako_core::save_device_settings(&paths, 0x1038, pid, &settings).unwrap();
        };
        save(0x12e0, false);
        std::fs::write(paths.devices_dir.join("notes.toml"), "aux_enabled = true").unwrap();
        assert!(!legacy_line_in_on(&paths));
        save(0x12e5, true);
        assert!(legacy_line_in_on(&paths));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn chatmix_that_does_not_come_back_lets_go_of_the_default() {
        let audio = AudioService::new();
        audio.hand_over(true).unwrap();
        // The mixer's `Hako_Game` held the default (original unknown: no
        // PipeWire call is needed to let go).
        audio
            .state()
            .defaults
            .claim(DefaultOwner::ChatMix, CHATMIX_GAME.into(), None);
        // No ChatMix sink was parked: ChatMix does not come back.
        audio.hand_over(false).unwrap();
        assert_eq!(audio.state().defaults.held(), None);
    }

    #[test]
    fn every_chatmix_sink_pattern_says_why_it_failed() {
        let audio = AudioService::new();
        // Bad regexes fail before any PipeWire lookup.
        let error = audio.ensure_chatmix(&["(first", "[second"]).unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("(first") && error.contains("[second"),
            "{error}"
        );
        assert!(audio.ensure_chatmix(&[]).is_err());
    }

    #[test]
    fn only_new_background_errors_reach_the_hook() {
        let audio = AudioService::new();
        let got = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        audio.on_error(move |m| sink.lock().unwrap().push(m));
        let background = |chatmix: Option<&str>| {
            let mut state = audio.state();
            state.chatmix_error = chatmix.map(str::to_owned);
            audio.report(&mut state);
        };

        background(Some("no sink"));
        background(Some("no sink"));
        background(None);
        background(Some("no sink"));
        assert_eq!(
            *got.lock().unwrap(),
            ["ChatMix: no sink", "ChatMix: no sink"]
        );
    }

    thread_local! {
        pub(super) static PKILLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn only_the_kill_switch_sweeps_other_processes() {
        let pkills = || PKILLS.with(std::cell::Cell::get);
        let audio = AudioService::new();
        let _ = audio.destroy_chatmix();
        drop(audio);
        assert_eq!(
            pkills(),
            0,
            "teardown of an instance signalled other processes"
        );

        let audio = AudioService::new();
        // ChatMix's two loopbacks, an old line-in DSP, the mixer's strips.
        audio.kill_orphans();
        assert_eq!(pkills(), 4);
        // The kill-switch needs PipeWire only to restore a default it holds.
        let _ = audio.reset_all();
        assert_eq!(pkills(), 8);
        drop(audio);
        assert_eq!(pkills(), 8);
    }

    #[test]
    fn the_mixer_takes_the_dial_and_holds_chatmix_back() {
        let audio = AudioService::new();
        let dial = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = dial.clone();
        audio.on_dial(move |game, chat| seen.lock().unwrap().push((game, chat)));
        // Not handed over: the dial is only remembered (no ChatMix is up).
        audio.set_chatmix_volumes(0.3, 1.0).unwrap();
        assert!(dial.lock().unwrap().is_empty());
        assert_eq!(audio.chatmix_dial(), (0.3, 1.0));
        // Not a dial position: silent, never NaN volumes.
        audio.set_chatmix_volumes(f32::NAN, f32::INFINITY).unwrap();
        assert_eq!(audio.chatmix_dial(), (0.0, 0.0));

        audio.hand_over(true).unwrap();
        // ChatMix is not built (no PipeWire lookup happens).
        assert!(audio.ensure_chatmix(&["no such sink"]).is_ok());
        assert!(!audio.chatmix_active() && audio.healthy());
        audio.set_chatmix_volumes(0.5, 2.0).unwrap();
        assert_eq!(*dial.lock().unwrap(), [(0.5, 1.0)]);
        assert_eq!(audio.chatmix_dial(), (0.5, 1.0));

        audio.hand_over(false).unwrap();
        audio.set_chatmix_volumes(0.7, 0.7).unwrap();
        assert_eq!(dial.lock().unwrap().len(), 1, "the dial is ChatMix's again");
    }

    #[test]
    fn status_reads_never_wait_for_audio_work() {
        let audio = AudioService::new();
        let busy = audio.state();
        assert!(!audio.chatmix_active());
        assert!(audio.healthy());
        drop(busy);
        // Nothing is up, so a new latency rebuilds nothing.
        assert!(audio.set_latency(128).is_ok());
    }

    #[test]
    fn a_poisoned_audio_lock_is_said_once() {
        let audio = AudioService::new();
        std::thread::scope(|s| {
            let _ = s
                .spawn(|| {
                    let _held = audio.state.lock();
                    panic!("poisoned on purpose");
                })
                .join();
        });
        // A status read recovers it (and does not wait on its own lock).
        assert!(!audio.healthy());
        assert!(!audio.state.is_poisoned());
        // The next call's own result replaces it for good.
        audio.destroy_chatmix().unwrap();
        assert!(audio.healthy());
    }

    #[test]
    fn a_failed_default_claim_is_retried_while_wanted() {
        let audio = AudioService::new();
        let later = Instant::now() + RESTORE_RETRY;
        {
            let mut state = audio.state();
            state.claim_retry = Some(later);
            // Not due yet: no PipeWire call.
            retry_claim(&mut state);
            assert_eq!(state.claim_retry, Some(later));
            // Due, but neither ChatMix nor the mixer's `Hako_Game` is up.
            state.claim_retry = Some(Instant::now());
            retry_claim(&mut state);
            assert_eq!(state.claim_retry, None);

            // The mixer's `Hako_Game` is up and its claim failed.
            state.handed_over = true;
            state.mixer_game = true;
            state.claim_retry = Some(later);
            // Held, so that the user's own pick ends it without a PipeWire call.
            state
                .defaults
                .claim(DefaultOwner::ChatMix, CHATMIX_GAME.into(), None);
        }
        // Turning the preference on again tries it at once, not a no-op.
        CONFIGURED.with(|c| *c.borrow_mut() = Some("hdmi".into()));
        audio.set_chatmix_default(true).unwrap();
        CONFIGURED.with(|c| *c.borrow_mut() = None);
        let mut state = audio.state();
        assert_eq!(state.claim_retry, None);
        state.defaults.restore();
    }

    #[test]
    fn volumes_follow_the_wpctl_curve() {
        for (linear, expected) in [
            (0.5, 0.125),
            (0.25, 0.015625),
            (0.8, 0.512),
            (1.0, 1.0),
            (0.0, 0.0),
            (0.123, 0.001860867),
            // Rounded to the 3 decimals hako passed to wpctl.
            (0.12345, 0.001860867),
            (1.5, 1.0),
            (-1.0, 0.0),
        ] {
            let got = wpctl_volume(linear);
            assert!(
                (got - expected).abs() < 1e-6,
                "{linear}: {got} != {expected}"
            );
        }
    }

    #[test]
    fn latency_is_samples_at_48k() {
        assert_eq!(node_latency(128), "128/48000");
        assert_eq!(node_latency(512), "512/48000");
    }

    #[test]
    fn lsp_is_found_on_ladspa_path_first() {
        let root = std::env::temp_dir().join(format!("hako-ladspa-test-{}", std::process::id()));
        let (empty, with_lsp) = (root.join("empty"), root.join("lsp"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&with_lsp).unwrap();
        std::fs::write(with_lsp.join(LSP_LADSPA), b"").unwrap();

        let path = std::env::join_paths([&empty, &with_lsp]).unwrap();
        let dirs = ladspa_dirs(Some(&path));
        assert_eq!(dirs[..2], [empty.clone(), with_lsp.clone()]);
        assert_eq!(dirs[2..], LADSPA_DIRS.map(PathBuf::from));
        assert_eq!(
            find_library(&dirs, LSP_LADSPA),
            Some(with_lsp.join(LSP_LADSPA))
        );
        assert_eq!(find_library(std::slice::from_ref(&empty), LSP_LADSPA), None);
        // Empty entries (`::`) are no directory.
        assert_eq!(ladspa_dirs(Some(OsStr::new("::"))).len(), LADSPA_DIRS.len());
        assert_eq!(ladspa_dirs(None).len(), LADSPA_DIRS.len());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fx_library_is_found_next_to_the_executable_first() {
        assert_eq!(
            fx_dirs(Path::new("/usr/bin/hakod")),
            [PathBuf::from("/usr/bin"), PathBuf::from("/usr/lib/hako")]
        );
        let root = std::env::temp_dir().join(format!("hako-fx-test-{}", std::process::id()));
        let (bin, lib) = (root.join("bin"), root.join("lib/hako"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&lib).unwrap();
        let dirs = fx_dirs(&bin.join("hakod"));
        assert_eq!(dirs, [bin.clone(), lib.clone()]);
        assert_eq!(find_library(&dirs, FX_LADSPA), None);
        std::fs::write(lib.join(FX_LADSPA), b"").unwrap();
        assert_eq!(find_library(&dirs, FX_LADSPA), Some(lib.join(FX_LADSPA)));
        std::fs::write(bin.join(FX_LADSPA), b"").unwrap();
        assert_eq!(find_library(&dirs, FX_LADSPA), Some(bin.join(FX_LADSPA)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A `pw-loopback` sink named `name` whose playback side links nowhere.
    struct TestSink(Child);

    impl TestSink {
        fn spawn(name: &str) -> Self {
            let child = Command::new("pw-loopback")
                .args([
                    "-i",
                    &format!("media.class=Audio/Sink node.name=\"{name}\""),
                    "-o",
                    &format!("node.name=\"{name}-out\" node.autoconnect=false"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn pw-loopback");
            let mut sink = Self(child);
            let ready = engine()
                .unwrap()
                .wait_for(NODE_WAIT, |graph| {
                    ensure_running(&mut sink.0, name)?;
                    Ok(graph.has_ports(name, Direction::In, &PLAYBACK))
                })
                .unwrap();
            assert!(ready, "{name} did not appear");
            sink
        }
    }

    impl Drop for TestSink {
        fn drop(&mut self) {
            let _ = stop_child(&mut self.0);
        }
    }

    /// `info.params.Props` of the node named `name`, from `pw-dump`.
    pub(crate) fn dumped_props(name: &str) -> Vec<serde_json::Value> {
        let dump = run_cmd("pw-dump", &[]).unwrap();
        let objects: Vec<serde_json::Value> = serde_json::from_str(&dump).unwrap();
        let node = objects
            .iter()
            .find(|o| o["info"]["props"]["node.name"] == name)
            .unwrap_or_else(|| panic!("{name} not in pw-dump"));
        node["info"]["params"]["Props"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    #[ignore = "needs a running PipeWire session"]
    fn live_engine_sees_the_graph() {
        let engine = engine().unwrap();
        engine.with_graph(|graph| {
            assert!(graph.connected);
            assert!(graph.nodes.values().any(|n| n.media_class == "Audio/Sink"));
            assert!(!graph.ports.is_empty());
            assert!(graph.default_sink.is_some(), "default metadata not bound");
        });
        let sink = current_default_sink().unwrap();
        assert!(resolve_node_id(&sink).is_ok());
    }

    #[test]
    #[ignore = "needs a running PipeWire session"]
    fn live_links_are_owned_and_synchronous() {
        let (_a, _b) = (
            TestSink::spawn("hako-test-a"),
            TestSink::spawn("hako-test-b"),
        );
        let engine = engine().unwrap();
        let pair = ("hako-test-a:monitor_FL", "hako-test-b:playback_FL");
        let present = |linked: bool| {
            engine
                .wait_for(Duration::from_secs(2), |graph| {
                    let names = graph.link_names();
                    Ok(names.contains(&(pair.0.into(), pair.1.into())) == linked)
                })
                .unwrap()
        };

        let (out, inp) = engine
            .with_graph(|graph| {
                graph_port(graph, pair.0, Direction::Out).zip(graph_port(
                    graph,
                    pair.1,
                    Direction::In,
                ))
            })
            .unwrap();
        let link = engine.link(out, inp).unwrap();
        let id = link.id;
        assert!(present(true));
        let synced = engine
            .wait_for(Duration::from_secs(2), |graph| {
                Ok(graph
                    .links
                    .get(&id)
                    .is_some_and(|l| l.props.contains_key("object.id")))
            })
            .unwrap();
        assert!(synced, "no link info");
        engine.with_graph(|graph| {
            assert_ne!(
                graph.links[&id].props.get("link.async").map(String::as_str),
                Some("true")
            );
        });

        drop(link);
        assert!(present(false), "link outlived its handle");
    }

    #[test]
    #[ignore = "needs a running PipeWire session"]
    fn live_volume_matches_wpctl() {
        let _sink = TestSink::spawn("hako-test-volume");
        let id = resolve_node_id("hako-test-volume").unwrap();
        let mut volumes = None;
        for _ in 0..20 {
            // Re-applied: WirePlumber restores a stored volume onto a node
            // that just appeared, racing the first write.
            set_node_volume(id, 0.5).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            volumes = dumped_props("hako-test-volume")
                .iter()
                .find_map(|p| p.get("channelVolumes").cloned());
            if volumes == Some(serde_json::json!([0.125, 0.125])) {
                break;
            }
        }
        assert_eq!(volumes, Some(serde_json::json!([0.125, 0.125])));
    }

    #[test]
    #[ignore = "needs a running PipeWire session"]
    fn live_dsp_parameters_update() {
        const SINK: &str = "hako-test-dsp";
        let chain = |gain_db| {
            let mut chain = chain(vec![effect(
                "eq",
                true,
                eq(&[(EqBandKind::Peaking, 1000.0)]),
            )]);
            if let AuxEffectKind::Equalizer { bands } = &mut chain.effects[0].kind {
                bands[0].gain_db = gain_db;
            }
            chain
        };
        // Unlinked and suspended, filter-chain reports every control as 0:
        // always-process keeps it running (on the dummy driver).
        let config = generate_dsp_config(
            SINK,
            Some("hako-test-nowhere"),
            &chain(3.0),
            256,
            &Plugins::default(),
        )
        .unwrap()
        .replace("node.passive = true", "node.autoconnect = false")
        .replace("node.latency", "node.always-process = true node.latency");
        let path = std::env::temp_dir().join(format!("hako-test-dsp-{}.conf", std::process::id()));
        std::fs::write(&path, config).unwrap();
        let mut child = Command::new("pipewire")
            .arg("-c")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let gain_becomes = |want: f64| {
            let mut gain = None;
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(100));
                gain = dumped_props(SINK).iter().find_map(|p| {
                    let params = p.get("params")?.as_array()?;
                    let at = params.iter().position(|v| v == "fx0_b0_l:Gain")?;
                    params.get(at + 1)?.as_f64()
                });
                if gain == Some(want) {
                    break;
                }
            }
            gain
        };
        let configured = engine()
            .unwrap()
            .wait_for(NODE_WAIT, |graph| {
                ensure_running(&mut child, SINK)?;
                Ok(graph.has_ports(SINK, Direction::In, &PLAYBACK))
            })
            .and_then(|up| {
                anyhow::ensure!(up, "{SINK} did not appear");
                Ok(gain_becomes(3.0))
            });
        let updated = configured.is_ok().then(|| {
            let id = resolve_node_id(SINK).unwrap();
            let pod = engine::params_pod(&effect_params(&chain(-4.5))).unwrap();
            engine().unwrap().set_props(id, pod).unwrap();
            gain_becomes(-4.5)
        });
        let _ = stop_child(&mut child);
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            configured.unwrap(),
            Some(3.0),
            "configured gain not reported"
        );
        assert_eq!(updated.flatten(), Some(-4.5));
    }

    #[test]
    #[ignore = "needs a running PipeWire session and a built hako-fx"]
    fn live_fx_stages_load_and_update() {
        const SINK: &str = "hakotest_fx";
        // A test binary sits somewhere below the cargo-built library.
        let exe = std::env::current_exe().unwrap();
        let fx = exe
            .ancestors()
            .find_map(|dir| find_library(&[dir.to_path_buf()], FX_LADSPA))
            .expect("build hako-fx first (cargo build -p hako-fx)");
        let chain = |mix_pct| {
            let mut chain = chain(
                AuxEffectKind::all()
                    .into_iter()
                    .filter(|kind| matches!(kind.fx_label(), Some("robot" | "reverb" | "delay")))
                    .enumerate()
                    .map(|(i, kind)| effect(&format!("s{i}"), true, kind))
                    .collect(),
            );
            for (param, value) in chain.effects[1].kind.fx_params_mut() {
                if param.name == "mix_pct" {
                    *value = mix_pct;
                }
            }
            chain
        };
        let plugins = Plugins {
            lsp: None,
            fx: Some(fx),
        };
        let config =
            generate_dsp_config(SINK, Some("hakotest-nowhere"), &chain(25.0), 256, &plugins)
                .unwrap()
                .replace("node.passive = true", "node.autoconnect = false")
                .replace("node.latency", "node.always-process = true node.latency");
        let path = std::env::temp_dir().join(format!("hakotest-fx-{}.conf", std::process::id()));
        let log = path.with_extension("log");
        std::fs::write(&path, config).unwrap();
        let mut child = Command::new("pipewire")
            .arg("-c")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let params = || -> Vec<serde_json::Value> {
            dumped_props(SINK)
                .iter()
                .filter_map(|p| p.get("params")?.as_array().cloned())
                .flatten()
                .collect()
        };
        let mix_becomes = |want: f64| {
            let mut mix = None;
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(100));
                let params = params();
                let at = params.iter().position(|v| v == "fx1:mix_pct");
                mix = at.and_then(|at| params.get(at + 1)?.as_f64());
                if mix == Some(want) {
                    break;
                }
            }
            mix
        };
        let configured = engine()
            .unwrap()
            .wait_for(NODE_WAIT, |graph| {
                ensure_running(&mut child, SINK)?;
                Ok(graph.has_ports(SINK, Direction::In, &PLAYBACK))
            })
            .and_then(|up| {
                anyhow::ensure!(up, "{SINK} did not appear");
                Ok(mix_becomes(25.0))
            });
        let reported = configured.is_ok().then(params).unwrap_or_default();
        let updated = configured.is_ok().then(|| {
            let id = resolve_node_id(SINK).unwrap();
            let pod = engine::params_pod(&effect_params(&chain(80.0))).unwrap();
            engine().unwrap().set_props(id, pod).unwrap();
            mix_becomes(80.0)
        });
        let _ = stop_child(&mut child);
        let _ = std::fs::remove_file(&path);
        let errors = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        println!("{SINK} params: {reported:?}\npipewire stderr: {errors:?}");
        assert!(!errors.contains("ladspa"), "{errors}");
        assert_eq!(
            configured.unwrap(),
            Some(25.0),
            "configured mix not reported"
        );
        for (key, _) in effect_params(&chain(25.0)) {
            assert!(
                reported.iter().any(|v| *v == key.as_str()),
                "{key} not reported"
            );
        }
        assert_eq!(updated.flatten(), Some(80.0));
    }

    /// ChatMix's `pw-loopback` with hako's exact arguments stays up on a
    /// private server (its own `core.name`, never the session's). The release
    /// job runs it against Ubuntu 22.04's PipeWire 0.3.48.
    #[test]
    #[ignore = "spawns a private PipeWire server and pw-loopback"]
    fn live_loopback_stays_up() {
        let name = format!("hako-test-loopback-{}", std::process::id());
        let conf = std::env::temp_dir().join(format!("{name}.conf"));
        let log = conf.with_extension("log");
        std::fs::write(
            &conf,
            format!(
                "context.properties = {{ core.daemon = true core.name = {name} support.dbus = false }}\n\
                 context.spa-libs = {{ audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }}\n\
                 context.modules = [ {{ name = libpipewire-module-protocol-native }} {{ name = libpipewire-module-client-node }} {{ name = libpipewire-module-adapter }} {{ name = libpipewire-module-access }} ]\n"
            ),
        )
        .unwrap();
        let socket = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join(&name);
        let mut server = Command::new("pipewire")
            .arg("-c")
            .arg(&conf)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let mut loopback = loopback_command(CHATMIX_GAME, "hako Game", "hako-test-nowhere", 256)
            .env("PIPEWIRE_REMOTE", &name)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let exited = loopback.try_wait().unwrap();
        let _ = stop_child(&mut loopback);
        let _ = stop_child(&mut server);
        let errors = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&conf);
        let _ = std::fs::remove_file(&log);
        for suffix in ["", ".lock", "-manager", "-manager.lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", socket.display()));
        }
        assert!(
            exited.is_none(),
            "pw-loopback exited with {exited:?}: {errors}"
        );
    }
}
