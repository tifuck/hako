//! Daemon hub: adapters, discovery, IPC dispatch.

use crate::drivers::{self, DeviceAdapter, DriverCtx, EventTx, Model, PlaceholderAdapter};
use crate::hid::HidDeviceInfo;
use crate::hotkeys::HotkeyService;
use crate::jarvis::{HubReq, HubRx};
use crate::mixer::{MixerService, PatchError};
use crate::net::NetService;
use crate::remap::RemapEngine;
use crate::topbar::TopbarService;
use crate::voice::VoiceService;
use crate::worker::{self, DeviceHandle, Refused};
use anyhow::{Context, Result};
use hako_audio::meters::MeterService;
use hako_audio::net::NetAudio;
use hako_audio::AudioService;
use hako_core::catalog::{SettingKey, SettingMeta, SettingValue, SettingsMap};
use hako_core::config::{
    delete_profile, list_profiles, load_app_config, load_profile, save_profile,
    settings_from_profile_device, update_app_config, validate_profile_name, AppConfig, ConfigPaths,
    ProfileFile, TomlSetting,
};
use hako_core::device::{AudioSummary, DaemonHealth, DeviceId, DeviceKind, HubState};
use hako_core::hotkey::PatchHotkeysParams;
use hako_core::ipc::{
    audio_latency_samples, AppSettings, IpcRequest, IpcResponse, Method, ProfileNameParams,
    SetManyParams, SetParams, SnapshotParams, AUDIO_LATENCIES,
};
use hako_core::mixer::{MixerFile, PatchMixerParams, Scene};
use hako_core::net::{PatchNetParams, DISCOVERY_PORT};
use hako_core::protocol::{is_new_error, AdapterEvent};
use hako_core::remap::{
    CancelCaptureParams, CaptureRole, ClearRemapParams, SetRemapParams, StartCaptureParams,
};
use hako_core::voice::{PatchVoiceParams, VoiceControlParams};
use hako_core::VERSION;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Mutex};
use tracing::{info, warn};

/// Log levels `config.toml` may name.
pub const LOG_LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];
/// Discovery period; also the first retry delay for a model that failed to open.
pub const DISCOVERY_PERIOD: Duration = Duration::from_secs(3);
/// Longest wait between attempts to open a model that keeps failing.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Longest shutdown waits for a discovery pass in flight.
const PASS_WAIT: Duration = Duration::from_secs(10);

/// Every hidraw node.
type Present = Vec<HidDeviceInfo>;
type Opened = Vec<(&'static Model, Box<dyn DeviceAdapter>)>;
/// Every model tried: (yielded a device, open error).
type Attempted = Vec<(&'static Model, bool, Option<String>)>;
/// (consecutive failures, next attempt, open error last pushed, sysfs paths
/// of the model's nodes when it failed).
type Retry = (u32, Instant, Option<String>, Vec<PathBuf>);

pub struct DaemonHub {
    pub paths: ConfigPaths,
    pub audio: Arc<AudioService>,
    /// Level meters; runs only while a `SubscribeMeters` connection is open.
    pub meters: MeterService,
    /// `mixer.toml` and its PipeWire graph (own thread).
    pub mixer: Arc<MixerService>,
    /// LAN audio: pairing, sessions, network nodes (own threads).
    pub net: Arc<NetService>,
    /// App-wide hotkeys (`hotkeys.toml`), fed by the remap thread.
    pub hotkeys: Arc<HotkeyService>,
    /// Dictation (`voice.toml`, own thread).
    pub voice: Arc<VoiceService>,
    /// The GNOME top bar extension (own thread).
    pub topbar: TopbarService,
    /// Never held across an await or device I/O (workers own the devices).
    devices: std::sync::Mutex<HashMap<String, DeviceHandle>>,
    events: EventTx,
    started: Instant,
    last_profile_applied: Mutex<bool>,
    /// Keep live side effects in the same order as SetConfig saves.
    config_apply: std::sync::Mutex<()>,
    /// One profile apply or save at a time (the startup apply included), so
    /// their values and `last_profile` never interleave.
    profiles: Mutex<()>,
    /// While an apply or save holds `profiles`: whether a user's write landed
    /// meanwhile (marked once it ends; the write's reply does not wait).
    profile_work: std::sync::Mutex<Option<bool>>,
    remap: RemapEngine,
    /// Models whose last open failed, keyed by (vid, first pid).
    retry: std::sync::Mutex<HashMap<(u16, u16), Retry>>,
    /// Last rescan of each connected `multi` model (receivers).
    rescanned: std::sync::Mutex<HashMap<(u16, u16), Instant>>,
    /// Held for a whole discovery pass, so shutdown waits for one in flight.
    discovering: Mutex<()>,
    /// Set by shutdown: a pass opens nothing more, requests change nothing.
    stopping: Arc<AtomicBool>,
    /// The last background failure pushed, for `GetState`: no UI may have
    /// been listening (the startup profile applies before one connects).
    background_error: std::sync::Mutex<Option<String>>,
    /// Jarvis's requests, until `serve_jarvis` takes them.
    jarvis: std::sync::Mutex<Option<HubRx>>,
}

impl DaemonHub {
    pub fn new(paths: ConfigPaths) -> Self {
        let (events, _) = broadcast::channel(64);
        let hotkeys = Arc::new(HotkeyService::start(paths.clone(), events.clone()));
        let remap = RemapEngine::start_with(paths.clone(), events.clone(), Some(hotkeys.link()));
        let audio = AudioService::new();
        let audio_events = events.clone();
        audio.on_error(move |message| {
            let _ = audio_events.send(AdapterEvent::Error {
                device: None,
                message,
            });
        });
        let cfg = load_app_config(&paths);
        // ChatMix is not up yet, so these only record the preferences.
        let _ =
            audio.set_chatmix_default(cfg.as_ref().map_or(true, |c| c.chatmix_set_default_sink));
        let latency = latency_samples(cfg.as_ref().ok());
        let _ = audio.set_latency(latency);
        // Loopback / DSP / mixer processes of a crashed daemon (they would
        // clash by name).
        audio.kill_orphans();
        // Line-in links older versions made outlive them (pw-link links linger).
        if let Ok(cfg) = &cfg {
            if let Err(e) = audio.remove_orphan_aux_links(&cfg.aux) {
                warn!("orphan AUX links: {e:#}");
            }
        }
        let audio = Arc::new(audio);
        let mixer = MixerService::start(paths.clone(), audio.clone(), events.clone(), latency);
        audio.on_dial(mixer.dial_hook());
        let net = NetService::start(
            paths.clone(),
            events.clone(),
            Some(DISCOVERY_PORT),
            Some(NetAudio::new()),
        );
        let (jarvis_tx, jarvis_rx) = tokio::sync::mpsc::unbounded_channel();
        let voice = Arc::new(VoiceService::start(
            paths.clone(),
            events.clone(),
            hotkeys.clone(),
            jarvis_tx,
        ));
        hotkeys.on_trigger(voice.trigger_sink());
        let topbar = TopbarService::start(cfg.map(|c| c.topbar).unwrap_or_default());
        Self {
            voice,
            topbar,
            paths,
            audio,
            meters: MeterService::new(),
            mixer: Arc::new(mixer),
            net: Arc::new(net),
            hotkeys,
            devices: std::sync::Mutex::new(HashMap::new()),
            events,
            started: Instant::now(),
            last_profile_applied: Mutex::new(false),
            config_apply: Default::default(),
            profiles: Mutex::new(()),
            profile_work: std::sync::Mutex::new(None),
            remap,
            retry: std::sync::Mutex::new(HashMap::new()),
            rescanned: std::sync::Mutex::new(HashMap::new()),
            discovering: Mutex::new(()),
            stopping: Arc::default(),
            background_error: std::sync::Mutex::new(None),
            jarvis: std::sync::Mutex::new(Some(jarvis_rx)),
        }
    }

    /// Serve Jarvis's requests (spoken commands) on the runtime, through
    /// `handle` like a UI's. Once; the task ends with the hub.
    pub fn serve_jarvis(self: &Arc<Self>) {
        let Some(mut rx) = lock(&self.jarvis).take() else {
            return;
        };
        let hub = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some((req, reply)) = rx.recv().await {
                let Some(hub) = hub.upgrade() else {
                    return;
                };
                tokio::spawn(async move {
                    let _ = reply.send(hub.jarvis_request(req).await);
                });
            }
        });
    }

    async fn jarvis_request(&self, req: HubReq) -> Result<serde_json::Value, String> {
        match req {
            HubReq::Ipc(method, params) => {
                let r = self
                    .handle(IpcRequest {
                        id: serde_json::Value::Null,
                        method,
                        params,
                    })
                    .await;
                match (r.ok, r.error) {
                    (true, _) => Ok(r.result.unwrap_or_default()),
                    (false, e) => Err(e.map_or_else(|| "failed".into(), |e| e.message)),
                }
            }
            HubReq::ChatMix { game, chat } => {
                let (audio, mixer) = (self.audio.clone(), self.mixer.clone());
                tokio::task::spawn_blocking(move || {
                    let mixer_on = mixer.state().is_ok_and(|s| s.status.running);
                    if !audio.chatmix_active() && !mixer_on {
                        return Err("ChatMix is not running".to_string());
                    }
                    audio
                        .set_chatmix_volumes(game, chat)
                        .map(|()| serde_json::Value::Null)
                        .map_err(|e| format!("{e:#}"))
                })
                .await
                .unwrap_or_else(|e| Err(format!("ChatMix task: {e}")))
            }
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AdapterEvent> {
        self.events.subscribe()
    }

    pub async fn discover_once(&self) {
        let _pass = self.discovering.lock().await;
        if self.stopping.load(Ordering::Relaxed) {
            return;
        }
        let present = match tokio::task::spawn_blocking(present_nodes).await {
            Ok(Ok(present)) => present,
            Ok(Err(e)) => {
                warn!("hidraw enumeration failed; skipping discovery: {e:#}");
                return;
            }
            Err(e) => {
                warn!("hidraw enumeration crashed; skipping discovery: {e}");
                return;
            }
        };
        self.discover(present).await;
    }

    /// One pass over `present` (every hidraw node), the pass lock held.
    async fn discover(&self, present: Present) {
        // Unplugged or replugged: none of the nodes the adapter was opened on
        // is left (a replug between two passes brings new ones). Shut it down
        // (its teardown must run before a replugged device is
        // reopened below) so the device is reopened fresh.
        let gone: Vec<DeviceHandle> = {
            let mut map = lock(&self.devices);
            let mut gone = Vec::new();
            map.retain(|_, h| {
                let alive = model_nodes(h.model, &present)
                    .iter()
                    .any(|sys| h.nodes.contains(sys));
                if !alive {
                    gone.push(h.clone());
                }
                alive
            });
            gone
        };
        for h in gone.iter().filter(|h| h.model.multi) {
            self.remap.detach(&h.snapshot().id);
        }
        stop_all(&gone).await;
        for h in gone {
            let id = h.snapshot().id;
            info!("{} unplugged", id.key());
            let _ = self.events.send(AdapterEvent::Disconnected(id));
        }

        // Skipped: models with a live adapter (receivers only until their
        // rescan is due), and failing ones still backing off.
        let now = Instant::now();
        let connected: Vec<(&'static Model, DeviceId)> = self
            .handles()
            .iter()
            .map(|h| (h.model, h.snapshot()))
            .filter(|(_, s)| s.connected)
            .map(|(m, s)| (m, s.id))
            .collect();
        // Disconnected on nodes still there (lost, crashed, failed to open):
        // an open of their model takes the same device over.
        let reopened: Vec<&'static Model> = self
            .handles()
            .iter()
            .filter(|h| !h.snapshot().connected)
            .map(|h| h.model)
            .collect();
        let mut skip = crash_skips(&self.handles(), now);
        skip.extend(rescan_skips(&connected, &mut lock(&self.rescanned), now));
        {
            let mut retry = lock(&self.retry);
            forget_unplugged(&mut retry, &present);
            // Also while a worker whose open timed out still holds the device.
            skip.extend(all_models(&present).filter(|m| {
                worker::abandoned(m)
                    || retry
                        .get(&retry_key(m))
                        .is_some_and(|&(_, at, ..)| now < at)
            }));
        }
        let ctx = DriverCtx {
            paths: self.paths.clone(),
            audio: self.audio.clone(),
            open: Vec::new(),
            vendor_id: 0,
            reopen: false,
        };

        let (snapshot, stopping) = (present.clone(), self.stopping.clone());
        let (discovered, attempted) = tokio::task::spawn_blocking(move || {
            discover_blocking(ctx, &skip, &connected, &reopened, &snapshot, &stopping)
        })
        .await
        .unwrap_or_else(|e| {
            warn!("discover join: {e}");
            Default::default()
        });

        // Off the runtime: a worker's first writes (driver code, HID) run
        // before spawning returns.
        let (events, paths, nodes) = (self.events.clone(), self.paths.clone(), present.clone());
        let spawned: Vec<(&'static Model, Result<DeviceHandle>)> =
            tokio::task::spawn_blocking(move || {
                discovered
                    .into_iter()
                    .map(|(model, a)| {
                        let nodes = model_nodes(model, &nodes);
                        let handle =
                            DeviceHandle::spawn(model, a, events.clone(), nodes, paths.clone());
                        (model, handle)
                    })
                    .collect()
            })
            .await
            .unwrap_or_else(|e| {
                warn!("spawn join: {e}");
                Vec::new()
            });
        let mut attempted = attempted;
        let mut handles = Vec::new();
        for (model, spawned) in spawned {
            match spawned {
                Ok(handle) => handles.push(handle),
                // It did not open after all: back off like a failed open.
                Err(e) => {
                    warn!("{}: {e:#}", model.name);
                    let failed = (model, false, Some(format!("{e:#}")));
                    match attempted.iter_mut().find(|(m, ..)| m.same(model)) {
                        Some(entry) => *entry = failed,
                        None => attempted.push(failed),
                    }
                }
            }
        }

        {
            let mut retry = lock(&self.retry);
            for (model, ok, error) in attempted {
                if ok {
                    retry.remove(&retry_key(model));
                    continue;
                }
                let (n, at, reported, nodes) =
                    retry
                        .entry(retry_key(model))
                        .or_insert((0, now, None, Vec::new()));
                *n += 1;
                *at = now + backoff(*n);
                *nodes = model_nodes(model, &present);
                if is_new_error(reported, error.as_deref()) {
                    self.push_error(format!("{}: {}", model.name, error.unwrap_or_default()));
                }
            }
        }

        // Shutdown stopped what was open without waiting for this pass.
        if self.stopping.load(Ordering::Relaxed) {
            stop_all(&handles).await;
            return;
        }
        let (handles, replaced, dropped) = supersede(&mut lock(&self.devices), handles);
        stop_all(&[replaced.as_slice(), &dropped].concat()).await;
        for h in replaced {
            let id = h.snapshot().id;
            info!(
                "{}: {} replaced by its specific driver",
                id.key(),
                h.model.name
            );
            let _ = self.events.send(AdapterEvent::Disconnected(id));
        }
        self.adopt(handles);
    }

    /// Add the handles a pass opened, and attach remaps: to the opened mice
    /// and keyboards, and to a device that reports being one only now (a
    /// receiver's device asleep when it opened says `Other` until it wakes).
    fn adopt(&self, handles: Vec<DeviceHandle>) {
        // A paired device can disappear while its receiver keeps reporting
        // input. Release its slot before attaching a replacement.
        let existing = self.handles();
        for h in existing.iter().filter(|h| h.model.multi) {
            let snap = h.snapshot();
            if !snap.connected {
                self.remap.detach(&snap.id);
            }
        }
        let late = existing.into_iter().filter(|h| {
            let snap = h.snapshot();
            matches!(snap.kind, DeviceKind::Mouse | DeviceKind::Keyboard)
                && self.remap.snapshot(&snap.id).is_err()
        });
        for h in handles.iter().cloned().chain(late) {
            let snap = h.snapshot();
            if matches!(snap.kind, DeviceKind::Mouse | DeviceKind::Keyboard) && snap.connected {
                self.remap.attach(
                    snap.id.clone(),
                    snap.kind,
                    h.model.remap_pids(&snap.id),
                    &snap.name,
                );
            }
        }
        let mut map = lock(&self.devices);
        // Reopened models replace their stale placeholders / dead adapters
        // (once per model: a receiver may return several devices). Not shut
        // down: the reopened adapter owns the device (and its audio) now,
        // and the dropped worker just lets go (`worker::run`).
        let mut stale = Vec::new();
        for h in &handles {
            map.retain(|_, old| {
                let keep = !old.model.same(h.model) || old.snapshot().connected;
                if !keep {
                    stale.push(old.snapshot().id);
                }
                keep
            });
        }
        let fresh: Vec<String> = handles.iter().map(|h| h.snapshot().id.key()).collect();
        for id in stale.into_iter().filter(|id| !fresh.contains(&id.key())) {
            let _ = self.events.send(AdapterEvent::Disconnected(id));
        }
        for handle in handles {
            let snap = handle.snapshot();
            map.insert(snap.id.key(), handle);
            let _ = self.events.send(AdapterEvent::Connected(snap));
        }
    }

    /// A background failure no request is waiting for.
    fn push_error(&self, message: String) {
        *lock(&self.background_error) = Some(message.clone());
        let _ = self.events.send(AdapterEvent::Error {
            device: None,
            message,
        });
    }

    fn handles(&self) -> Vec<DeviceHandle> {
        lock(&self.devices).values().cloned().collect()
    }

    /// `StartCapture`, plus the session [`Self::end_capture`] stops should
    /// the connection go away while it runs.
    pub fn start_capture(&self, req: IpcRequest) -> (IpcResponse, Option<(DeviceId, u64)>) {
        if let Some(refused) = self.refuse_while_stopping(&req) {
            return (refused, None);
        }
        let id = req.id;
        let p = match serde_json::from_value::<StartCaptureParams>(req.params) {
            Ok(p) if p.role == CaptureRole::Target && p.source.is_none() => {
                let e = "target capture needs a source button";
                return (IpcResponse::err(id, "invalid_value", e), None);
            }
            Ok(p) => p,
            Err(e) => {
                return (
                    IpcResponse::err(id, "invalid_value", format!("{e:#}")),
                    None,
                )
            }
        };
        match self
            .remap
            .start_capture(p.device_id.clone(), p.role, p.source)
        {
            Ok((snap, session)) => {
                let _ = self.events.send(AdapterEvent::RemapsUpdated(snap.clone()));
                (IpcResponse::ok(id, snap), Some((p.device_id, session)))
            }
            Err(e) => (
                IpcResponse::err(id, self.remap_failure(&p.device_id), format!("{e:#}")),
                None,
            ),
        }
    }

    /// IPC code for a remap engine error the request's own checks did not
    /// catch: the device is not registered, else the engine (stopped) or the
    /// disk failed.
    fn remap_failure(&self, device: &DeviceId) -> &'static str {
        if self.remap.snapshot(device).is_err() {
            "not_found"
        } else {
            "io"
        }
    }

    /// The connection that started capture `session` went away: stop it,
    /// unless it already ended.
    pub fn end_capture(&self, (device_id, session): (DeviceId, u64)) {
        if let Ok(Some(snap)) = self.remap.cancel_session(device_id, session) {
            let _ = self.events.send(AdapterEvent::RemapsUpdated(snap));
        }
    }

    fn app_settings(&self, cfg: &AppConfig) -> AppSettings {
        AppSettings {
            log_level: if cfg.log_level.is_empty() {
                "info".into()
            } else {
                cfg.log_level.clone()
            },
            chatmix_set_default_sink: cfg.chatmix_set_default_sink,
            aux_set_default_sink: cfg.aux.set_default_sink,
            aux_auto_enable: cfg.aux.auto_enable,
            aux_effects: cfg.aux.effects.clone(),
            config_dir: self.paths.root.display().to_string(),
            theme: cfg.theme.clone(),
            check_updates: cfg.check_updates,
            audio_latency: cfg.audio_latency.clone(),
            topbar: cfg.topbar.clone(),
        }
    }

    /// Save first, then apply live (blocking: audio lock, child processes).
    /// `params` go over the saved settings under the config lock, so two
    /// partial changes at once keep each other's fields. The legacy line-in
    /// fields are stored as given (older UIs send them).
    fn set_config(&self, params: serde_json::Value) -> Result<AppSettings> {
        let _apply = lock(&self.config_apply);
        // Check before saving, even for an older UI or a stale page. Never
        // wait on GNOME under the shared config lock.
        if params.pointer("/topbar/enabled").and_then(|v| v.as_bool()) == Some(true) {
            if let Some(conflict) = self.topbar.check(None)?.first() {
                return Err(Refused::new(
                    "conflict",
                    format!(
                        "{} may also control the clock. Review conflicts under Desktop → Top bar.",
                        conflict.name
                    ),
                )
                .into());
            }
        }
        let (cfg, topbar_changed) = update_app_config(&self.paths, |cfg| {
            let s = serde_json::from_value::<AppSettings>(overlay(&self.app_settings(cfg), params))
                .map_err(|e| Refused::new("invalid_value", format!("{e:#}")))?;
            validate_settings(&s).map_err(|e| Refused::new("invalid_value", e))?;
            if !s.log_level.is_empty() {
                cfg.log_level = s.log_level.clone();
            }
            cfg.chatmix_set_default_sink = s.chatmix_set_default_sink;
            cfg.aux.set_default_sink = s.aux_set_default_sink;
            cfg.aux.auto_enable = s.aux_auto_enable;
            cfg.aux.effects = s.aux_effects;
            cfg.theme = s.theme;
            cfg.check_updates = s.check_updates;
            cfg.audio_latency = s.audio_latency;
            let topbar_changed = cfg.topbar != s.topbar;
            cfg.topbar = s.topbar;
            Ok(topbar_changed)
        })?;
        if topbar_changed {
            self.topbar.apply(cfg.topbar.clone());
        }
        // Each applied even when another fails.
        let latency = latency_samples(Some(&cfg));
        self.mixer.set_latency(latency);
        let mut failures = Vec::new();
        if let Err(e) = self.audio.set_chatmix_default(cfg.chatmix_set_default_sink) {
            failures.push(format!("the default sink could not follow: {e:#}"));
        }
        if let Err(e) = self.audio.set_latency(latency) {
            failures.push(format!("audio could not apply the new latency: {e:#}"));
        }
        if !failures.is_empty() {
            anyhow::bail!("saved, but {}", failures.join("; "));
        }
        Ok(self.app_settings(&cfg))
    }

    pub async fn maybe_apply_last_profile(&self) {
        let mut applied = self.last_profile_applied.lock().await;
        if *applied {
            return;
        }
        // The socket already accepts manual profile selections during discovery.
        let _one_at_a_time = self.profiles.lock().await;
        let cfg = match load_app_config(&self.paths) {
            Ok(cfg) => cfg,
            Err(e) => {
                warn!("startup profile skipped: {e:#}");
                self.push_error(format!("Startup profile skipped: {e:#}"));
                AppConfig::default()
            }
        };
        if let Some(name) = cfg.last_profile {
            if cfg.last_profile_modified {
                info!("startup profile {name} skipped: settings were changed since it was applied");
            } else if let Err(error) = self
                .run_profile_work(self.apply_profile_locked(&name, true))
                .await
            {
                warn!("apply last profile {name}: {error:#}");
                self.push_error(format!("Startup profile {name}: {error:#}"));
            }
        }
        *applied = true;
    }

    pub async fn hub_state(&self) -> HubState {
        let (cfg, config_error) = match load_app_config(&self.paths) {
            Ok(cfg) => (cfg, None),
            Err(e) => (AppConfig::default(), Some(format!("{e:#}"))),
        };
        let (profiles, profiles_error) = match list_profiles(&self.paths) {
            Ok(p) => (p, None),
            Err(e) => (Vec::new(), Some(format!("profiles: {e:#}"))),
        };
        let devices: Vec<_> = self.handles().iter().map(DeviceHandle::snapshot).collect();
        // Published status: never waits for audio work in progress.
        let audio = AudioSummary {
            chatmix_active: self.audio.chatmix_active(),
            last_error: self.audio.last_error(),
            ..AudioSummary::default()
        };
        HubState {
            health: DaemonHealth {
                version: VERSION.into(),
                uptime_secs: self.started.elapsed().as_secs(),
                adapter_count: devices.len(),
                last_error: config_error
                    .or(profiles_error)
                    .or_else(|| lock(&self.background_error).clone()),
            },
            last_profile: cfg.last_profile,
            last_profile_modified: cfg.last_profile_modified,
            profiles,
            audio,
            remaps: self.remap.snapshots(),
            devices,
            topbar: Some(self.topbar.status()),
        }
    }

    /// Shutdown is tearing down what a change would write to (and its last
    /// writes, e.g. a pending fader, must not be overtaken): changes are refused.
    fn refuse_while_stopping(&self, req: &IpcRequest) -> Option<IpcResponse> {
        let changes = matches!(
            req.method,
            Method::Set
                | Method::SetMany
                | Method::ApplyProfile
                | Method::SaveProfile
                | Method::DeleteProfile
                | Method::ResetAudio
                | Method::SetConfig
                | Method::DisableTopbarConflict
                | Method::SetRemap
                | Method::ClearRemap
                | Method::StartCapture
                | Method::PatchMixer
                | Method::PatchNet
                | Method::PatchHotkeys
                | Method::StartHotkeyCapture
                | Method::PatchVoice
                | Method::VoiceControl
        );
        (changes && self.stopping.load(Ordering::Relaxed))
            .then(|| IpcResponse::err(req.id.clone(), "busy", "hakod is shutting down"))
    }

    pub async fn handle(&self, req: IpcRequest) -> IpcResponse {
        if let Some(refused) = self.refuse_while_stopping(&req) {
            return refused;
        }
        let id = req.id.clone();
        match req.method {
            Method::Ping => {
                IpcResponse::ok(id, serde_json::json!({"pong": true, "version": VERSION}))
            }
            Method::Status | Method::Health => {
                let st = self.hub_state().await;
                IpcResponse::ok(id, st.health)
            }
            Method::GetState => IpcResponse::ok(id, self.hub_state().await),
            Method::ListDevices => {
                let list: Vec<_> = self
                    .handles()
                    .iter()
                    .map(|h| {
                        let d = h.snapshot();
                        serde_json::json!({
                            "id": d.id,
                            "kind": d.kind,
                            "name": d.name,
                            "connected": d.connected,
                        })
                    })
                    .collect();
                IpcResponse::ok(id, list)
            }
            Method::GetSnapshot => {
                let want = if req.params.is_null() {
                    None
                } else {
                    match serde_json::from_value::<SnapshotParams>(req.params) {
                        Ok(p) => p.device_id,
                        Err(e) => return IpcResponse::err(id, "invalid_value", format!("{e:#}")),
                    }
                };
                let handles = self.handles();
                let devices = handles.iter().map(DeviceHandle::snapshot);
                match want {
                    Some(want) => match devices.into_iter().find(|d| d.id == want) {
                        Some(d) => IpcResponse::ok(id, d),
                        None => IpcResponse::err(id, "not_found", "device not found"),
                    },
                    None => IpcResponse::ok(id, devices.collect::<Vec<_>>()),
                }
            }
            Method::Set => match serde_json::from_value::<SetParams>(req.params) {
                Ok(p) => match self.set(p.device_id, p.key, p.value).await {
                    Ok(snap) => {
                        let _ = self.events.send(AdapterEvent::Updated(snap.clone()));
                        IpcResponse::ok(id, snap)
                    }
                    Err(e) => IpcResponse::err(id, Refused::code(&e), format!("{e:#}")),
                },
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::SetMany => match serde_json::from_value::<SetManyParams>(req.params) {
                Ok(p) => match self.set_many(p.device_id, p.values).await {
                    Ok(snap) => {
                        let _ = self.events.send(AdapterEvent::Updated(snap.clone()));
                        IpcResponse::ok(id, snap)
                    }
                    Err(e) => IpcResponse::err(id, Refused::code(&e), format!("{e:#}")),
                },
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::ListProfiles => {
                match list_profiles(&self.paths)
                    .and_then(|names| Ok((names, load_app_config(&self.paths)?.last_profile)))
                {
                    Ok((names, last)) => IpcResponse::ok(
                        id,
                        serde_json::json!({"profiles": names, "last_profile": last}),
                    ),
                    Err(e) => IpcResponse::err(id, "io", format!("{e:#}")),
                }
            }
            Method::ApplyProfile | Method::SaveProfile | Method::DeleteProfile
                if serde_json::from_value::<ProfileNameParams>(req.params.clone())
                    .is_ok_and(|p| validate_profile_name(&p.name).is_err()) =>
            {
                IpcResponse::err(id, "invalid_value", "invalid profile name")
            }
            Method::ApplyProfile => match serde_json::from_value::<ProfileNameParams>(req.params) {
                Ok(p) => match self.apply_profile(&p.name, false).await {
                    Ok(()) => IpcResponse::ok(id, serde_json::json!({"applied": p.name})),
                    Err(e) => IpcResponse::err(id, Refused::code(&e), format!("{e:#}")),
                },
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::SaveProfile => match serde_json::from_value::<ProfileNameParams>(req.params) {
                Ok(p) => match self.save_profile(&p.name).await {
                    Ok(()) => IpcResponse::ok(id, serde_json::json!({"saved": p.name})),
                    Err(e) => IpcResponse::err(id, "io", format!("{e:#}")),
                },
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::DeleteProfile => {
                match serde_json::from_value::<ProfileNameParams>(req.params) {
                    Ok(p) => match self.delete_profile(&p.name).await {
                        Ok(()) => IpcResponse::ok(id, serde_json::json!({"deleted": p.name})),
                        Err(e) => IpcResponse::err(id, Refused::code(&e), format!("{e:#}")),
                    },
                    Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
                }
            }
            Method::ResetAudio => {
                // pactl / pw-* subprocesses: keep them off the async runtime.
                let (audio, mixer) = (self.audio.clone(), self.mixer.clone());
                let aux = load_app_config(&self.paths).map(|c| c.aux);
                let reset = tokio::task::spawn_blocking(move || {
                    // Each step runs even when another fails; the reply says
                    // which did. The mixer's processes go first: the sweep
                    // below spares none.
                    let mut failures = Vec::new();
                    if let Err(e) = mixer.reset() {
                        failures.push(format!("{e:#}"));
                    }
                    if let Err(e) = audio.reset_all() {
                        failures.push(format!("{e:#}"));
                    }
                    // Links a crashed daemon left are not in this one's state.
                    match aux {
                        Ok(aux) => {
                            if let Err(e) = audio.remove_orphan_aux_links(&aux) {
                                failures.push(format!("{e:#}"));
                            }
                        }
                        Err(e) => failures.push(format!("line-in links not checked: {e:#}")),
                    }
                    if !failures.is_empty() {
                        anyhow::bail!("{}", failures.join("; "));
                    }
                    Ok(())
                })
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("reset task: {e}")));
                match reset {
                    Ok(()) => IpcResponse::ok(id, serde_json::json!({"reset": true})),
                    Err(e) => IpcResponse::err(id, "io", format!("{e:#}")),
                }
            }
            Method::GetConfig => match load_app_config(&self.paths) {
                Ok(cfg) => IpcResponse::ok(id, self.app_settings(&cfg)),
                Err(e) => IpcResponse::err(id, "io", format!("{e:#}")),
            },
            Method::SetConfig => {
                match tokio::task::block_in_place(|| self.set_config(req.params)) {
                    Ok(saved) => IpcResponse::ok(id, saved),
                    Err(e) => IpcResponse::err(id, Refused::code(&e), format!("{e:#}")),
                }
            }
            Method::CheckTopbar | Method::DisableTopbarConflict => {
                let disable = if req.method == Method::DisableTopbarConflict {
                    let Some(uuid) = req.params.as_str() else {
                        return IpcResponse::err(id, "invalid_value", "Expected an extension UUID");
                    };
                    Some(uuid.to_owned())
                } else {
                    None
                };
                match tokio::task::block_in_place(|| self.topbar.check(disable)) {
                    Ok(conflicts) => IpcResponse::ok(id, conflicts),
                    Err(e) => IpcResponse::err(id, "io", format!("{e:#}")),
                }
            }
            Method::GetRemaps => {
                let want = if req.params.is_null() {
                    None
                } else {
                    match serde_json::from_value::<SnapshotParams>(req.params) {
                        Ok(p) => p.device_id,
                        Err(e) => return IpcResponse::err(id, "invalid_value", format!("{e:#}")),
                    }
                };
                match want {
                    Some(dev) => match self.remap.snapshot(&dev) {
                        Ok(snap) => IpcResponse::ok(id, snap),
                        Err(e) => IpcResponse::err(id, "not_found", format!("{e:#}")),
                    },
                    None => IpcResponse::ok(id, self.remap.snapshots()),
                }
            }
            Method::SetRemap => match serde_json::from_value::<SetRemapParams>(req.params) {
                Ok(p) => match p.binding.validate() {
                    Err(e) => IpcResponse::err(id, "invalid_value", e),
                    // Writes the remap file (fsync): off the runtime's workers.
                    Ok(()) => match tokio::task::block_in_place(|| {
                        self.remap.set_binding(p.device_id.clone(), p.binding)
                    }) {
                        Ok(snap) => {
                            let _ = self.events.send(AdapterEvent::RemapsUpdated(snap.clone()));
                            IpcResponse::ok(id, snap)
                        }
                        Err(e) => {
                            IpcResponse::err(id, self.remap_failure(&p.device_id), format!("{e:#}"))
                        }
                    },
                },
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::ClearRemap => match serde_json::from_value::<ClearRemapParams>(req.params) {
                Ok(p) => match tokio::task::block_in_place(|| {
                    self.remap.clear_binding(p.device_id.clone(), p.source)
                }) {
                    Ok(snap) => {
                        let _ = self.events.send(AdapterEvent::RemapsUpdated(snap.clone()));
                        IpcResponse::ok(id, snap)
                    }
                    Err(e) => {
                        IpcResponse::err(id, self.remap_failure(&p.device_id), format!("{e:#}"))
                    }
                },
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::StartCapture => self.start_capture(req).0,
            Method::CancelCapture => {
                match serde_json::from_value::<CancelCaptureParams>(req.params) {
                    Ok(p) => match self.remap.cancel_capture(p.device_id.clone(), p.keep) {
                        Ok(snap) => {
                            let _ = self.events.send(AdapterEvent::RemapsUpdated(snap.clone()));
                            IpcResponse::ok(id, snap)
                        }
                        Err(e) => {
                            IpcResponse::err(id, self.remap_failure(&p.device_id), format!("{e:#}"))
                        }
                    },
                    Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
                }
            }
            // The connection loop turns its connection into an event stream
            // before requests reach the hub.
            Method::SubscribeEvents | Method::SubscribeMeters => IpcResponse::err(
                id,
                "invalid_value",
                format!("{:?} is handled by the connection", req.method),
            ),
            Method::GetMixer => {
                // Reads mixer.toml (waits for an edit in progress): off the runtime.
                let mixer = self.mixer.clone();
                match tokio::task::spawn_blocking(move || mixer.state()).await {
                    Ok(Ok(state)) => IpcResponse::ok(id, state),
                    Ok(Err(e)) => IpcResponse::err(id, "io", format!("{e:#}")),
                    Err(e) => IpcResponse::err(id, "io", format!("mixer task: {e}")),
                }
            }
            Method::PatchMixer => match serde_json::from_value::<PatchMixerParams>(req.params) {
                Ok(p) => {
                    // Waits for the graph (child processes): off the runtime.
                    let mixer = self.mixer.clone();
                    match tokio::task::spawn_blocking(move || mixer.patch(&p.ops)).await {
                        Ok(Ok(state)) => IpcResponse::ok(id, state),
                        Ok(Err(PatchError::Invalid(e))) => IpcResponse::err(id, "invalid_value", e),
                        Ok(Err(PatchError::Io(e) | PatchError::Kept(e))) => {
                            IpcResponse::err(id, "io", format!("{e:#}"))
                        }
                        Err(e) => IpcResponse::err(id, "io", format!("mixer task: {e}")),
                    }
                }
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::GetNet => IpcResponse::ok(id, self.net.state()),
            Method::PatchNet => match serde_json::from_value::<PatchNetParams>(req.params) {
                Ok(p) => {
                    // A Pair waits for its handshake: off the runtime.
                    let net = self.net.clone();
                    match tokio::task::spawn_blocking(move || net.patch(&p.ops)).await {
                        Ok(Ok(state)) => IpcResponse::ok(id, state),
                        Ok(Err(PatchError::Invalid(e))) => IpcResponse::err(id, "invalid_value", e),
                        Ok(Err(PatchError::Io(e) | PatchError::Kept(e))) => {
                            IpcResponse::err(id, "io", format!("{e:#}"))
                        }
                        Err(e) => IpcResponse::err(id, "io", format!("net task: {e}")),
                    }
                }
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::GetHotkeys => {
                // May read the desktop's shortcuts (gsettings): off the runtime.
                let hotkeys = self.hotkeys.clone();
                match tokio::task::spawn_blocking(move || hotkeys.state()).await {
                    Ok(state) => IpcResponse::ok(id, state),
                    Err(e) => IpcResponse::err(id, "io", format!("hotkeys task: {e}")),
                }
            }
            Method::PatchHotkeys => {
                match serde_json::from_value::<PatchHotkeysParams>(req.params) {
                    Ok(p) => {
                        // Writes hotkeys.toml: off the runtime.
                        let hotkeys = self.hotkeys.clone();
                        match tokio::task::spawn_blocking(move || hotkeys.patch(&p.ops)).await {
                            Ok(Ok(state)) => IpcResponse::ok(id, state),
                            Ok(Err(PatchError::Invalid(e))) => {
                                IpcResponse::err(id, "invalid_value", e)
                            }
                            Ok(Err(PatchError::Io(e) | PatchError::Kept(e))) => {
                                IpcResponse::err(id, "io", format!("{e:#}"))
                            }
                            Err(e) => IpcResponse::err(id, "io", format!("hotkeys task: {e}")),
                        }
                    }
                    Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
                }
            }
            Method::StartHotkeyCapture => IpcResponse::ok(id, self.hotkeys.start_capture()),
            Method::CancelHotkeyCapture => IpcResponse::ok(id, self.hotkeys.cancel_capture()),
            Method::GetVoice => IpcResponse::ok(id, self.voice.state()),
            Method::PatchVoice => match serde_json::from_value::<PatchVoiceParams>(req.params) {
                Ok(p) => {
                    // Writes files, may join a cancelled download: off the runtime.
                    let voice = self.voice.clone();
                    match tokio::task::spawn_blocking(move || voice.patch(p.ops)).await {
                        Ok(Ok(state)) => IpcResponse::ok(id, state),
                        Ok(Err(PatchError::Invalid(e))) => IpcResponse::err(id, "invalid_value", e),
                        Ok(Err(PatchError::Io(e) | PatchError::Kept(e))) => {
                            IpcResponse::err(id, "io", format!("{e:#}"))
                        }
                        Err(e) => IpcResponse::err(id, "io", format!("voice task: {e}")),
                    }
                }
                Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
            },
            Method::VoiceControl => {
                match serde_json::from_value::<VoiceControlParams>(req.params) {
                    Ok(p) => {
                        let voice = self.voice.clone();
                        match tokio::task::spawn_blocking(move || voice.control(p)).await {
                            Ok(Ok(state)) => IpcResponse::ok(id, state),
                            Ok(Err(e)) => IpcResponse::err(id, "invalid_value", e),
                            Err(e) => IpcResponse::err(id, "io", format!("voice task: {e}")),
                        }
                    }
                    Err(e) => IpcResponse::err(id, "invalid_value", format!("{e:#}")),
                }
            }
        }
    }

    async fn set(
        &self,
        device_id: DeviceId,
        key: SettingKey,
        value: SettingValue,
    ) -> Result<hako_core::DeviceSnapshot> {
        let handle = lock(&self.devices).get(&device_id.key()).cloned();
        let handle = handle.ok_or_else(|| Refused::new("not_found", "device offline"))?;
        let before = handle.snapshot().settings;
        let result = handle.set(key, value).await;
        self.mark_written(&handle, &[key], &before, &result).await;
        result
    }

    /// [`Self::mark_profile_modified`] after a user's write of `keys` that
    /// landed, even part-way or after its reply timed out (a failed write may
    /// still have changed the device).
    async fn mark_written(
        &self,
        handle: &DeviceHandle,
        keys: &[SettingKey],
        before: &SettingsMap,
        result: &Result<hako_core::DeviceSnapshot>,
    ) {
        let now = handle.snapshot();
        let landed = match result {
            Ok(_) => true,
            Err(e) => failed_write_landed(e, keys, before, &now.settings),
        };
        if landed {
            self.mark_profile_modified(keys, &now.controls).await;
        }
    }

    /// A user's change to a setting profiles apply: the live state is no
    /// longer `last_profile`'s, so the next start does not re-apply it.
    /// Written once, not at every slider commit.
    async fn mark_profile_modified(&self, keys: &[SettingKey], controls: &[SettingMeta]) {
        if keys.iter().all(|&key| profile_skips(key, controls)) {
            return;
        }
        // After an apply or save in progress (they clear the flag): that
        // one marks it when it ends, as devices may keep it for long.
        if let Some(landed) = lock(&self.profile_work).as_mut() {
            *landed = true;
            return;
        }
        // After a deletion in progress (it clears the flag).
        let _one_at_a_time = self.profiles.lock().await;
        self.record_modified().await;
    }

    /// Run `work`, a profile apply or save (`profiles` held), then mark the
    /// profile modified if a user's write landed meanwhile.
    async fn run_profile_work<T>(
        &self,
        work: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        /// Ends the window even if `work` panics.
        struct Window<'a>(&'a std::sync::Mutex<Option<bool>>);
        impl Drop for Window<'_> {
            fn drop(&mut self) {
                lock(self.0).take();
            }
        }
        *lock(&self.profile_work) = Some(false);
        let window = Window(&self.profile_work);
        let result = work.await;
        let landed = lock(&self.profile_work).take() == Some(true);
        drop(window);
        if landed {
            self.record_modified().await;
        }
        result
    }

    /// [`Self::mark_profile_modified`]'s write, `profiles` held.
    async fn record_modified(&self) {
        let paths = self.paths.clone();
        let marked = blocking(move || {
            let cfg = load_app_config(&paths)?;
            if cfg.last_profile.is_none() || cfg.last_profile_modified {
                return Ok(());
            }
            update_app_config(&paths, |cfg| {
                cfg.last_profile_modified = cfg.last_profile.is_some();
                Ok(())
            })?;
            Ok(())
        })
        .await;
        if let Err(e) = marked {
            warn!("the profile could not be marked modified: {e:#}");
            self.push_error(format!(
                "The last profile could not be marked modified, so the next start applies \
                 it over this change if still selected: {e:#}"
            ));
        }
    }

    async fn set_many(
        &self,
        device_id: DeviceId,
        values: Vec<(SettingKey, SettingValue)>,
    ) -> Result<hako_core::DeviceSnapshot> {
        let handle = lock(&self.devices).get(&device_id.key()).cloned();
        let handle = handle.ok_or_else(|| Refused::new("not_found", "device offline"))?;
        let keys: Vec<SettingKey> = values.iter().map(|(k, _)| *k).collect();
        let before = handle.snapshot().settings;
        let result = handle.set_many(values).await;
        self.mark_written(&handle, &keys, &before, &result).await;
        result
    }

    /// `startup`: the automatic re-apply at daemon start, which skips devices
    /// in save-to-device mode (their stored state is already on the device;
    /// re-applying would write onboard memory at every boot) and the mixer
    /// layout (`mixer.toml` has the live one).
    async fn apply_profile(&self, name: &str, startup: bool) -> Result<()> {
        let _one_at_a_time = self.profiles.lock().await;
        self.run_profile_work(self.apply_profile_locked(name, startup))
            .await
    }

    async fn apply_profile_locked(&self, name: &str, startup: bool) -> Result<()> {
        let profile = match load_profile(&self.paths, name) {
            Err(e)
                if e.root_cause()
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Err(Refused::new("not_found", format!("no profile {name:?}")).into());
            }
            loaded => loaded?,
        };
        let mut failures = Vec::new();
        // Something was written: a partial apply is still this profile's.
        let mut landed = false;
        for h in self.handles() {
            let snap = h.snapshot();
            let saving = snap
                .settings
                .get(SettingKey::SaveToDevice.as_str())
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if startup && saving {
                info!(
                    "{}: in save-to-device mode, startup profile skipped",
                    h.model.name
                );
                continue;
            }
            // The device's own stem, else any PID of its model (receiver vs.
            // wired path); not for another device paired to a model's receiver.
            let m = h.model;
            let own = snap.id.config_stem();
            let Some(dev_map) = profile.devices.get(&own).or_else(|| {
                if !m.claims(&snap.id) {
                    return None;
                }
                m.product_ids.iter().find_map(|pid| {
                    profile
                        .devices
                        .get(&format!("{:04x}_{pid:04x}", m.vendor_id))
                })
            }) else {
                continue;
            };
            // Offline (placeholder / unplugged) devices are skipped like
            // absent ones: the rest of the profile still applies.
            if !snap.connected {
                info!("{}: not connected, profile skipped", m.name);
                continue;
            }
            if saving {
                failures.push(format!(
                    "{}: leave save-to-device mode before applying a profile",
                    m.name
                ));
                continue;
            }
            let controls = snap.controls;
            for (k, v) in settings_from_profile_device(dev_map) {
                let key = match SettingKey::parse(&k) {
                    Some(key) if profile_skips(key, &controls) => continue,
                    Some(key) => key,
                    None => {
                        failures.push(format!("{} {k}: unknown setting", m.name));
                        continue;
                    }
                };
                match h
                    .set_from_profile(key, profile_value(key, v, &controls))
                    .await
                {
                    Ok(_) => landed = true,
                    // Refused before it reached the device: only this key.
                    Err(error) if Refused::code(&error) == "invalid_value" => {
                        failures.push(format!("{} {k}: {error:#}", m.name));
                    }
                    // A device that failed (or a worker that does not answer)
                    // would make every later key wait out its own I/O.
                    Err(error) => {
                        landed |= failed_write_landed(
                            &error,
                            &[key],
                            &snap.settings,
                            &h.snapshot().settings,
                        );
                        failures.push(format!(
                            "{} {k}: {error:#} (its other settings were skipped)",
                            m.name
                        ));
                        break;
                    }
                }
            }
            let _ = self.events.send(AdapterEvent::Updated(h.snapshot()));
        }
        if let Some(layout) = profile.mixer.filter(|_| !startup) {
            // Waits for the graph (child processes): off the runtime.
            let mixer = self.mixer.clone();
            match tokio::task::spawn_blocking(move || mixer.set_live(layout)).await {
                Ok(Ok(_)) => landed = true,
                Ok(Err(PatchError::Invalid(e))) => failures.push(format!("mixer layout: {e}")),
                Ok(Err(PatchError::Io(e))) => failures.push(format!("mixer layout: {e:#}")),
                Ok(Err(PatchError::Kept(e))) => {
                    landed = true;
                    failures.push(format!("mixer layout: {e:#}"));
                }
                Err(e) => failures.push(format!("mixer task: {e}")),
            }
        }
        if !failures.is_empty() {
            let error = anyhow::anyhow!("profile partially applied: {}", failures.join("; "));
            // The live state is part this profile's now, not the old one's:
            // the next start must not apply the old one over it. (At start
            // `name` is the last profile already; it is tried again next time.)
            if landed && !startup {
                let (paths, name) = (self.paths.clone(), name.to_string());
                let recorded = blocking(move || {
                    update_app_config(&paths, |cfg| {
                        cfg.last_profile = Some(name);
                        cfg.last_profile_modified = true;
                        Ok(())
                    })
                })
                .await;
                if let Err(e) = recorded {
                    return Err(error.context(format!(
                        "it could not be recorded as the last profile either: {e:#}"
                    )));
                }
            }
            return Err(error);
        }
        let (paths, owned) = (self.paths.clone(), name.to_string());
        blocking(move || set_last_profile(&paths, &owned))
            .await
            .with_context(|| {
                format!("applied {name:?}, but it could not be recorded as the last profile")
            })?;
        info!("applied profile {name}");
        Ok(())
    }

    /// Delete a profile and forget it as the one applied at start.
    async fn delete_profile(&self, name: &str) -> Result<()> {
        let _one_at_a_time = self.profiles.lock().await;
        let (paths, name) = (self.paths.clone(), name.to_string());
        blocking(move || {
            if !delete_profile(&paths, &name)? {
                return Err(Refused::new("not_found", format!("no profile {name:?}")).into());
            }
            update_app_config(&paths, |cfg| {
                if cfg.last_profile.as_deref() == Some(name.as_str()) {
                    cfg.last_profile = None;
                    cfg.last_profile_modified = false;
                }
                Ok(())
            })
            .map(drop)
            .with_context(|| {
                format!("deleted {name:?}, but it could not be forgotten as the startup profile")
            })
        })
        .await
    }

    /// Re-saving keeps what the live state does not have: the stored layout
    /// while the mixer is off, and the sections of devices not connected.
    async fn save_profile(&self, name: &str) -> Result<()> {
        let _one_at_a_time = self.profiles.lock().await;
        self.run_profile_work(self.save_profile_locked(name)).await
    }

    async fn save_profile_locked(&self, name: &str) -> Result<()> {
        let old = match load_profile(&self.paths, name) {
            Ok(old) => Some(old),
            Err(e)
                if e.root_cause()
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(e) => return Err(e.context("the saved profile could not be read, so it is kept")),
        };
        // Decide which sections to replace and what replaces them from the
        // same snapshot, even if a device disconnects during this save.
        let snapshots: Vec<_> = self
            .handles()
            .iter()
            .map(|h| (h.model, h.snapshot()))
            .collect();
        let (mut devices, old_mixer) = match old {
            Some(old) => {
                // A connected device owns every stem of its model, unless it
                // is another device on the model's receiver (as applied).
                let live = |stem: &String| {
                    snapshots.iter().any(|(m, snap)| {
                        snap.connected
                            && (*stem == snap.id.config_stem()
                                || m.claims(&snap.id)
                                    && m.product_ids.iter().any(|pid| {
                                        *stem == format!("{:04x}_{pid:04x}", m.vendor_id)
                                    }))
                    })
                };
                let mut devices = old.devices;
                devices.retain(|stem, _| !live(stem));
                (devices, old.mixer)
            }
            None => Default::default(),
        };
        for (_, snap) in snapshots {
            // Only what ApplyProfile can write back (no read-only or stale keys).
            let m: std::collections::BTreeMap<_, _> = snap
                .settings
                .iter()
                .filter(|(k, _)| {
                    snap.controls.iter().any(|c| {
                        c.key.as_str() == k.as_str()
                            && !c.read_only
                            && !c.persistent
                            && c.blocked.is_none()
                            && c.key != SettingKey::OnboardWrites
                    })
                })
                .map(|(k, v)| (k.clone(), TomlSetting::from(v)))
                .collect();
            // An offline handle's last state never replaces a saved section.
            if !m.is_empty() {
                if snap.connected {
                    devices.insert(snap.id.config_stem(), m);
                } else {
                    devices.entry(snap.id.config_stem()).or_insert(m);
                }
            }
        }
        // The file in memory: a fader drag not yet written counts. Unreadable,
        // no profile is saved (it would silently lack its layout).
        let mixer = self.mixer.clone();
        let state = tokio::task::spawn_blocking(move || mixer.state())
            .await
            .context("mixer task")?
            .context("the mixer layout could not be read")?;
        let profile = ProfileFile {
            version: 1,
            name: name.to_string(),
            devices,
            mixer: profile_layout(&state.file).or(old_mixer),
        };
        let (paths, name) = (self.paths.clone(), name.to_string());
        blocking(move || {
            save_profile(&paths, &profile)?;
            set_last_profile(&paths, &name).with_context(|| {
                format!("saved {name:?}, but it could not be recorded as the last profile")
            })
        })
        .await
    }

    pub async fn shutdown(&self) {
        // A pass in flight finishes first: what it opened is in `devices`
        // below, and no driver open (ChatMix) lands after the audio reset.
        // Bounded: a stop that outlasts systemd's timeout restores no audio.
        self.stopping.store(true, Ordering::Relaxed);
        let _pass = tokio::time::timeout(PASS_WAIT, self.discovering.lock())
            .await
            .inspect_err(|_| warn!("shutdown: a discovery pass still runs; not waiting for it"));
        let handles: Vec<_> = lock(&self.devices).drain().map(|(_, h)| h).collect();
        stop_all(&handles).await;
        // Capture closed, worker ended, the sink unmuted; and the mixer's
        // graph down. At once: each may wait out its own 15 s.
        let (voice, mixer) = (self.voice.clone(), self.mixer.clone());
        let _ = tokio::join!(
            tokio::task::spawn_blocking(move || voice.shutdown()),
            tokio::task::spawn_blocking(move || mixer.shutdown()),
        );
        // Tests share the session's audio with the running hakod: never torn down.
        if !cfg!(test) {
            if let Err(e) = self.audio.reset_all() {
                warn!("audio teardown: {e:#}");
            }
        }
        // After the audio: its threads are joined (no bound).
        let net = self.net.clone();
        let _ = tokio::task::spawn_blocking(move || net.shutdown()).await;
        self.remap.shutdown();
        let _ = self.events.send(AdapterEvent::ShuttingDown);
    }
}

/// Shut the workers down and wait for them.
async fn stop_all(handles: &[DeviceHandle]) {
    if handles.is_empty() {
        return;
    }
    let acks: Vec<_> = handles.iter().map(DeviceHandle::shutdown).collect();
    tokio::task::spawn_blocking(move || {
        // ponytail: shared 2 s budget; a wedged device is abandoned, not joined.
        let deadline = Instant::now() + Duration::from_secs(2);
        for ack in acks {
            let _ = ack.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    })
    .await
    .ok();
}

/// `f` (config writes: fsync) on the blocking pool, off the runtime's workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("config task: {e}")))
}

/// A panic elsewhere must not take every later request down with it: the
/// guarded maps stay consistent between statements.
fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A timeout can still land, and a driver may fail to persist an applied value.
fn failed_write_landed(
    error: &anyhow::Error,
    keys: &[SettingKey],
    before: &SettingsMap,
    after: &SettingsMap,
) -> bool {
    Refused::code(error) == "busy"
        || keys
            .iter()
            .any(|k| before.get(k.as_str()) != after.get(k.as_str()))
}

fn set_last_profile(paths: &ConfigPaths, name: &str) -> Result<()> {
    update_app_config(paths, |cfg| {
        cfg.last_profile = Some(name.to_string());
        cfg.last_profile_modified = false;
        Ok(())
    })
    .map(drop)
}

/// The mixer layout a profile stores: the live one while the mixer is on,
/// without solo (a momentary state).
fn profile_layout(file: &MixerFile) -> Option<Scene> {
    let mut live = file.enabled.then(|| file.live.clone())?;
    for input in &mut live.inputs {
        input.solo = false;
    }
    Some(live)
}

/// `request`'s fields over `current`: a field an older UI does not send keeps
/// its value instead of taking the serde default.
fn overlay(current: &AppSettings, request: serde_json::Value) -> serde_json::Value {
    match (serde_json::to_value(current), request) {
        (Ok(serde_json::Value::Object(mut merged)), serde_json::Value::Object(mut fields)) => {
            if let Some(after) = fields.remove("topbar") {
                let before = fields
                    .remove("topbar_before")
                    .unwrap_or_else(|| serde_json::json!({}));
                merge_edits(&mut merged["topbar"], &before, after);
            }
            merged.extend(fields);
            serde_json::Value::Object(merged)
        }
        (_, request) => request,
    }
}

/// Keep concurrent edits to untouched fields. A colour missing from `after`
/// is a reset only if this window actually saw the override in `before`.
fn merge_edits(
    current: &mut serde_json::Value,
    before: &serde_json::Value,
    after: serde_json::Value,
) {
    use serde_json::Value::Object;
    match (current, before, after) {
        (Object(saved), Object(old), Object(new)) => {
            saved.retain(|k, _| !old.contains_key(k) || new.contains_key(k));
            for (key, value) in new {
                match (old.get(&key), saved.get_mut(&key)) {
                    (Some(previous), _) if previous == &value => continue,
                    (Some(previous), Some(existing)) => merge_edits(existing, previous, value),
                    _ => {
                        saved.insert(key, value);
                    }
                }
            }
        }
        (saved, _, value) => *saved = value,
    }
}

/// Settings checks that are the caller's fault (`invalid_value`).
fn validate_settings(s: &AppSettings) -> Result<(), String> {
    s.aux_effects.validate()?;
    hako_core::topbar::validate(&s.topbar)?;
    if !s.log_level.is_empty() && !LOG_LEVELS.contains(&s.log_level.as_str()) {
        return Err(format!(
            "log level must be one of {}",
            LOG_LEVELS.join(", ")
        ));
    }
    if audio_latency_samples(&s.audio_latency).is_none() {
        let presets: Vec<_> = AUDIO_LATENCIES.iter().map(|(name, _)| *name).collect();
        return Err(format!(
            "audio latency must be one of {}",
            presets.join(", ")
        ));
    }
    Ok(())
}

/// The configured latency preset in samples (an unknown one: the default).
fn latency_samples(cfg: Option<&AppConfig>) -> u32 {
    let balanced = AUDIO_LATENCIES[1].1;
    cfg.and_then(|cfg| audio_latency_samples(&cfg.audio_latency))
        .unwrap_or(balanced)
}

/// Wait after the `n`th consecutive failed open (n >= 1): one discovery
/// period, doubling, capped.
fn backoff(n: u32) -> Duration {
    DISCOVERY_PERIOD
        .saturating_mul(1 << (n.max(1) - 1).min(5))
        .min(MAX_BACKOFF)
}

/// A saved slider value the device's control no longer accepts (e.g. off its
/// step grid in an older profile) becomes the nearest one it does, as saved
/// device settings are repaired.
fn profile_value(key: SettingKey, value: SettingValue, controls: &[SettingMeta]) -> SettingValue {
    controls
        .iter()
        .find(|m| m.key == key)
        .and_then(|m| m.nearest_valid(&value))
        .unwrap_or(value)
}

/// Profile keys never applied: onboard memory writes (profiles re-apply at
/// every start: flash wear) and the opt-in that allows them, plus the old
/// headset line-in keys older profiles hold (line-in is a mixer input now).
fn profile_skips(key: SettingKey, controls: &[SettingMeta]) -> bool {
    matches!(
        key,
        SettingKey::OnboardWrites | SettingKey::AuxEnabled | SettingKey::AuxCapturePercent
    ) || controls.iter().any(|c| c.key == key && c.persistent)
}

fn retry_key(m: &Model) -> (u16, u16) {
    (m.vendor_id, m.product_ids[0])
}

/// Models of handles whose driver crashed their worker or that lost their
/// device while its nodes stayed, still backing off: those are reopened with
/// backoff too.
fn crash_skips(handles: &[DeviceHandle], now: Instant) -> Vec<&'static Model> {
    handles
        .iter()
        .filter(|h| {
            let s = h.snapshot();
            !s.connected
                && worker::crashes(&s.id.key()).is_some_and(|(n, at)| now < at + backoff(n))
        })
        .map(|h| h.model)
        .collect()
}

/// Connected models discovery leaves alone this pass: all but the `multi`
/// ones (receivers) whose rescan is due, decided once per model (a receiver
/// hosts several devices). Forgets the rescans of models no longer connected.
fn rescan_skips(
    connected: &[(&'static Model, DeviceId)],
    rescanned: &mut HashMap<(u16, u16), Instant>,
    now: Instant,
) -> Vec<&'static Model> {
    let mut models: Vec<&'static Model> = Vec::new();
    for (m, _) in connected {
        if !models.iter().any(|s| s.same(m)) {
            models.push(m);
        }
    }
    rescanned.retain(|k, _| models.iter().any(|m| retry_key(m) == *k));
    models.retain(|m| {
        let due = m.multi
            && rescanned
                .get(&retry_key(m))
                .is_none_or(|&at| now >= at + drivers::RESCAN);
        if due {
            rescanned.insert(retry_key(m), now);
        }
        !due
    });
    models
}

/// A model unplugged (or replugged: new nodes) since it failed to open gets
/// its next open at once, and its error pushed again.
fn forget_unplugged(retry: &mut HashMap<(u16, u16), Retry>, present: &Present) {
    retry.retain(|_, (.., nodes)| present.iter().any(|d| nodes.contains(&d.sys)));
}

/// A probed device first opened by the generic probe gets its specific model
/// once that one's interface appears: a connected new handle takes the
/// device's handles of another model out of `map`; one that is not (its open
/// failed) is dropped instead, and they stay.
/// Returns (handles to add, handles taken out, handles dropped).
fn supersede(
    map: &mut HashMap<String, DeviceHandle>,
    handles: Vec<DeviceHandle>,
) -> (Vec<DeviceHandle>, Vec<DeviceHandle>, Vec<DeviceHandle>) {
    let (mut kept, mut replaced, mut dropped) = (Vec::new(), Vec::new(), Vec::new());
    for h in handles {
        let other = |old: &DeviceHandle| old.model.same_ids(h.model) && !old.model.same(h.model);
        if h.snapshot().connected {
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, old)| other(old))
                .map(|(k, _)| k.clone())
                .collect();
            replaced.extend(keys.iter().filter_map(|k| map.remove(k)));
            kept.push(h);
        } else if map
            .values()
            .any(|old| other(old) && old.snapshot().connected)
        {
            dropped.push(h);
        } else {
            kept.push(h);
        }
    }
    (kept, replaced, dropped)
}

/// sysfs paths of `model`'s nodes in `present`.
fn model_nodes(model: &Model, present: &Present) -> Vec<PathBuf> {
    present
        .iter()
        .filter(|d| d.vendor_id == model.vendor_id && model.product_ids.contains(&d.product_id))
        .map(|d| d.sys.clone())
        .collect()
}

fn present_nodes() -> Result<Present> {
    crate::hid::enumerate_hidraw()
}

/// Every table model, then a runtime-probed model for each present VID:PID
/// no table lists.
fn all_models(present: &Present) -> impl Iterator<Item = &'static Model> + '_ {
    let mut unlisted: Vec<(u16, u16)> = present
        .iter()
        .map(|d| (d.vendor_id, d.product_id))
        .filter(|&(v, p)| {
            !drivers::models().any(|m| m.vendor_id == v && m.product_ids.contains(&p))
        })
        .collect();
    unlisted.sort_unstable();
    unlisted.dedup();
    drivers::models().chain(unlisted.into_iter().filter_map(move |(v, p)| {
        let nodes: Vec<&HidDeviceInfo> = present
            .iter()
            .filter(|d| d.vendor_id == v && d.product_id == p)
            .collect();
        // A probe bug skips its device, not every discovery pass.
        catch_unwind(AssertUnwindSafe(|| drivers::fallback_model(&nodes))).unwrap_or_else(|_| {
            warn!("{v:04x}:{p:04x}: driver probe crashed");
            None
        })
    }))
}

/// Blocking discovery body (called from spawn_blocking): open every present
/// model not in `skip`; failures become placeholders. Also returns every
/// model tried, whether it yielded a device, and its open error. `connected`
/// lists the open devices a rescanned `multi` model must not return again,
/// `reopened` the models whose disconnected handle an open takes over.
/// Once `stopping` is set, no further model is opened.
fn discover_blocking(
    mut ctx: DriverCtx,
    skip: &[&'static Model],
    connected: &[(&'static Model, DeviceId)],
    reopened: &[&'static Model],
    present: &Present,
    stopping: &AtomicBool,
) -> (Opened, Attempted) {
    let mut out = Vec::new();
    let mut attempted = Vec::new();
    for model in all_models(present) {
        if stopping.load(Ordering::Relaxed) {
            break;
        }
        if skip.iter().any(|m| m.same(model)) {
            continue;
        }
        let Some(pid) = model.product_ids.iter().copied().find(|&pid| {
            present
                .iter()
                .any(|d| d.vendor_id == model.vendor_id && d.product_id == pid)
        }) else {
            continue;
        };
        ctx.vendor_id = model.vendor_id;
        ctx.open = connected
            .iter()
            .filter(|(m, _)| m.same(model))
            .map(|(_, id)| id.clone())
            .collect();
        let rescan = !ctx.open.is_empty();
        ctx.reopen = reopened.iter().any(|m| m.same(model));
        // A driver bug fails only its own model (with backoff), not the pass.
        let opened = catch_unwind(AssertUnwindSafe(|| (model.open)(pid, &ctx)))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("driver crashed while opening")));
        match opened {
            Ok(adapters) => {
                // A receiver with nothing reachable backs off like a failure;
                // a rescan that finds nothing new is fine.
                attempted.push((model, rescan || !adapters.is_empty(), None));
                out.extend(adapters.into_iter().map(|a| (model, a)));
            }
            // Its open devices stay; the next rescan backs off.
            Err(e) if rescan => {
                warn!("{} rescan: {e:#}", model.name);
                attempted.push((model, false, Some(format!("{e:#}"))));
            }
            Err(e) => {
                warn!("{}: {e:#}", model.name);
                let placeholder = PlaceholderAdapter::permission_denied(
                    DeviceId {
                        vendor_id: model.vendor_id,
                        product_id: pid,
                        instance: "pending".into(),
                    },
                    model.kind,
                    model.name,
                    &e,
                );
                attempted.push((model, false, placeholder.snapshot().last_error));
                out.push((model, Box::new(placeholder) as Box<dyn DeviceAdapter>));
            }
        }
    }
    (out, attempted)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn settings_validation_rejects_unknown_log_levels() {
        let mut s = AppSettings::default();
        assert!(validate_settings(&s).is_ok());
        s.log_level = "loud".into();
        assert!(validate_settings(&s).is_err());
        s.log_level = String::new();
        assert!(validate_settings(&s).is_ok());
        s.audio_latency = "bogus".into();
        assert!(validate_settings(&s).is_err());
    }

    // Validated under the config lock, inside `block_in_place`.
    #[tokio::test(flavor = "multi_thread")]
    async fn set_config_refuses_bad_values_and_writes_nothing() {
        let hub = hub("set-config-bad");
        update_app_config(&hub.paths, |cfg| {
            cfg.audio_latency = "low".into();
            Ok(())
        })
        .unwrap();
        let before = std::fs::read(&hub.paths.config_toml).unwrap();
        let effect = serde_json::json!({"id": "bad id", "enabled": true,
            "kind": {"type": "noise_gate", "threshold_db": -40.0}});
        for params in [
            serde_json::json!({"audio_latency": "bogus"}),
            serde_json::json!({"aux_effects": {"effects": [effect]}}),
        ] {
            let got = hub
                .handle(IpcRequest {
                    id: serde_json::json!(1),
                    method: Method::SetConfig,
                    params: params.clone(),
                })
                .await;
            assert_eq!(got.error.unwrap().code, "invalid_value", "{params}");
            assert_eq!(std::fs::read(&hub.paths.config_toml).unwrap(), before);
        }
        close(hub);
    }

    #[test]
    fn first_retry_waits_one_discovery_period() {
        let secs: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [3, 6, 12, 24, 48, 60, 60, 60]);
    }

    #[test]
    fn profiles_skip_onboard_writes_and_the_old_line_in() {
        let controls = [SettingMeta::toggle(SettingKey::SaveToDevice, "Save").persistent()];
        assert!(profile_skips(SettingKey::SaveToDevice, &controls));
        assert!(profile_skips(SettingKey::OnboardWrites, &controls));
        assert!(profile_skips(SettingKey::AuxEnabled, &controls));
        assert!(profile_skips(SettingKey::AuxCapturePercent, &controls));
        assert!(!profile_skips(SettingKey::Dpi, &controls));
    }

    #[test]
    fn off_grid_profile_values_snap_to_the_control() {
        let controls = [SettingMeta::slider(
            SettingKey::Dpi,
            "DPI",
            100.0,
            16000.0,
            100.0,
        )];
        let dpi = |v| profile_value(SettingKey::Dpi, SettingValue::Int(v), &controls);
        assert_eq!(dpi(1234), SettingValue::Int(1200));
        assert_eq!(dpi(800), SettingValue::Int(800));
        let other = profile_value(SettingKey::ReportRate, SettingValue::Int(7), &controls);
        assert_eq!(other, SettingValue::Int(7));
    }

    /// Built by hand: `new` would touch the session's PipeWire graph.
    pub(crate) fn hub(name: &str) -> DaemonHub {
        let root = std::env::temp_dir().join(format!("hako-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root,
        };
        paths.ensure().unwrap();
        let (events, _) = broadcast::channel(8);
        let audio = Arc::new(AudioService::new());
        DaemonHub {
            // Off (no mixer.toml): never builds anything.
            mixer: Arc::new(MixerService::start(
                paths.clone(),
                audio.clone(),
                events.clone(),
                256,
            )),
            net: Arc::new(NetService::start(paths.clone(), events.clone(), None, None)),
            hotkeys: Arc::new(HotkeyService::start(paths.clone(), events.clone())),
            // Off (no voice.toml): never records, loads or types.
            voice: Arc::new(VoiceService::start_in(
                paths.clone(),
                crate::voice::Dirs {
                    models: paths.root.join("models"),
                    history: paths.root.join("voice"),
                    runtime: paths.root.join("run"),
                },
                events.clone(),
                Arc::default(),
                tokio::sync::mpsc::unbounded_channel().0,
            )),
            topbar: TopbarService::idle(),
            audio,
            meters: MeterService::new(),
            devices: Default::default(),
            remap: RemapEngine::start(paths.clone(), events.clone()),
            events,
            started: Instant::now(),
            last_profile_applied: Mutex::new(false),
            config_apply: Default::default(),
            profiles: Mutex::new(()),
            profile_work: Default::default(),
            retry: Default::default(),
            rescanned: Default::default(),
            discovering: Mutex::new(()),
            stopping: Arc::default(),
            background_error: Default::default(),
            jarvis: Default::default(),
            paths,
        }
    }

    pub(crate) fn close(hub: DaemonHub) {
        hub.net.shutdown();
        hub.remap.shutdown();
        hub.mixer.shutdown();
        hub.voice.shutdown();
        let _ = std::fs::remove_dir_all(&hub.paths.root);
    }

    /// A layout of one virtual output (never built: the mixer stays off).
    fn layout(id: &str) -> Scene {
        Scene {
            inputs: Vec::new(),
            outputs: vec![hako_core::mixer::Output {
                id: id.into(),
                label: "Test".into(),
                kind: hako_core::mixer::OutputKind::Virtual {
                    node_name: "hako-test-never-built".into(),
                },
                chain: Default::default(),
                gain_db: 0.0,
                mute: false,
                mono: false,
            }],
        }
    }

    #[test]
    fn a_saved_profile_holds_the_layout_of_a_mixer_that_is_on_without_solo() {
        let mut file = MixerFile {
            live: layout("B1"),
            ..MixerFile::default()
        };
        file.live.inputs.push(hako_core::mixer::Input {
            id: "game".into(),
            label: "Game".into(),
            kind: hako_core::mixer::InputKind::Virtual {
                node_name: "hako-test-never-built-in".into(),
                apps: Vec::new(),
            },
            chain: Default::default(),
            gain_db: -3.0,
            mute: false,
            solo: true,
            routes: vec!["B1".into()],
            chatmix: None,
        });
        assert_eq!(profile_layout(&file), None, "mixer off");
        file.enabled = true;
        let mut saved = file.live.clone();
        saved.inputs[0].solo = false;
        assert_eq!(profile_layout(&file), Some(saved));
    }

    #[tokio::test]
    async fn profiles_save_and_apply_the_mixer_layout() {
        let hub = hub("profile-mixer");
        let paths = hub.paths.clone();
        let live = || hub.mixer.state().unwrap().file;
        hub.mixer.set_live(layout("B1")).unwrap();

        // Mixer off: the profile has no layout, and applying it changes none.
        hub.save_profile("plain").await.unwrap();
        assert_eq!(load_profile(&paths, "plain").unwrap().mixer, None);

        let mut profile = ProfileFile {
            version: 1,
            name: "mix".into(),
            devices: Default::default(),
            mixer: Some(layout("B2")),
        };
        save_profile(&paths, &profile).unwrap();
        // The daemon's own apply at start leaves the mixer alone.
        hub.apply_profile("mix", true).await.unwrap();
        assert_eq!(live().live, layout("B1"));

        let mut events = hub.subscribe();
        hub.apply_profile("mix", false).await.unwrap();
        assert_eq!(live().live, layout("B2"));
        assert!(!live().enabled, "a profile never turns the mixer on");
        assert_eq!(
            hako_core::mixer::load_mixer(&paths).unwrap().live,
            layout("B2")
        );
        let mut updated = false;
        while let Ok(ev) = events.try_recv() {
            updated |= matches!(ev, AdapterEvent::MixerUpdated(s) if s.file.live == layout("B2"));
        }
        assert!(updated, "no MixerUpdated");

        hub.apply_profile("plain", false).await.unwrap();
        assert_eq!(live().live, layout("B2"), "no layout in the profile");

        // A hand-edited layout fails the apply and changes nothing.
        profile.name = "bad".into();
        profile.mixer = Some(layout("X9"));
        save_profile(&paths, &profile).unwrap();
        let err = hub.apply_profile("bad", false).await.unwrap_err();
        assert!(format!("{err:#}").contains("mixer layout"), "{err:#}");
        assert_eq!(live().live, layout("B2"));
        assert_eq!(
            load_app_config(&paths).unwrap().last_profile.as_deref(),
            Some("plain")
        );
        close(hub);
    }

    #[tokio::test]
    async fn deleting_a_profile_forgets_it_as_the_startup_one() {
        let hub = hub("profile-delete");
        hub.save_profile("p").await.unwrap();
        hub.save_profile("q").await.unwrap();
        let last = || load_app_config(&hub.paths).unwrap().last_profile;
        hub.delete_profile("p").await.unwrap();
        assert_eq!(list_profiles(&hub.paths).unwrap(), ["q"]);
        assert_eq!(last().as_deref(), Some("q"), "another profile's stays");
        hub.delete_profile("q").await.unwrap();
        assert_eq!(last(), None);
        assert!(hub.delete_profile("q").await.is_err(), "no such profile");
        close(hub);
    }

    #[tokio::test]
    async fn a_failed_delete_says_what_happened_and_an_unreadable_mixer_saves_no_profile() {
        let hub = hub("profile-errors");
        hub.save_profile("p").await.unwrap();
        std::fs::write(&hub.paths.config_toml, "last_profile = [").unwrap();
        let e = hub.delete_profile("p").await.unwrap_err();
        assert!(format!("{e:#}").contains("deleted \"p\", but"), "{e:#}");
        assert!(list_profiles(&hub.paths).unwrap().is_empty());
        let e = hub.save_profile("r").await.unwrap_err();
        assert!(format!("{e:#}").contains("saved \"r\", but"), "{e:#}");
        assert_eq!(list_profiles(&hub.paths).unwrap(), ["r"]);
        std::fs::remove_file(hub.paths.profiles_dir.join("r.toml")).unwrap();

        std::fs::remove_file(&hub.paths.config_toml).unwrap();
        std::fs::write(hako_core::mixer::mixer_path(&hub.paths), "version = \"x\"").unwrap();
        assert!(hub.save_profile("q").await.is_err());
        assert!(list_profiles(&hub.paths).unwrap().is_empty());
        close(hub);
    }

    /// A connected mouse with two sliders.
    struct Plain(DeviceId);

    impl DeviceAdapter for Plain {
        fn id(&self) -> &DeviceId {
            &self.0
        }
        fn snapshot(&self) -> hako_core::DeviceSnapshot {
            hako_core::DeviceSnapshot {
                id: self.0.clone(),
                kind: DeviceKind::Mouse,
                name: "Plain".into(),
                connected: true,
                batteries: vec![],
                settings: [("dpi".into(), SettingValue::Int(400))].into(),
                controls: vec![
                    SettingMeta::slider(SettingKey::Dpi, "DPI", 100.0, 1000.0, 1.0),
                    SettingMeta::slider(SettingKey::Brightness, "B", 0.0, 100.0, 1.0),
                ],
                last_error: None,
            }
        }
        fn set(&mut self, _: SettingKey, _: SettingValue) -> Result<()> {
            Ok(())
        }
        fn tick(&mut self) -> Result<()> {
            Ok(())
        }
        fn shutdown(&mut self) {}
    }

    #[tokio::test]
    async fn resaving_a_profile_keeps_what_the_live_state_lacks() {
        let hub = hub("profile-resave");
        let paths = hub.paths.clone();
        let model = drivers::models().next().unwrap();
        let id = DeviceId {
            vendor_id: model.vendor_id,
            product_id: model.product_ids[0],
            instance: "x".into(),
        };
        let dpi = |v| [("dpi".to_string(), TomlSetting::Int(v))].into();
        let profile = ProfileFile {
            version: 1,
            name: "p".into(),
            devices: [(id.config_stem(), dpi(800)), ("dead_beef".into(), dpi(900))].into(),
            mixer: Some(layout("B2")),
        };
        save_profile(&paths, &profile).unwrap();
        let h = DeviceHandle::spawn(
            model,
            Box::new(Plain(id.clone())),
            hub.events.clone(),
            Vec::new(),
            paths.clone(),
        )
        .unwrap();
        lock(&hub.devices).insert(id.key(), h.clone());

        // Mixer off, one device unplugged: both stay; the connected one is live.
        hub.save_profile("p").await.unwrap();
        let saved = load_profile(&paths, "p").unwrap();
        assert_eq!(saved.mixer, Some(layout("B2")));
        let dpi_of = |stem: &str| match saved.devices[stem]["dpi"] {
            TomlSetting::Int(v) => v,
            ref other => panic!("{other:?}"),
        };
        assert_eq!((dpi_of(&id.config_stem()), dpi_of("dead_beef")), (400, 900));

        // An unreadable profile is never replaced.
        let file = paths.profiles_dir.join("p.toml");
        std::fs::write(&file, "devices = [").unwrap();
        let e = hub.save_profile("p").await.unwrap_err();
        assert!(format!("{e:#}").contains("could not be read"), "{e:#}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "devices = [");
        stop_all(&[h]).await;
        close(hub);
    }

    #[tokio::test]
    async fn profile_applies_and_saves_wait_for_each_other() {
        let hub = hub("profile-lock");
        hub.save_profile("p").await.unwrap();
        let busy = hub.profiles.lock().await;
        let wait = Duration::from_millis(100);
        assert!(tokio::time::timeout(wait, hub.apply_profile("p", false))
            .await
            .is_err());
        assert!(tokio::time::timeout(wait, hub.save_profile("p"))
            .await
            .is_err());
        drop(busy);
        hub.apply_profile("p", true).await.unwrap();
        close(hub);
    }

    #[tokio::test]
    async fn startup_reads_the_profile_after_an_in_flight_selection() {
        let hub = hub("startup-selection");
        hub.save_profile("new").await.unwrap();
        hub.save_profile("old").await.unwrap();
        let busy = hub.profiles.lock().await;
        let finish_selection = async {
            set_last_profile(&hub.paths, "new").unwrap();
            drop(busy);
        };
        tokio::join!(biased; hub.maybe_apply_last_profile(), finish_selection);
        let cfg = load_app_config(&hub.paths).unwrap();
        assert_eq!(cfg.last_profile.as_deref(), Some("new"));
        close(hub);
    }

    #[tokio::test]
    async fn shutdown_waits_for_a_discovery_pass_that_then_opens_nothing() {
        let hub = hub("shutdown-pass");
        let pass = hub.discovering.lock().await;
        let wait = Duration::from_millis(100);
        assert!(tokio::time::timeout(wait, hub.shutdown()).await.is_err());
        // The pass in flight opens nothing more.
        let model = drivers::models().next().unwrap();
        let present = vec![HidDeviceInfo {
            path: PathBuf::from("/nonexistent/hidraw"),
            vendor_id: model.vendor_id,
            product_id: model.product_ids[0],
            interface: Some(0),
            uniq: String::new(),
            bus: crate::hid::BUS_USB,
            name: "Test".into(),
            sys: PathBuf::from("/nonexistent/sys"),
        }];
        let ctx = DriverCtx {
            paths: hub.paths.clone(),
            audio: hub.audio.clone(),
            open: Vec::new(),
            vendor_id: 0,
            reopen: false,
        };
        let (opened, attempted) = discover_blocking(ctx, &[], &[], &[], &present, &hub.stopping);
        assert!(opened.is_empty() && attempted.is_empty());
        drop(pass);
        close(hub);
    }

    #[test]
    fn a_receiver_with_several_devices_is_rescanned() {
        let receiver = drivers::models().find(|m| m.multi).unwrap();
        let device = |instance: &str| DeviceId {
            vendor_id: receiver.vendor_id,
            product_id: receiver.product_ids[0],
            instance: instance.into(),
        };
        let connected = [(receiver, device("1")), (receiver, device("2"))];
        let mut rescanned = HashMap::new();
        let t0 = Instant::now();
        assert!(rescan_skips(&connected, &mut rescanned, t0).is_empty());
        let skipped = rescan_skips(&connected, &mut rescanned, t0 + Duration::from_secs(1));
        assert_eq!(skipped.len(), 1);
        assert!(rescan_skips(&connected, &mut rescanned, t0 + drivers::RESCAN).is_empty());
        rescan_skips(&[], &mut rescanned, t0);
        assert!(rescanned.is_empty(), "no longer connected");
    }

    #[test]
    fn a_failed_open_is_forgotten_once_its_nodes_go() {
        let node = |sys: &str| HidDeviceInfo {
            path: PathBuf::from("/dev/hidraw0"),
            vendor_id: 0x1532,
            product_id: 0x026b,
            interface: Some(0),
            uniq: String::new(),
            bus: crate::hid::BUS_USB,
            name: "Keyboard".into(),
            sys: PathBuf::from(sys),
        };
        let failed = (
            3,
            Instant::now(),
            Some("denied".into()),
            vec!["/sys/a".into()],
        );
        let mut retry = HashMap::from([((0x1532, 0x026b), failed)]);
        forget_unplugged(&mut retry, &vec![node("/sys/a")]);
        assert_eq!(retry.len(), 1, "still plugged in");
        // Replugged: new nodes.
        forget_unplugged(&mut retry, &vec![node("/sys/b")]);
        assert!(retry.is_empty());
    }

    #[tokio::test]
    async fn a_probed_devices_specific_model_replaces_its_generic_one() {
        let hub = hub("supersede");
        let probed = |name| -> &'static Model {
            Box::leak(Box::new(Model {
                vendor_id: 0x1d50,
                product_ids: &[0x6a6b],
                kind: DeviceKind::Mouse,
                name,
                usbfs: false,
                multi: false,
                open: |_, _| Ok(Vec::new()),
            }))
        };
        let (generic, lamp) = (probed("Generic"), probed("Lamp"));
        let id = DeviceId {
            vendor_id: 0x1d50,
            product_id: 0x6a6b,
            instance: "x".into(),
        };
        let spawn = |m, a: Box<dyn DeviceAdapter>| {
            DeviceHandle::spawn(m, a, hub.events.clone(), Vec::new(), hub.paths.clone()).unwrap()
        };
        let mut map = HashMap::from([(id.key(), spawn(generic, Box::new(Plain(id.clone()))))]);

        // The specific open failed: the generic one stays.
        let error = anyhow::anyhow!("denied");
        let failed =
            PlaceholderAdapter::permission_denied(id.clone(), DeviceKind::Mouse, "L", &error);
        let (kept, replaced, dropped) = supersede(&mut map, vec![spawn(lamp, Box::new(failed))]);
        assert_eq!((kept.len(), replaced.len(), dropped.len()), (0, 0, 1));
        assert!(map[&id.key()].model.same(generic));
        let mut stop = dropped;

        // It opened: it takes over.
        let opened = spawn(lamp, Box::new(Plain(id.clone())));
        let (kept, replaced, dropped) = supersede(&mut map, vec![opened]);
        assert_eq!((kept.len(), replaced.len(), dropped.len()), (1, 1, 0));
        assert!(map.is_empty() && replaced[0].model.same(generic));
        stop.extend(kept.into_iter().chain(replaced));
        stop_all(&stop).await;
        close(hub);
    }

    #[tokio::test]
    async fn a_profile_stops_writing_to_a_worker_that_does_not_answer() {
        let hub = hub("profile-stopped");
        let model = drivers::models().next().unwrap();
        let id = DeviceId {
            vendor_id: model.vendor_id,
            product_id: model.product_ids[0],
            instance: "stopped".into(),
        };
        let settings = [("dpi", 800), ("brightness", 50)]
            .map(|(k, v)| (k.to_string(), TomlSetting::Int(v)))
            .into();
        let profile = ProfileFile {
            version: 1,
            name: "p".into(),
            devices: [(id.config_stem(), settings)].into(),
            mixer: None,
        };
        save_profile(&hub.paths, &profile).unwrap();
        let h = DeviceHandle::spawn(
            model,
            Box::new(Plain(id.clone())),
            hub.events.clone(),
            Vec::new(),
            hub.paths.clone(),
        )
        .unwrap();
        // Its worker is gone, the handle (and its snapshot) stays.
        h.shutdown().recv().unwrap();
        lock(&hub.devices).insert(id.key(), h);

        let e = format!("{:#}", hub.apply_profile("p", false).await.unwrap_err());
        assert!(e.contains("other settings were skipped"), "{e}");
        assert_eq!(e.matches("worker stopped").count(), 1, "{e}");
        close(hub);
    }

    #[tokio::test]
    async fn lan_audio_is_served_over_ipc() {
        let hub = hub("net");
        let call = |method, params| IpcRequest {
            id: serde_json::json!(1),
            method,
            params,
        };
        let got = hub
            .handle(call(Method::GetNet, serde_json::Value::Null))
            .await;
        let state: hako_core::net::NetState = serde_json::from_value(got.result.unwrap()).unwrap();
        assert!(!state.enabled);
        let ops = serde_json::json!({"ops": [{"op": "set_name", "name": "Desk"}]});
        let set = hub.handle(call(Method::PatchNet, ops)).await;
        assert_eq!(set.result.unwrap()["name"], "Desk");
        let ops = serde_json::json!({"ops": [{"op": "forget", "id": "nope"}]});
        let bad = hub.handle(call(Method::PatchNet, ops)).await;
        assert_eq!(bad.error.unwrap().code, "invalid_value");
        close(hub);
    }

    #[tokio::test]
    async fn voice_is_served_over_ipc() {
        let hub = hub("voice");
        let call = |method, params| IpcRequest {
            id: serde_json::json!(1),
            method,
            params,
        };
        let got = hub
            .handle(call(Method::GetVoice, serde_json::Value::Null))
            .await;
        let state: hako_core::voice::VoiceState =
            serde_json::from_value(got.result.unwrap()).unwrap();
        assert_eq!(state.engine, hako_core::voice::EngineStatus::Off);
        let ops = serde_json::json!({"ops": [{"op": "set_language", "language": "de"}]});
        let set = hub.handle(call(Method::PatchVoice, ops)).await;
        assert_eq!(set.result.unwrap()["file"]["language"], "de");
        let ops = serde_json::json!({"ops": [{"op": "download", "id": "nope", "quant": "Q8_0"}]});
        let bad = hub.handle(call(Method::PatchVoice, ops)).await;
        assert_eq!(bad.error.unwrap().code, "invalid_value");
        let start = serde_json::json!({"action": "start"});
        let off = hub.handle(call(Method::VoiceControl, start)).await;
        assert_eq!(off.error.unwrap().code, "invalid_value");
        close(hub);
    }

    #[tokio::test]
    async fn offline_devices_do_not_fail_a_profile() {
        let hub = hub("offline");
        let paths = hub.paths.clone();
        let model = drivers::models().next().unwrap();
        let id = DeviceId {
            vendor_id: model.vendor_id,
            product_id: model.product_ids[0],
            instance: "pending".into(),
        };
        let profile = ProfileFile {
            version: 1,
            name: "p".into(),
            devices: [(
                id.config_stem(),
                [("dpi".to_string(), TomlSetting::Int(800))].into(),
            )]
            .into(),
            mixer: None,
        };
        save_profile(&paths, &profile).unwrap();
        let placeholder = PlaceholderAdapter::permission_denied(
            id.clone(),
            model.kind,
            model.name,
            &anyhow::anyhow!("gone"),
        );
        let h = DeviceHandle::spawn(
            model,
            Box::new(placeholder),
            hub.events.clone(),
            Vec::new(),
            paths.clone(),
        )
        .unwrap();
        lock(&hub.devices).insert(id.key(), h);

        hub.apply_profile("p", false).await.unwrap();
        assert_eq!(
            load_app_config(&paths).unwrap().last_profile.as_deref(),
            Some("p")
        );
        close(hub);
    }

    #[tokio::test]
    async fn failure_to_read_the_profile_marker_is_reported() {
        let hub = hub("marker-read");
        let mut events = hub.subscribe();
        std::fs::write(&hub.paths.config_toml, "broken = [").unwrap();
        hub.record_modified().await;
        let AdapterEvent::Error { message, .. } = events.try_recv().unwrap() else {
            panic!("missing marker error");
        };
        assert!(
            message.contains("could not be marked modified"),
            "{message}"
        );
        assert_eq!(
            std::fs::read_to_string(&hub.paths.config_toml).unwrap(),
            "broken = ["
        );
        close(hub);
    }

    #[tokio::test]
    async fn a_setting_changed_after_a_profile_keeps_the_start_from_reapplying_it() {
        let hub = hub("profile-modified");
        let model = drivers::models().next().unwrap();
        let id = DeviceId {
            vendor_id: model.vendor_id,
            product_id: model.product_ids[0],
            instance: "x".into(),
        };
        let h = DeviceHandle::spawn(
            model,
            Box::new(Plain(id.clone())),
            hub.events.clone(),
            Vec::new(),
            hub.paths.clone(),
        )
        .unwrap();
        lock(&hub.devices).insert(id.key(), h.clone());
        let modified = || load_app_config(&hub.paths).unwrap().last_profile_modified;
        let set = |dpi: i64| IpcRequest {
            id: serde_json::json!(1),
            method: Method::Set,
            params: serde_json::to_value(SetParams {
                device_id: id.clone(),
                key: SettingKey::Dpi,
                value: SettingValue::Int(dpi),
            })
            .unwrap(),
        };

        // No profile applied: nothing to mark.
        assert!(hub.handle(set(500)).await.error.is_none());
        assert!(!modified());

        hub.save_profile("p").await.unwrap();
        let last = || load_app_config(&hub.paths).unwrap().last_profile;
        let settings = [
            ("dpi".to_string(), TomlSetting::Int(800)),
            ("bogus".to_string(), TomlSetting::Int(1)),
        ];
        let bad = ProfileFile {
            version: 1,
            name: "bad".into(),
            devices: [(id.config_stem(), settings.into())].into(),
            mixer: None,
        };
        save_profile(&hub.paths, &bad).unwrap();
        // A profile's own writes are not the user's (the start's apply of
        // this one fails part-way, so nothing clears the flag after its DPI
        // write; the start records nothing).
        assert!(hub.apply_profile("bad", true).await.is_err());
        assert!(!modified());
        assert_eq!(last().as_deref(), Some("p"));
        // Applied by the user, what landed is its: the last profile, marked
        // modified, so the next start applies neither it nor "p" over it.
        assert!(hub.apply_profile("bad", false).await.is_err());
        assert_eq!(last().as_deref(), Some("bad"));
        assert!(modified());
        hub.save_profile("p").await.unwrap();
        // Neither is the onboard-writes opt-in.
        hub.mark_profile_modified(&[SettingKey::OnboardWrites], &[])
            .await;
        assert!(!modified());

        assert!(hub.handle(set(600)).await.error.is_none());
        assert!(modified());
        assert!(hub.hub_state().await.last_profile_modified);

        // The start leaves the live settings alone.
        let mut events = hub.subscribe();
        hub.maybe_apply_last_profile().await;
        assert!(modified());
        while let Ok(ev) = events.try_recv() {
            assert!(!matches!(ev, AdapterEvent::Updated(_)), "applied: {ev:?}");
        }

        hub.save_profile("p").await.unwrap();
        assert!(!modified(), "saved");
        let colour = IpcRequest {
            id: serde_json::json!(1),
            method: Method::SetMany,
            params: serde_json::to_value(SetManyParams {
                device_id: id.clone(),
                values: vec![(SettingKey::Brightness, SettingValue::Int(10))],
            })
            .unwrap(),
        };
        assert!(hub.handle(colour).await.error.is_none());
        assert!(modified(), "SetMany");
        hub.apply_profile("p", false).await.unwrap();
        assert!(!modified(), "applied");
        assert!(hub.handle(set(700)).await.error.is_none());
        hub.delete_profile("p").await.unwrap();
        assert!(!modified(), "forgotten");
        stop_all(&[h]).await;
        close(hub);
    }

    /// Plain, but it keeps what it is set to and every write then fails
    /// (sent, not saved).
    struct Unsaved(DeviceId, SettingsMap);

    impl DeviceAdapter for Unsaved {
        fn id(&self) -> &DeviceId {
            &self.0
        }
        fn snapshot(&self) -> hako_core::DeviceSnapshot {
            hako_core::DeviceSnapshot {
                settings: self.1.clone(),
                ..Plain(self.0.clone()).snapshot()
            }
        }
        fn set(&mut self, key: SettingKey, value: SettingValue) -> Result<()> {
            self.1.insert(key.as_str().into(), value);
            anyhow::bail!("applied, but not saved")
        }
        fn tick(&mut self) -> Result<()> {
            Ok(())
        }
        fn shutdown(&mut self) {}
    }

    #[tokio::test]
    async fn a_failed_write_that_changed_the_device_marks_the_profile_modified() {
        let hub = hub("profile-failed-write");
        let model = fake_model(0x6a75);
        let id = fake_id(model, "x");
        let unsaved = Unsaved(id.clone(), [("dpi".into(), SettingValue::Int(400))].into());
        let h = DeviceHandle::spawn(
            model,
            Box::new(unsaved),
            hub.events.clone(),
            Vec::new(),
            hub.paths.clone(),
        )
        .unwrap();
        lock(&hub.devices).insert(id.key(), h.clone());
        hub.save_profile("p").await.unwrap();
        let modified = || load_app_config(&hub.paths).unwrap().last_profile_modified;
        let set = |dpi: i64| IpcRequest {
            id: serde_json::json!(1),
            method: Method::Set,
            params: serde_json::to_value(SetParams {
                device_id: id.clone(),
                key: SettingKey::Dpi,
                value: SettingValue::Int(dpi),
            })
            .unwrap(),
        };

        // Refused before it reached the device: nothing changed.
        let refused = hub.handle(set(5)).await.error.unwrap();
        assert_eq!(refused.code, "invalid_value");
        assert!(!modified());
        let failed = hub.handle(set(500)).await.error.unwrap();
        assert_eq!(failed.code, "io");
        assert!(modified(), "the device has the new value");
        stop_all(&[h]).await;
        close(hub);
    }

    #[tokio::test]
    async fn a_profile_stops_writing_to_a_device_that_failed() {
        let hub = hub("profile-io");
        let model = fake_model(0x6a7b);
        let id = fake_id(model, "x");
        let unsaved = Unsaved(id.clone(), [("dpi".into(), SettingValue::Int(400))].into());
        let h = DeviceHandle::spawn(
            model,
            Box::new(unsaved),
            hub.events.clone(),
            Vec::new(),
            hub.paths.clone(),
        )
        .unwrap();
        lock(&hub.devices).insert(id.key(), h.clone());
        let settings = [("brightness", 50), ("dpi", 800)]
            .map(|(k, v)| (k.to_string(), TomlSetting::Int(v)))
            .into();
        let profile = ProfileFile {
            version: 1,
            name: "p".into(),
            devices: [(id.config_stem(), settings)].into(),
            mixer: None,
        };
        save_profile(&hub.paths, &profile).unwrap();

        let e = format!("{:#}", hub.apply_profile("p", false).await.unwrap_err());
        assert!(
            e.contains("brightness") && e.contains("other settings were skipped"),
            "{e}"
        );
        assert_eq!(h.snapshot().settings["dpi"], SettingValue::Int(400), "{e}");
        assert_eq!(h.snapshot().settings["brightness"], SettingValue::Int(50));
        let cfg = load_app_config(&hub.paths).unwrap();
        assert_eq!(cfg.last_profile.as_deref(), Some("p"));
        assert!(cfg.last_profile_modified);
        stop_all(&[h]).await;
        close(hub);
    }

    #[tokio::test]
    async fn a_failed_startup_profile_is_kept_for_a_ui_that_connects_later() {
        let hub = hub("startup-error");
        update_app_config(&hub.paths, |cfg| {
            cfg.last_profile = Some("gone".into());
            Ok(())
        })
        .unwrap();
        hub.maybe_apply_last_profile().await;
        let e = hub.hub_state().await.health.last_error.unwrap();
        assert!(e.contains("Startup profile gone"), "{e}");
        close(hub);
    }

    #[tokio::test]
    async fn a_missing_profile_is_not_found() {
        let hub = hub("profile-missing");
        let call = |method| IpcRequest {
            id: serde_json::json!(1),
            method,
            params: serde_json::json!({"name": "gone"}),
        };
        for method in [Method::ApplyProfile, Method::DeleteProfile] {
            let got = hub.handle(call(method)).await;
            assert_eq!(got.error.unwrap().code, "not_found", "{method:?}");
        }
        close(hub);
    }

    /// A device the test drives: its kind, and what the hub did to it.
    #[derive(Clone)]
    struct Probe {
        kind: Arc<std::sync::Mutex<DeviceKind>>,
        sets: Arc<std::sync::Mutex<Vec<SettingKey>>>,
        shutdowns: Arc<std::sync::atomic::AtomicUsize>,
        panics: bool,
    }

    impl Probe {
        fn new(kind: DeviceKind) -> Self {
            Self {
                kind: Arc::new(std::sync::Mutex::new(kind)),
                sets: Arc::default(),
                shutdowns: Arc::default(),
                panics: false,
            }
        }

        fn shutdowns(&self) -> usize {
            self.shutdowns.load(Ordering::SeqCst)
        }
    }

    /// A connected device without controls; ticks every 10 ms.
    struct Fake(DeviceId, Probe);

    impl DeviceAdapter for Fake {
        fn id(&self) -> &DeviceId {
            &self.0
        }
        fn snapshot(&self) -> hako_core::DeviceSnapshot {
            hako_core::DeviceSnapshot {
                id: self.0.clone(),
                kind: *lock(&self.1.kind),
                name: "Fake".into(),
                connected: true,
                batteries: vec![],
                settings: Default::default(),
                controls: vec![],
                last_error: None,
            }
        }
        fn set(&mut self, key: SettingKey, _: SettingValue) -> Result<()> {
            lock(&self.1.sets).push(key);
            Ok(())
        }
        fn tick(&mut self) -> Result<()> {
            assert!(!self.1.panics, "fake driver crash");
            Ok(())
        }
        fn shutdown(&mut self) {
            self.1.shutdowns.fetch_add(1, Ordering::SeqCst);
        }
        fn tick_interval(&self) -> Duration {
            Duration::from_millis(10)
        }
    }

    /// A runtime-probed model of its own (`pid`), never opened by discovery.
    fn fake_model(pid: u16) -> &'static Model {
        let pids: &'static [u16] = Box::leak(Box::new([pid]));
        Box::leak(Box::new(Model {
            vendor_id: 0x1d50,
            product_ids: pids,
            kind: DeviceKind::Mouse,
            name: "Fake",
            usbfs: false,
            multi: false,
            open: |_, _| Ok(Vec::new()),
        }))
    }

    fn fake_id(model: &Model, instance: &str) -> DeviceId {
        DeviceId {
            vendor_id: model.vendor_id,
            product_id: model.product_ids[0],
            instance: instance.into(),
        }
    }

    fn spawn_fake(
        hub: &DaemonHub,
        model: &'static Model,
        id: &DeviceId,
        probe: &Probe,
    ) -> DeviceHandle {
        let fake = Fake(id.clone(), probe.clone());
        let nodes = vec![PathBuf::from(format!("/nonexistent/{}", id.key()))];
        DeviceHandle::spawn(
            model,
            Box::new(fake),
            hub.events.clone(),
            nodes,
            hub.paths.clone(),
        )
        .unwrap()
    }

    fn drain(events: &mut broadcast::Receiver<AdapterEvent>) -> Vec<AdapterEvent> {
        std::iter::from_fn(|| events.try_recv().ok()).collect()
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A mouse of its own (`pid`) the remap engine knows, without input nodes.
    pub(crate) fn remappable(hub: &DaemonHub, pid: u16) -> DeviceId {
        let model = fake_model(pid);
        let id = fake_id(model, "x");
        let pids = model.remap_pids(&id);
        hub.remap
            .attach(id.clone(), DeviceKind::Mouse, pids, "Fake");
        id
    }

    // SetRemap / ClearRemap write inside `block_in_place`.
    #[tokio::test(flavor = "multi_thread")]
    async fn remap_errors_say_whose_fault_they_are() {
        use hako_core::remap::{EvdevKey, RemapBinding};
        let hub = hub("remap-codes");
        let id = remappable(&hub, 0x6a78);
        let call = |method, params| IpcRequest {
            id: serde_json::json!(1),
            method,
            params,
        };
        let code = |r: IpcResponse| r.error.map(|e| e.code);
        let set = |source| serde_json::json!({"device_id": id, "binding": RemapBinding::tap(source, EvdevKey::BTN_LEFT)});

        // Bad params are not a request for every device.
        let got = hub
            .handle(call(Method::GetRemaps, serde_json::json!({"device_id": 7})))
            .await;
        assert_eq!(code(got).as_deref(), Some("invalid_value"));
        let got = hub.handle(call(Method::SetRemap, set(EvdevKey(0)))).await;
        assert_eq!(code(got).as_deref(), Some("invalid_value"));
        let target = serde_json::json!({"device_id": id, "role": "target"});
        let got = hub.handle(call(Method::StartCapture, target)).await;
        assert_eq!(code(got).as_deref(), Some("invalid_value"));
        let other = fake_id(fake_model(0x6a79), "x");
        let clear = serde_json::json!({"device_id": other, "source": EvdevKey::BTN_SIDE});
        let got = hub.handle(call(Method::ClearRemap, clear)).await;
        assert_eq!(code(got).as_deref(), Some("not_found"));

        // The remap file cannot be written.
        std::fs::remove_dir_all(&hub.paths.remaps_dir).unwrap();
        std::fs::write(&hub.paths.remaps_dir, "").unwrap();
        let got = hub
            .handle(call(Method::SetRemap, set(EvdevKey::BTN_SIDE)))
            .await;
        assert_eq!(code(got).as_deref(), Some("io"));
        close(hub);
    }

    #[tokio::test]
    async fn a_write_during_a_profile_apply_does_not_wait_for_it_but_marks_it_after() {
        let hub = hub("profile-busy");
        hub.save_profile("p").await.unwrap();
        let _one_at_a_time = hub.profiles.lock().await;
        hub.run_profile_work(async {
            let wait = Duration::from_millis(100);
            tokio::time::timeout(wait, hub.mark_profile_modified(&[SettingKey::Dpi], &[]))
                .await
                .expect("the write waited for the apply");
            // The apply clears the flag after that write landed.
            set_last_profile(&hub.paths, "p")
        })
        .await
        .unwrap();
        assert!(load_app_config(&hub.paths).unwrap().last_profile_modified);
        drop(_one_at_a_time);
        close(hub);
    }

    #[tokio::test]
    async fn another_device_on_a_receiver_does_not_take_its_mouse_profile() {
        let hub = hub("profile-receiver");
        let pro2 = drivers::models()
            .find(|m| m.vendor_id == 0x046d && m.product_ids.contains(&0x40a8))
            .unwrap();
        assert!(pro2.multi && pro2.product_ids.contains(&0xc543));
        let mouse = [("dpi".to_string(), TomlSetting::Int(800))].into();
        let profile = ProfileFile {
            version: 1,
            name: "p".into(),
            devices: [("046d_40a8".to_string(), mouse)].into(),
            mixer: None,
        };
        save_profile(&hub.paths, &profile).unwrap();
        // A keyboard paired to the mouse's receiver, opened by its model.
        let keyboard = DeviceId {
            vendor_id: 0x046d,
            product_id: 0x4082,
            instance: "2".into(),
        };
        let probe = Probe::new(DeviceKind::Keyboard);
        let h = spawn_fake(&hub, pro2, &keyboard, &probe);
        lock(&hub.devices).insert(keyboard.key(), h.clone());

        hub.apply_profile("p", false).await.unwrap();
        assert!(lock(&probe.sets).is_empty());
        assert_eq!(
            load_app_config(&hub.paths).unwrap().last_profile.as_deref(),
            Some("p")
        );
        // Neither does saving with only the keyboard there drop it.
        hub.save_profile("p").await.unwrap();
        let saved = load_profile(&hub.paths, "p").unwrap();
        assert!(saved.devices.contains_key("046d_40a8"), "{saved:?}");
        stop_all(&[h]).await;
        close(hub);
    }

    #[tokio::test]
    async fn a_device_that_becomes_a_mouse_later_gets_its_remaps() {
        let hub = hub("late-kind");
        let model = fake_model(0x6a70);
        let id = fake_id(model, "slot1");
        // Asleep when its receiver opened: the kind is not known yet.
        let probe = Probe::new(DeviceKind::Other);
        let h = spawn_fake(&hub, model, &id, &probe);
        lock(&hub.devices).insert(id.key(), h.clone());
        hub.adopt(Vec::new());
        assert!(hub.remap.snapshot(&id).is_err(), "not remappable yet");

        *lock(&probe.kind) = DeviceKind::Mouse;
        wait_for("the new kind", || h.snapshot().kind == DeviceKind::Mouse);
        hub.adopt(Vec::new());
        assert!(
            hub.remap.snapshot(&id).is_ok(),
            "attached once it is a mouse"
        );
        stop_all(&[h]).await;
        close(hub);
    }

    #[tokio::test]
    async fn an_unplugged_device_is_shut_down_and_announced() {
        let hub = hub("unplug");
        let model = fake_model(0x6a71);
        let id = fake_id(model, "x");
        let probe = Probe::new(DeviceKind::Mouse);
        let h = spawn_fake(&hub, model, &id, &probe);
        lock(&hub.devices).insert(id.key(), h);
        let mut events = hub.subscribe();

        // Its node is gone.
        hub.discover(Vec::new()).await;
        assert!(lock(&hub.devices).is_empty());
        assert_eq!(probe.shutdowns(), 1);
        let gone = drain(&mut events);
        assert!(
            gone.iter()
                .any(|e| matches!(e, AdapterEvent::Disconnected(d) if *d == id)),
            "{gone:?}"
        );
        close(hub);
    }

    #[tokio::test]
    async fn an_open_replaces_its_models_placeholder() {
        let hub = hub("placeholder");
        let model = fake_model(0x6a72);
        let pending = fake_id(model, "pending");
        let failed = PlaceholderAdapter::permission_denied(
            pending.clone(),
            model.kind,
            model.name,
            &anyhow::anyhow!("denied"),
        );
        let placeholder = DeviceHandle::spawn(
            model,
            Box::new(failed),
            hub.events.clone(),
            Vec::new(),
            hub.paths.clone(),
        )
        .unwrap();
        lock(&hub.devices).insert(pending.key(), placeholder);
        let mut events = hub.subscribe();

        let id = fake_id(model, "x");
        let probe = Probe::new(DeviceKind::Mouse);
        let h = spawn_fake(&hub, model, &id, &probe);
        hub.adopt(vec![h.clone()]);
        let keys: Vec<String> = lock(&hub.devices).keys().cloned().collect();
        assert_eq!(keys, [id.key()]);
        let got: Vec<_> = drain(&mut events)
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    AdapterEvent::Connected(_) | AdapterEvent::Disconnected(_)
                )
            })
            .collect();
        assert!(
            matches!(&got[..], [AdapterEvent::Disconnected(d), AdapterEvent::Connected(s)]
                if *d == pending && s.id == id),
            "{got:?}"
        );
        stop_all(&[h]).await;
        close(hub);
    }

    #[tokio::test]
    async fn a_crashed_driver_waits_out_its_backoff() {
        let hub = hub("crash-backoff");
        let model = fake_model(0x6a73);
        let id = fake_id(model, "crash");
        let mut probe = Probe::new(DeviceKind::Mouse);
        probe.panics = true;
        let h = spawn_fake(&hub, model, &id, &probe);
        wait_for("the crash", || worker::crashes(&id.key()).is_some());
        let (n, at) = worker::crashes(&id.key()).unwrap();
        assert!(!h.snapshot().connected);
        let handles = [h];
        assert_eq!(crash_skips(&handles, at).len(), 1);
        assert!(crash_skips(&handles, at + backoff(n)).is_empty());
        close(hub);
    }

    #[tokio::test]
    async fn shutdown_stops_every_device_and_says_so_last() {
        let hub = hub("shutdown-order");
        let model = fake_model(0x6a74);
        let probes = [
            Probe::new(DeviceKind::Mouse),
            Probe::new(DeviceKind::Keyboard),
        ];
        for (i, probe) in probes.iter().enumerate() {
            let id = fake_id(model, &i.to_string());
            let h = spawn_fake(&hub, model, &id, probe);
            lock(&hub.devices).insert(id.key(), h);
        }
        let mut events = hub.subscribe();
        hub.shutdown().await;
        assert!(lock(&hub.devices).is_empty());
        assert!(probes.iter().all(|p| p.shutdowns() == 1));
        let got = drain(&mut events);
        assert!(
            matches!(got.last(), Some(AdapterEvent::ShuttingDown)),
            "{got:?}"
        );
        let _ = std::fs::remove_dir_all(&hub.paths.root);
    }

    #[tokio::test]
    async fn changes_are_refused_once_shutdown_starts() {
        let hub = hub("shutdown-writes");
        let patch = |ops| IpcRequest {
            id: serde_json::json!(1),
            method: Method::PatchMixer,
            params: serde_json::json!({ "ops": ops }),
        };
        let output = serde_json::to_value(&layout("B1").outputs[0]).unwrap();
        let put = serde_json::json!([{"op": "put_output", "output": output}]);
        let got = hub.handle(patch(put)).await;
        assert!(got.error.is_none(), "{:?}", got.error);
        let file = hako_core::mixer::mixer_path(&hub.paths);
        let before = std::fs::read(&file).unwrap();

        hub.shutdown().await;
        let mute = serde_json::json!([{"op": "set_output_mute", "output": "B1", "mute": true}]);
        let got = hub.handle(patch(mute)).await;
        assert_eq!(got.error.unwrap().code, "busy");
        assert_eq!(std::fs::read(&file).unwrap(), before);
        let _ = std::fs::remove_dir_all(&hub.paths.root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hotkey_requests_reach_the_hotkey_service() {
        let hub = hub("hotkeys");
        let req = |method, params| IpcRequest {
            id: serde_json::json!(1),
            method,
            params,
        };
        let got = hub
            .handle(req(Method::GetHotkeys, serde_json::json!({})))
            .await;
        let state: hako_core::hotkey::HotkeysState =
            serde_json::from_value(got.result.unwrap()).unwrap();
        assert_eq!(state.file.bindings.len(), 2);
        let remove = serde_json::json!({"ops": [{"op": "remove", "id": "cancel"}]});
        let got = hub.handle(req(Method::PatchHotkeys, remove.clone())).await;
        assert!(got.error.is_none(), "{:?}", got.error);
        let got = hub.handle(req(Method::PatchHotkeys, remove)).await;
        assert_eq!(got.error.unwrap().code, "invalid_value");
        let got = hub
            .handle(req(Method::StartHotkeyCapture, serde_json::json!(null)))
            .await;
        assert!(got.error.is_none());
        let got = hub
            .handle(req(Method::CancelHotkeyCapture, serde_json::json!(null)))
            .await;
        assert_eq!(got.result.unwrap()["cancelled"], true);
        hub.shutdown().await;
        let got = hub
            .handle(req(Method::StartHotkeyCapture, serde_json::json!(null)))
            .await;
        assert_eq!(got.error.unwrap().code, "busy");
        let _ = std::fs::remove_dir_all(&hub.paths.root);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn topbar_edits_keep_another_windows_readings_and_colours() {
        let hub = hub("topbar-edits");
        let mut before = hako_core::topbar::TopbarSettings::default();
        before.colors.insert("cpu".into(), "#112233".into());
        update_app_config(&hub.paths, |cfg| {
            cfg.topbar = before.clone();
            cfg.topbar.ai_plans = true;
            cfg.topbar.colors.insert("gpu".into(), "#445566".into());
            Ok(())
        })
        .unwrap();
        let mut after = before.clone();
        after.cpu = false;
        after.colors.clear();
        let got = hub
            .handle(IpcRequest {
                id: serde_json::json!(1),
                method: Method::SetConfig,
                params: serde_json::json!({"topbar_before": before, "topbar": after}),
            })
            .await;
        assert!(got.error.is_none(), "{:?}", got.error);
        let saved = load_app_config(&hub.paths).unwrap().topbar;
        assert!(saved.ai_plans && !saved.cpu);
        assert_eq!(saved.colors, [("gpu".into(), "#445566".into())].into());

        // Clients without a baseline may still send a partial settings object.
        let cfg = hub
            .set_config(serde_json::json!({"topbar": {"colors": {}}}))
            .unwrap();
        assert!(cfg.topbar.ai_plans && !cfg.topbar.cpu);
        assert!(cfg.topbar.colors.is_empty());
        close(hub);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_an_older_ui_does_not_send_keep_their_values() {
        let hub = hub("set-config");
        update_app_config(&hub.paths, |cfg| {
            cfg.audio_latency = "low".into();
            cfg.check_updates = false;
            Ok(())
        })
        .unwrap();
        // A UI from before both fields existed.
        let got = hub
            .handle(IpcRequest {
                id: serde_json::json!(1),
                method: Method::SetConfig,
                params: serde_json::json!({"log_level": "debug", "chatmix_set_default_sink": false}),
            })
            .await;
        assert!(got.error.is_none(), "{:?}", got.error);
        let cfg = load_app_config(&hub.paths).unwrap();
        assert_eq!(cfg.log_level, "debug");
        assert!(!cfg.chatmix_set_default_sink);
        assert_eq!(cfg.audio_latency, "low");
        assert!(!cfg.check_updates);
        close(hub);
    }
}
