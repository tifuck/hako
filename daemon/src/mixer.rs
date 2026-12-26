//! The mixer service: `mixer.toml` in memory plus an actor thread that owns
//! the PipeWire graph (`hako_audio::mixer::MixerGraph`), keeps it healed and
//! publishes its status. `GetMixer` and meters read what was published;
//! only `PatchMixer` waits, for its own change.
//!
//! While the mixer is on it owns ChatMix (`AudioService::hand_over`): the
//! legacy loopbacks stand down and the ChatMix dial drives the inputs on its
//! sides. Off, they come back. Line-in is only ever a mixer input: a line-in
//! that was on before the mixer moves into it once (`migrates`).
//!
//! Profiles carry the layout (`set_live`); scenes saved before that become
//! profiles at start (`scenes_to_profiles`).

use crate::drivers::EventTx;
use anyhow::{Context, Result};
use hako_audio::mixer::{
    apps, devices, devices_now, starter_scene, Detected, MixerGraph, Naming, Side, StripKey,
};
use hako_audio::{AudioService, CHATMIX_GAME};
use hako_core::catalog::SettingKey;
use hako_core::config::{
    get_setting, list_profiles, load_app_config, load_device_settings, save_profile,
    validate_profile_name, ConfigPaths, ProfileFile,
};
use hako_core::mixer::{
    load_mixer, normalize_mixer_file, update_mixer, InputKind, MixerFile, MixerOp, MixerState,
    MixerStatus, OutputKind, Scene, Source, MAX_MIXER_OPS,
};
use hako_core::protocol::{is_new_error, AdapterEvent};
use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// How often the graph is healed (crashed strips, devices that came or went).
const HEAL: Duration = Duration::from_millis(500);
/// Fader drags (~30 Hz) write `mixer.toml` at most this often.
const WRITE_DELAY: Duration = Duration::from_millis(500);
/// Longest a request waits for the graph (a `PatchMixer`, teardown).
const APPLY_WAIT: Duration = Duration::from_secs(15);
/// First wait before a crashed engine restarts; doubles per crash in a row.
const RESTART_FIRST: Duration = Duration::from_secs(1);
const RESTART_MAX: Duration = Duration::from_secs(30);
/// An engine that ran this long since its last crash starts over at `RESTART_FIRST`.
const RECOVERED_AFTER: Duration = Duration::from_secs(60);
/// Crashes in a row after which the engine stays down until the next edit.
const MAX_CRASHES: u32 = 5;
/// A failed `AudioService::mixer_default` is tried again after this.
const DEFAULT_RETRY: Duration = Duration::from_secs(5);
/// Time spent suspended beyond which the system counts as resumed.
const SLEPT: Duration = Duration::from_secs(1);

enum Cmd {
    Apply(MixerFile, Option<mpsc::Sender<()>>),
    Dial(f32, f32),
    Latency(u32),
    /// Kill-switch: tear down and stay down until the next `Apply`.
    Reset(mpsc::Sender<()>),
    Shutdown(mpsc::Sender<()>),
    /// Crash the engine (its reply is dropped by the panic).
    #[cfg(test)]
    Panic(mpsc::Sender<()>),
}

/// `mixer.toml` as the daemon has it, ahead of the disk while a fader
/// drag's write is pending (`dirty`: since when and the disk version it edited).
#[derive(Default)]
struct FileCache {
    file: Option<MixerFile>,
    dirty: Option<(Instant, MixerFile)>,
    /// The last failed write's error, pushed once until a write succeeds.
    failed: Option<String>,
    /// Daemon stop: the file is final, edits are refused.
    stopped: bool,
}

struct Shared {
    paths: ConfigPaths,
    cache: Mutex<FileCache>,
    status: Mutex<MixerStatus>,
    /// Post-fader node of each running strip, for meters.
    meters: Mutex<HashMap<StripKey, String>>,
    events: EventTx,
    /// The last `MixerUpdated` sent: events go out on change only.
    sent: Mutex<Option<MixerState>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    /// The current file: the cache while a write is pending, else the disk.
    fn file(&self) -> Result<MixerFile> {
        let mut cache = lock(&self.cache);
        if let (Some(_), Some(file)) = (&cache.dirty, &cache.file) {
            return Ok(file.clone());
        }
        let file = load_mixer(&self.paths)?;
        cache.file = Some(file.clone());
        Ok(file)
    }

    /// A pending drag is based on an older read. Refuse to replace another
    /// writer's layout, including on a structural edit that flushes the drag.
    fn save(&self, base: &MixerFile, next: MixerFile) -> Result<MixerFile> {
        let (file, ()) = update_mixer(&self.paths, |disk| {
            if disk != base && hako_core::mixer::mixer_path(&self.paths).try_exists()? {
                anyhow::bail!(
                    "mixer.toml changed outside hakod; restart to use the external edits"
                );
            }
            *disk = next;
            Ok(())
        })?;
        Ok(file)
    }

    /// Write a pending fader change once it is `WRITE_DELAY` old (`now`: at once).
    fn flush(&self, now: bool) {
        let mut cache = lock(&self.cache);
        let FileCache {
            dirty: Some((since, base)),
            file: Some(file),
            ..
        } = &mut *cache
        else {
            return;
        };
        if !now && since.elapsed() < WRITE_DELAY {
            return;
        }
        if let Err(e) = self.save(base, file.clone()) {
            // Still pending: retried after another `WRITE_DELAY`.
            *since = Instant::now();
            let error = format!("{e:#}");
            if is_new_error(&mut cache.failed, Some(&error)) {
                warn!("mixer.toml: {error}");
                let _ = self.events.send(AdapterEvent::Error {
                    device: None,
                    message: format!("Mixer: saving mixer.toml failed: {error}"),
                });
            }
            return;
        }
        cache.dirty = None;
        is_new_error(&mut cache.failed, None);
    }
}

/// Why a `PatchMixer` failed: the request (`invalid_value`) or the file (`io`).
#[derive(Debug)]
pub enum PatchError {
    Invalid(String),
    Io(anyhow::Error),
    /// The file has the change, but the graph did not confirm it (`io` too).
    Kept(anyhow::Error),
}

pub struct MixerService {
    tx: mpsc::Sender<Cmd>,
    shared: Arc<Shared>,
    audio: Arc<AudioService>,
}

impl MixerService {
    /// Load `mixer.toml` and bring its graph up on the actor thread.
    /// `latency`: `node.latency` in samples at 48 kHz.
    pub fn start(
        paths: ConfigPaths,
        audio: Arc<AudioService>,
        events: EventTx,
        latency: u32,
    ) -> Self {
        let shared = Arc::new(Shared {
            paths,
            cache: Mutex::default(),
            status: Mutex::default(),
            meters: Mutex::default(),
            events,
            sent: Mutex::default(),
        });
        let (tx, rx) = mpsc::channel();
        let actor = Actor {
            graph: MixerGraph::new(Naming::daemon(), latency),
            file: None,
            dial: audio.chatmix_dial(),
            handed_over: false,
            suppressed: false,
            stopping: false,
            game: None,
            game_failed: None,
            latency,
            listing_failed: None,
            suspended: time_suspended(),
            audio: audio.clone(),
            shared: shared.clone(),
        };
        if let Err(e) = std::thread::Builder::new()
            .name("hako-mixer".into())
            .spawn(move || supervise(actor, rx))
        {
            warn!("spawn mixer thread: {e}");
            let _ = shared.events.send(AdapterEvent::Error {
                device: None,
                message: format!("Mixer: the engine could not start: {e}"),
            });
        }
        match shared.file() {
            Ok(file) => {
                // `file` is normalised already: the disk follows, once.
                if let Err(e) = normalize_mixer_file(&shared.paths) {
                    warn!("mixer.toml: {e:#}");
                }
                let file = migrate(&shared.paths, &audio, file);
                let _ = tx.send(Cmd::Apply(file, None));
            }
            Err(e) => {
                warn!("mixer.toml: {e:#}");
                let _ = shared.events.send(AdapterEvent::Error {
                    device: None,
                    message: format!("Mixer: {e:#}"),
                });
            }
        }
        Self { tx, shared, audio }
    }

    /// For `AudioService::on_dial`: the ChatMix dial, forwarded to the actor.
    pub fn dial_hook(&self) -> impl Fn(f32, f32) + Send + Sync + 'static {
        let tx = self.tx.clone();
        move |game, chat| {
            let _ = tx.send(Cmd::Dial(game, chat));
        }
    }

    pub fn set_latency(&self, samples: u32) {
        let _ = self.tx.send(Cmd::Latency(samples));
    }

    /// The file and the last published status (no waiting on PipeWire).
    pub fn state(&self) -> Result<MixerState> {
        Ok(MixerState {
            file: self.shared.file()?,
            status: lock(&self.shared.status).clone(),
        })
    }

    /// The post-fader node of a running strip.
    pub fn meter_node(&self, side: Side, id: &str) -> Option<String> {
        lock(&self.shared.meters)
            .get(&(side, id.to_string()))
            .cloned()
    }

    /// Apply `ops` in order, all or nothing, then wait for the graph to
    /// follow. Fader-only patches (drags) write `mixer.toml` later.
    /// Blocking.
    pub fn patch(&self, ops: &[MixerOp]) -> Result<MixerState, PatchError> {
        if ops.len() > MAX_MIXER_OPS {
            return Err(PatchError::Invalid(format!(
                "at most {MAX_MIXER_OPS} ops per patch"
            )));
        }
        self.edit(ops.iter().all(is_fader), |file| {
            ops.iter().try_for_each(|op| file.apply(op))
        })
    }

    /// Make `live` (a profile's layout) the live one, all or nothing, and
    /// wait for the graph to follow. On / off stays as it is: an off mixer
    /// keeps the layout for when it is turned on. Blocking.
    pub fn set_live(&self, live: Scene) -> Result<MixerState, PatchError> {
        self.edit(false, |file| file.replace_live(live.clone()))
    }

    /// Change the file (`later`: written by the next flush, a fader drag),
    /// then wait for the graph to follow.
    fn edit(
        &self,
        later: bool,
        change: impl Fn(&mut MixerFile) -> Result<(), String>,
    ) -> Result<MixerState, PatchError> {
        // Turning an empty mixer on: the starter layout queries PipeWire
        // and ALSA (seconds), so it is made before taking the lock.
        let changed = |mut file: MixerFile| -> Result<(MixerFile, bool), PatchError> {
            let was_on = file.enabled;
            change(&mut file).map_err(PatchError::Invalid)?;
            let fresh = file.enabled && !was_on && file.live == Scene::default();
            Ok((file, fresh))
        };
        let mut made = None;
        let mut needed = !later && changed(self.shared.file().map_err(PatchError::Io)?)?.1;
        let (reply, done) = mpsc::channel();
        let file = loop {
            if needed && made.is_none() {
                let line_in = legacy_line_in(&self.shared.paths);
                made = Some(
                    starter(&self.shared.paths, &self.audio, line_in).map_err(PatchError::Io)?,
                );
            }
            let mut cache = lock(&self.shared.cache);
            if cache.stopped {
                return Err(PatchError::Io(anyhow::anyhow!("hakod is shutting down")));
            }
            let disk;
            let current = match (&cache.dirty, &cache.file) {
                (Some(_), Some(file)) => file,
                _ => {
                    disk = load_mixer(&self.shared.paths).map_err(PatchError::Io)?;
                    &disk
                }
            };
            let (mut next, fresh) = changed(current.clone())?;
            if fresh {
                // Another edit got in between: made (outside the lock) and retried.
                let Some(layout) = made.take() else {
                    needed = true;
                    continue;
                };
                next.live = layout;
            }
            if later {
                if cache.dirty.is_none() {
                    cache.dirty = Some((Instant::now(), current.clone()));
                }
            } else {
                let base = cache.dirty.as_ref().map_or(current, |(_, file)| file);
                next = self.shared.save(base, next).map_err(PatchError::Io)?;
                cache.dirty = None;
            }
            cache.file = Some(next.clone());
            // Sent under the lock: the actor sees edits in file order.
            if self.tx.send(Cmd::Apply(next.clone(), Some(reply))).is_err() {
                return Err(PatchError::Kept(anyhow::anyhow!(
                    "the change is kept, but the mixer engine is not running (restart hakod)"
                )));
            }
            break next;
        };
        match done.recv_timeout(APPLY_WAIT) {
            Ok(()) => Ok(MixerState {
                file,
                status: lock(&self.shared.status).clone(),
            }),
            Err(RecvTimeoutError::Timeout) => Err(PatchError::Kept(anyhow::anyhow!(
                "the change is kept, but the mixer did not follow within {} s (it is still \
                 being applied)",
                APPLY_WAIT.as_secs()
            ))),
            Err(RecvTimeoutError::Disconnected) => Err(PatchError::Kept(anyhow::anyhow!(
                "the change is kept, but the mixer engine crashed applying it (it restarts on \
                 its own)"
            ))),
        }
    }

    /// Kill-switch: the graph goes and stays down until the next patch.
    /// An error when the engine did not confirm it. Blocking.
    pub fn reset(&self) -> Result<()> {
        let (reply, done) = mpsc::channel();
        // No engine thread: its graph went with it.
        if self.tx.send(Cmd::Reset(reply)).is_err() {
            return Ok(());
        }
        wait_for_engine(&done)
    }

    /// Daemon stop: save a pending fader change, tear the graph down (ChatMix
    /// is not brought back). Blocking.
    pub fn shutdown(&self) {
        lock(&self.shared.cache).stopped = true;
        let (reply, done) = mpsc::channel();
        if self.tx.send(Cmd::Shutdown(reply)).is_ok() {
            if let Err(e) = wait_for_engine(&done) {
                warn!("mixer shutdown: {e:#}");
            }
        }
        self.shared.flush(true);
    }
}

/// The engine's answer to a teardown (`Reset` / `Shutdown`).
fn wait_for_engine(done: &mpsc::Receiver<()>) -> Result<()> {
    match done.recv_timeout(APPLY_WAIT) {
        Ok(()) => Ok(()),
        Err(RecvTimeoutError::Timeout) => anyhow::bail!(
            "the mixer did not stop within {} s (its strips may still run)",
            APPLY_WAIT.as_secs()
        ),
        Err(RecvTimeoutError::Disconnected) => {
            anyhow::bail!("the mixer engine crashed while stopping (it restarts on its own)")
        }
    }
}

/// The first layout, from the devices, ChatMix's sink and the old line-in
/// (`line_in`: it was on, its capture level).
fn starter(
    paths: &ConfigPaths,
    audio: &AudioService,
    line_in: (bool, Option<u8>),
) -> Result<Scene> {
    let aux = load_app_config(paths).map(|c| c.aux).unwrap_or_default();
    let (devices, default_sink) =
        devices_now(&[], line_in.0.then_some(aux.capture_name_regex.as_str()))
            .context("the starter layout needs the audio devices")?;
    let headset = audio.chatmix_sink();
    let live = starter_scene(&Detected {
        devices: &devices,
        headset_sink: headset.as_deref(),
        default_sink: default_sink.as_deref(),
        aux: &aux,
        aux_enabled: line_in.0,
        capture_percent: Some(line_in.1.unwrap_or(aux.capture_percent)),
    });
    live.validate()
        .map_err(|e| anyhow::anyhow!("the starter layout is invalid: {e}"))?;
    Ok(live)
}

/// The headset's pre-mixer line-in, from its device file: whether it was on
/// (`aux_enabled`) and its capture level. A headset with several PIDs has a
/// file per PID: any that has it on counts.
fn legacy_line_in(paths: &ConfigPaths) -> (bool, Option<u8>) {
    let files = std::fs::read_dir(&paths.devices_dir)
        .into_iter()
        .flatten()
        .flatten();
    let mut off = None;
    for file in files {
        let name = file.file_name();
        let Some((vid, pid)) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".toml"))
            .and_then(|stem| stem.split_once('_'))
            .and_then(|(v, p)| {
                Some((
                    u16::from_str_radix(v, 16).ok()?,
                    u16::from_str_radix(p, 16).ok()?,
                ))
            })
        else {
            continue;
        };
        let Ok(settings) = load_device_settings(paths, vid, pid) else {
            continue;
        };
        if let Some(on) = get_setting(&settings, SettingKey::AuxEnabled).and_then(|v| v.as_bool()) {
            let percent = get_setting(&settings, SettingKey::AuxCapturePercent)
                .and_then(|v| v.as_int())
                .map(|p| p.clamp(0, 100) as u8);
            if on {
                return (true, percent);
            }
            off.get_or_insert((false, percent));
        }
    }
    off.unwrap_or((false, None))
}

/// A line-in that was on moves into the mixer, once: only while the mixer
/// was never set up (off and empty). Off: nothing changes.
fn migrates(line_in_on: bool, file: &MixerFile) -> bool {
    line_in_on && !file.line_in_moved && !file.enabled && file.live == Scene::default()
}

/// A layout made before sources had capture settings: give the line-in's
/// source (same device as the starter's) the old jack and capture level,
/// where none is set, in the live layout and every saved scene.
fn fill_line_in_capture(file: &mut MixerFile, line_in: &Source) -> bool {
    let mut changed = false;
    let scenes =
        std::iter::once(&mut file.live).chain(file.scenes.iter_mut().map(|s| &mut s.scene));
    for scene in scenes {
        for input in &mut scene.inputs {
            let InputKind::Hardware { sources } = &mut input.kind else {
                continue;
            };
            for s in sources {
                if s.node == line_in.node && s.alsa_input.is_none() && s.capture_percent.is_none() {
                    s.alsa_input = line_in.alsa_input.clone();
                    s.capture_percent = line_in.capture_percent;
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Turn the mixer on with the starter layout when the line-in was on before
/// it (see `migrates`). Move saved scenes to profiles only after their
/// line-in settings are in place: a failed read must be retried there too.
fn migrate(paths: &ConfigPaths, audio: &AudioService, file: MixerFile) -> MixerFile {
    let line_in = legacy_line_in(paths);
    if !line_in.0 || file.line_in_moved {
        return scenes_to_profiles(paths, file);
    }
    let fresh = migrates(line_in.0, &file);
    // ponytail: no line-in device yet (PipeWire still starting) retries at
    // the next daemon start; watch for it if that turns out to happen.
    let live = match starter(paths, audio, line_in) {
        Ok(live) => live,
        Err(e) => {
            warn!("mixer: line-in was on, but not moved into the mixer yet: {e:#}");
            return file;
        }
    };
    let Some(source) = live
        .inputs
        .iter()
        .find(|i| i.id == "line-in")
        .and_then(|i| match &i.kind {
            InputKind::Hardware { sources } => sources.first().cloned(),
            InputKind::Virtual { .. } => None,
        })
    else {
        warn!("mixer: line-in was on, but its device is not there; not moved into the mixer yet");
        return file;
    };
    match update_mixer(paths, |f| {
        if fresh {
            f.enabled = true;
            f.live = live;
        }
        fill_line_in_capture(f, &source);
        f.line_in_moved = true;
        Ok(())
    }) {
        Ok((file, ())) => {
            if fresh {
                info!("mixer: line-in was on: turned the mixer on with the starter layout (line-in moved into it)");
            } else {
                info!("mixer: line-in was on: its jack and capture level moved onto the mixer's line-in source");
            }
            scenes_to_profiles(paths, file)
        }
        Err(e) => {
            warn!("mixer: moving line-in into the mixer: {e:#}");
            file
        }
    }
}

/// Why a saved scene cannot become a profile (`None`: it can).
fn scene_stays(name: &str, profiles: &[String]) -> Option<&'static str> {
    if validate_profile_name(name).is_err() {
        Some("its name is not a profile name")
    } else if profiles.iter().any(|p| p == name) {
        Some("a profile of that name exists")
    } else {
        None
    }
}

/// Scenes saved before profiles carried the mixer layout become profiles
/// (the layout only, no device settings) and leave `mixer.toml`; the ones
/// that cannot (`scene_stays`) are kept.
fn scenes_to_profiles(paths: &ConfigPaths, file: MixerFile) -> MixerFile {
    if file.scenes.is_empty() {
        return file;
    }
    let profiles = match list_profiles(paths) {
        Ok(profiles) => profiles,
        Err(e) => {
            warn!("mixer: saved scenes not moved into profiles: {e:#}");
            return file;
        }
    };
    let mut moved = Vec::new();
    for s in &file.scenes {
        let saved = match scene_stays(&s.name, &profiles) {
            Some(why) => Err(anyhow::anyhow!(why)),
            None => save_profile(
                paths,
                &ProfileFile {
                    version: 1,
                    name: s.name.clone(),
                    devices: Default::default(),
                    mixer: Some(s.scene.clone()),
                },
            ),
        };
        match saved {
            Ok(()) => moved.push(s.name.clone()),
            Err(e) => warn!("mixer: scene {:?} stays in mixer.toml: {e:#}", s.name),
        }
    }
    if moved.is_empty() {
        return file;
    }
    // ponytail: a failed write here leaves the scenes next to their new
    // profiles ("a profile of that name exists" at every start); compare
    // layouts and drop the copies if that ever shows up.
    match update_mixer(paths, |f| {
        f.scenes.retain(|s| !moved.contains(&s.name));
        Ok(())
    }) {
        Ok((file, ())) => {
            info!("mixer: saved scenes are profiles now: {}", moved.join(", "));
            file
        }
        Err(e) => {
            warn!("mixer: removing the scenes moved into profiles: {e:#}");
            file
        }
    }
}

fn is_fader(op: &MixerOp) -> bool {
    matches!(
        op,
        MixerOp::SetInputGain { .. } | MixerOp::SetOutputGain { .. }
    )
}

/// Runs the actor. A panic (a bug in graph code) must not leave the mixer
/// dead with ChatMix handed over: ChatMix comes back, the owner is told, and
/// the actor restarts with a fresh graph after a backoff (after
/// `MAX_CRASHES` in a row, at the next edit). A crash while hakod stops is
/// not restarted.
fn supervise(mut actor: Actor, rx: mpsc::Receiver<Cmd>) {
    let mut crashes = 0;
    let mut backlog = VecDeque::new();
    loop {
        let started = Instant::now();
        if catch_unwind(AssertUnwindSafe(|| {
            actor.run(&rx, std::mem::take(&mut backlog));
        }))
        .is_ok()
        {
            return;
        }
        if actor.stopping || lock(&actor.shared.cache).stopped {
            // The graph goes (again, if its teardown panicked); nothing
            // comes back up, ChatMix neither: hakod is stopping.
            error!("mixer engine crashed while stopping");
            if catch_unwind(AssertUnwindSafe(|| actor.graph.teardown())).is_err() {
                error!("mixer engine: tearing down the crashed graph failed");
            }
            lock(&actor.shared.status).running = false;
            return;
        }
        let wait = restart_wait(&mut crashes, started.elapsed());
        match wait {
            Some(wait) => error!("mixer engine crashed; restarting it in {wait:?}"),
            None => error!(
                "mixer engine crashed {crashes} times in a row; it restarts at the next edit"
            ),
        }
        let (audio, shared) = (actor.audio.clone(), actor.shared.clone());
        if catch_unwind(AssertUnwindSafe(|| actor.recover(wait))).is_err() {
            error!("mixer engine: recovering from a crash failed; stopped");
            lock(&shared.status).running = false;
            let handed_back = matches!(
                catch_unwind(AssertUnwindSafe(|| audio.hand_over(false))),
                Ok(Ok(()))
            );
            if !handed_back {
                warn!("mixer engine stopped: ChatMix could not be handed back");
            }
            let _ = shared.events.send(AdapterEvent::Error {
                device: None,
                message: format!(
                    "Mixer: the engine crashed and could not recover; restart hakod{}",
                    if handed_back {
                        ""
                    } else {
                        " (ChatMix could not be brought back)"
                    }
                ),
            });
            return;
        }
        if !back_off(&mut actor, &rx, wait, &mut backlog) {
            return;
        }
    }
}

/// The wait before restarting an engine that crashed after running for
/// `ran` (`crashes`: in a row, counted here); `None` after `MAX_CRASHES`:
/// it stays down until the next edit, which gets one try.
fn restart_wait(crashes: &mut u32, ran: Duration) -> Option<Duration> {
    if ran >= RECOVERED_AFTER {
        *crashes = 0;
    }
    let wait = RESTART_FIRST
        .saturating_mul(1 << (*crashes).min(5))
        .min(RESTART_MAX);
    *crashes += 1;
    (*crashes < MAX_CRASHES).then_some(wait)
}

/// How long the system has been suspended since boot: `CLOCK_BOOTTIME`
/// counts suspended time, `CLOCK_MONOTONIC` does not.
fn time_suspended() -> Duration {
    let read = |clock| {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `t` is a valid timespec for clock_gettime to fill.
        unsafe { libc::clock_gettime(clock, &mut t) };
        Duration::new(
            t.tv_sec.max(0) as u64,
            t.tv_nsec.clamp(0, 999_999_999) as u32,
        )
    };
    read(libc::CLOCK_BOOTTIME).saturating_sub(read(libc::CLOCK_MONOTONIC))
}

/// The system was suspended for at least `SLEPT` since `last` (then
/// `now`, as `time_suspended` gave it).
fn woke(last: &mut Duration, now: Duration) -> bool {
    let slept = now.saturating_sub(*last) >= SLEPT;
    *last = now;
    slept
}

/// Queue `cmd` for the restart; a dial report replaces one right before it
/// (each would be a full sync).
fn queue(backlog: &mut VecDeque<Cmd>, cmd: Cmd) {
    if let (Cmd::Dial(game, chat), Some(Cmd::Dial(last_game, last_chat))) =
        (&cmd, backlog.back_mut())
    {
        (*last_game, *last_chat) = (*game, *chat);
        return;
    }
    backlog.push_back(cmd);
}

/// Wait out a crashed engine's backoff (`None`: until the next edit). Its
/// graph is down already, so a teardown is answered at once; other commands
/// wait in `backlog` for the restart. `false`: stopped.
fn back_off(
    actor: &mut Actor,
    rx: &mpsc::Receiver<Cmd>,
    wait: Option<Duration>,
    backlog: &mut VecDeque<Cmd>,
) -> bool {
    let until = wait.map(|wait| Instant::now() + wait);
    loop {
        let cmd = match until {
            Some(until) => rx.recv_timeout(until.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match cmd {
            Ok(Cmd::Shutdown(reply)) => {
                let _ = reply.send(());
                return false;
            }
            Ok(Cmd::Reset(reply)) => {
                // Edits before it are kept, not built: the graph stays down.
                for cmd in std::mem::take(backlog) {
                    match cmd {
                        Cmd::Apply(file, done) => {
                            actor.file = Some(file);
                            if let Some(done) = done {
                                let _ = done.send(());
                            }
                        }
                        cmd => backlog.push_back(cmd),
                    }
                }
                actor.reset();
                let _ = reply.send(());
            }
            Ok(cmd @ Cmd::Apply(..)) if until.is_none() => {
                backlog.push_back(cmd);
                return true;
            }
            Ok(cmd) => queue(backlog, cmd),
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// Tell `mixer_default` whether a `Hako_Game` input is up, unless it was
/// `told` that already; after a failure, again once `DEFAULT_RETRY` has
/// passed. A failure's error is returned when it is new (pushed once).
fn tell_default(
    told: &mut Option<bool>,
    failed: &mut Option<(String, Instant)>,
    game: bool,
    mixer_default: impl FnOnce(bool) -> Result<()>,
) -> Option<String> {
    if *told == Some(game) || failed.as_ref().is_some_and(|(_, at)| Instant::now() < *at) {
        return None;
    }
    match mixer_default(game) {
        Ok(()) => {
            *told = Some(game);
            *failed = None;
            None
        }
        Err(e) => {
            // A failed release may have dropped the claim already: the retry
            // tells it again whichever way.
            *told = None;
            let error = format!("{e:#}");
            let new = failed.as_ref().is_none_or(|(old, _)| *old != error);
            *failed = Some((error.clone(), Instant::now() + DEFAULT_RETRY));
            new.then_some(error)
        }
    }
}

/// The last of the dial reports queued right behind `dial` (one sync for a
/// burst), and the command after them, handled next.
fn latest_dial(mut dial: (f32, f32), rx: &mpsc::Receiver<Cmd>) -> ((f32, f32), Option<Cmd>) {
    loop {
        match rx.try_recv() {
            Ok(Cmd::Dial(game, chat)) => dial = (game, chat),
            Ok(cmd) => return (dial, Some(cmd)),
            Err(_) => return (dial, None),
        }
    }
}

/// Owns the graph; every PipeWire change happens on its thread.
struct Actor {
    graph: MixerGraph,
    /// `None` until the first `Apply` (`mixer.toml` was unreadable at
    /// start): nothing is built or published.
    file: Option<MixerFile>,
    dial: (f32, f32),
    /// ChatMix is the mixer's (`AudioService::hand_over`).
    handed_over: bool,
    /// Torn down by the kill-switch.
    suppressed: bool,
    /// Stopping (`Shutdown`, or the service went): a crash is not restarted.
    stopping: bool,
    /// Last told `AudioService::mixer_default` (a `Hako_Game` input is up).
    game: Option<bool>,
    /// Telling it failed: why (pushed once), and when it is tried again.
    game_failed: Option<(String, Instant)>,
    /// `node.latency` in samples, for a graph rebuilt after a crash.
    latency: u32,
    /// The last failed device / app listing's error, logged once.
    listing_failed: Option<String>,
    /// `time_suspended` when last checked (`woke`).
    suspended: Duration,
    audio: Arc<AudioService>,
    shared: Arc<Shared>,
}

impl Actor {
    /// `backlog`: commands that came in while it was down, handled first.
    fn run(&mut self, rx: &mpsc::Receiver<Cmd>, mut backlog: VecDeque<Cmd>) {
        let mut next = None;
        loop {
            let cmd = match next.take().or_else(|| backlog.pop_front()) {
                Some(cmd) => Ok(cmd),
                None => rx.recv_timeout(HEAL),
            };
            match cmd {
                Ok(Cmd::Apply(file, reply)) => {
                    self.file = Some(file);
                    self.suppressed = false;
                    self.sync();
                    self.publish();
                    if let Some(reply) = reply {
                        let _ = reply.send(());
                    }
                }
                Ok(Cmd::Dial(game, chat)) if !backlog.is_empty() => {
                    self.dial = (game, chat);
                    self.sync();
                }
                Ok(Cmd::Dial(game, chat)) => {
                    (self.dial, next) = latest_dial((game, chat), rx);
                    self.sync();
                }
                Ok(Cmd::Latency(samples)) => {
                    self.latency = samples;
                    self.graph.set_latency(samples);
                    self.sync();
                }
                Ok(Cmd::Reset(reply)) => {
                    self.reset();
                    self.publish();
                    let _ = reply.send(());
                }
                Ok(Cmd::Shutdown(reply)) => {
                    self.stopping = true;
                    self.graph.teardown();
                    let _ = reply.send(());
                    return;
                }
                #[cfg(test)]
                Ok(Cmd::Panic(_reply)) => panic!("mixer engine test crash"),
                Err(RecvTimeoutError::Timeout) => self.sync(),
                Err(RecvTimeoutError::Disconnected) => {
                    self.stopping = true;
                    return self.graph.teardown();
                }
            }
            if woke(&mut self.suspended, time_suspended())
                && !self.suppressed
                && self.file.as_ref().is_some_and(|file| file.enabled)
            {
                info!("mixer: system resumed; reopening devices as they return");
                self.graph.on_resume();
            }
            self.shared.flush(false);
            self.publish();
        }
    }

    /// Kill-switch: the graph goes and stays down until the next `Apply`.
    /// ChatMix is handed back, but stays down too (`reset_all`) until its
    /// headset (re)connects.
    fn reset(&mut self) {
        // Before the teardown: one that panics stays down at the restart.
        self.suppressed = true;
        self.graph.teardown();
        // The kill-switch drops the default-sink claim too.
        self.game = None;
        if std::mem::take(&mut self.handed_over) {
            // Suppressed first: handed back before, it would come up at once.
            if let Err(e) = self.audio.reset_all() {
                warn!("mixer reset: {e:#}");
            }
            self.hand_back("mixer reset");
        }
    }

    /// Give ChatMix back. `hand_over` marks its error seen (as for a caller
    /// that is told), so a failure is pushed from here.
    fn hand_back(&self, why: &str) {
        if let Err(e) = self.audio.hand_over(false) {
            warn!("{why}: {e:#}");
            let _ = self.shared.events.send(AdapterEvent::Error {
                device: None,
                message: format!("Mixer: ChatMix could not be brought back: {e:#}"),
            });
        }
    }

    /// After a crash: the graph's processes go (a fresh graph is built at
    /// the next sync), ChatMix is handed back, the status says not running.
    /// `wait`: until the restart (`None`: the next edit).
    fn recover(&mut self, wait: Option<Duration>) {
        // Gone before ChatMix comes back (same sink names). Its teardown runs
        // on state that just panicked: a panic there keeps nothing handed over.
        let mut old = std::mem::replace(
            &mut self.graph,
            MixerGraph::new(Naming::daemon(), self.latency),
        );
        if catch_unwind(AssertUnwindSafe(|| {
            old.teardown();
            drop(old);
        }))
        .is_err()
        {
            error!("mixer engine: tearing down the crashed graph failed");
        }
        self.game = None;
        let handed_back = std::mem::take(&mut self.handed_over);
        if handed_back {
            // A kill-switch that crashed: ChatMix stays down, as `reset`
            // leaves it.
            if self.suppressed {
                if let Err(e) = self.audio.reset_all() {
                    warn!("mixer crashed: {e:#}");
                }
            }
            self.hand_back("mixer crashed");
        }
        lock(&self.shared.status).running = false;
        lock(&self.shared.meters).clear();
        let chatmix_back = handed_back && !self.suppressed;
        let message = match wait {
            Some(wait) => format!(
                "Mixer: the engine crashed; it restarts in {} s{}",
                wait.as_secs(),
                if chatmix_back {
                    " (ChatMix is back on its own until then)"
                } else {
                    ""
                }
            ),
            None => format!(
                "Mixer: the engine crashed {MAX_CRASHES} times in a row; it stays off until the \
                 mixer is changed again{}",
                if chatmix_back {
                    " (ChatMix is back on its own)"
                } else {
                    ""
                }
            ),
        };
        let _ = self.shared.events.send(AdapterEvent::Error {
            device: None,
            message,
        });
    }

    /// Build / heal the graph while on; tear it down and hand ChatMix back
    /// while off.
    fn sync(&mut self) {
        self.graph.reap();
        if self.suppressed {
            return;
        }
        let Some(file) = &self.file else {
            return;
        };
        if !file.enabled {
            if !self.graph.is_empty() || self.graph.running() {
                self.graph.teardown();
            }
            if self.handed_over {
                self.handed_over = false;
                self.game = None;
                self.hand_back("mixer off");
            }
            return;
        }
        if !self.handed_over {
            self.handed_over = true;
            if let Err(e) = self.audio.hand_over(true) {
                warn!("mixer on: {e:#}");
            }
            // Dial moves while ChatMix was not ours were not forwarded.
            self.dial = self.audio.chatmix_dial();
        }
        let live = &file.live;
        self.graph.reconcile(live, self.dial);
        let game = live.inputs.iter().any(|i| {
            matches!(&i.kind, InputKind::Virtual { node_name, .. } if node_name == CHATMIX_GAME)
                && self
                    .graph
                    .meter_node(&(Side::Input, i.id.clone()))
                    .is_some()
        });
        let told = tell_default(&mut self.game, &mut self.game_failed, game, |game| {
            self.audio.mixer_default(game)
        });
        if let Some(error) = told {
            warn!("mixer default sink: {error}");
            let _ = self.shared.events.send(AdapterEvent::Error {
                device: None,
                message: format!("Mixer: default output: {error}"),
            });
        }
    }

    /// Publish status and meter nodes; send `MixerUpdated` if anything changed.
    /// A failed device or app listing keeps the lists published before.
    fn publish(&mut self) {
        // Nothing before a file came (`GetMixer` says why).
        let Some(file) = &self.file else {
            return;
        };
        let live = &file.live;
        let mut created: Vec<&str> = self.graph.node_names();
        created.extend(live.inputs.iter().filter_map(|i| match &i.kind {
            InputKind::Virtual { node_name, .. } => Some(node_name.as_str()),
            InputKind::Hardware { .. } => None,
        }));
        created.extend(live.outputs.iter().filter_map(|o| match &o.kind {
            OutputKind::Virtual { node_name } => Some(node_name.as_str()),
            OutputKind::Hardware { .. } => None,
        }));
        let listed = devices(&created)
            .and_then(|(list, _)| Ok((list.into_iter().map(|d| d.device).collect(), apps()?)));
        let (devices, apps) = match listed {
            Ok(lists) => {
                is_new_error(&mut self.listing_failed, None);
                lists
            }
            Err(e) => {
                let error = format!("{e:#}");
                if is_new_error(&mut self.listing_failed, Some(&error)) {
                    warn!("mixer: listing audio devices and apps: {error}");
                }
                let published = lock(&self.shared.status);
                (published.devices.clone(), published.apps.clone())
            }
        };
        let status = MixerStatus {
            running: self.graph.running(),
            problems: self.graph.problems().to_vec(),
            devices,
            apps,
        };
        *lock(&self.shared.meters) = live
            .inputs
            .iter()
            .map(|i| (Side::Input, i.id.clone()))
            .chain(live.outputs.iter().map(|o| (Side::Output, o.id.clone())))
            .filter_map(|key| Some((key.clone(), self.graph.meter_node(&key)?)))
            .collect();
        *lock(&self.shared.status) = status.clone();
        let state = MixerState {
            file: file.clone(),
            status,
        };
        let mut sent = lock(&self.shared.sent);
        if sent.as_ref() != Some(&state) {
            *sent = Some(state.clone());
            let _ = self
                .shared
                .events
                .send(AdapterEvent::MixerUpdated(Box::new(state)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hako_core::mixer::{mixer_path, Output, OutputKind};
    use tokio::sync::broadcast;

    fn paths(name: &str) -> ConfigPaths {
        let root = std::env::temp_dir().join(format!("hako-mixer-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = ConfigPaths {
            config_toml: root.join("config.toml"),
            devices_dir: root.join("devices"),
            profiles_dir: root.join("profiles"),
            remaps_dir: root.join("remaps"),
            root,
        };
        paths.ensure().unwrap();
        paths
    }

    /// A mixer that stays off: its actor never touches PipeWire's graph.
    fn service(paths: &ConfigPaths) -> (MixerService, broadcast::Receiver<AdapterEvent>) {
        let (events, rx) = broadcast::channel(64);
        let mixer = MixerService::start(paths.clone(), Arc::new(AudioService::new()), events, 256);
        (mixer, rx)
    }

    fn b1() -> MixerOp {
        MixerOp::PutOutput {
            output: Output {
                id: "B1".into(),
                label: "Test".into(),
                kind: OutputKind::Virtual {
                    node_name: "hako-test-never-built".into(),
                },
                chain: Default::default(),
                gain_db: 0.0,
                mute: false,
                mono: false,
            },
        }
    }

    /// A failed default-output claim is tried again once `DEFAULT_RETRY`
    /// has passed, its error pushed once; a successful one is not repeated.
    #[test]
    fn a_failed_default_output_is_tried_again_later() {
        let (mut told, mut failed) = (None, None);
        let calls = std::cell::Cell::new(0);
        let fails = |_: bool| -> Result<()> {
            calls.set(calls.get() + 1);
            anyhow::bail!("no default metadata")
        };
        let error = tell_default(&mut told, &mut failed, true, fails);
        assert_eq!(error.as_deref(), Some("no default metadata"));
        assert_eq!(told, None, "not told: tried again");
        assert_eq!(tell_default(&mut told, &mut failed, true, fails), None);
        assert_eq!(calls.get(), 1, "not before its time");
        failed.as_mut().unwrap().1 = Instant::now();
        assert_eq!(tell_default(&mut told, &mut failed, true, fails), None);
        assert_eq!(
            calls.get(),
            2,
            "due: tried again, the same error not pushed"
        );
        failed.as_mut().unwrap().1 = Instant::now();
        assert_eq!(tell_default(&mut told, &mut failed, true, |_| Ok(())), None);
        assert_eq!((told, failed.is_none()), (Some(true), true));
        assert_eq!(tell_default(&mut told, &mut failed, true, fails), None);
        assert_eq!(calls.get(), 2, "told: not again");

        // A failed release (it may have dropped the claim anyway) is not
        // "told": `Hako_Game` coming back claims it again.
        assert!(tell_default(&mut told, &mut failed, false, fails).is_some());
        assert_eq!(told, None);
        failed.as_mut().unwrap().1 = Instant::now();
        let claimed = std::cell::Cell::new(false);
        tell_default(&mut told, &mut failed, true, |game| {
            claimed.set(game);
            Ok(())
        });
        assert!(claimed.get(), "claimed again");
        assert_eq!(told, Some(true));
    }

    /// A stop during a crashed engine's backoff is answered at once.
    #[test]
    fn a_stop_does_not_wait_out_a_crash_backoff() {
        let paths = paths("crash-stop");
        let (mixer, mut events) = service(&paths);
        let (reply, done) = mpsc::channel();
        mixer.tx.send(Cmd::Panic(reply)).unwrap();
        assert_eq!(done.recv(), Err(mpsc::RecvError));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut told = false;
        while !told && Instant::now() < deadline {
            match events.try_recv() {
                Ok(AdapterEvent::Error { message, .. }) => told = message.contains("crashed"),
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(told, "no Error event");
        let started = Instant::now();
        mixer.reset().unwrap();
        mixer.shutdown();
        assert!(
            started.elapsed() < RESTART_FIRST / 2,
            "{:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    /// A crash while hakod stops is not restarted: nothing comes back up.
    #[test]
    fn a_crash_while_stopping_is_not_restarted() {
        let paths = paths("crash-stopping");
        let (mixer, mut events) = service(&paths);
        lock(&mixer.shared.cache).stopped = true;
        let (reply, done) = mpsc::channel();
        mixer.tx.send(Cmd::Panic(reply)).unwrap();
        assert_eq!(done.recv(), Err(mpsc::RecvError));
        let deadline = Instant::now() + Duration::from_secs(5);
        while mixer.tx.send(Cmd::Latency(256)).is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            mixer.tx.send(Cmd::Latency(256)).is_err(),
            "the engine is gone"
        );
        let restarts = std::iter::from_fn(|| events.try_recv().ok()).any(
            |e| matches!(e, AdapterEvent::Error { message, .. } if message.contains("restarts")),
        );
        assert!(!restarts);
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    /// An actor that never builds anything (no file, a test graph).
    fn actor(paths: &ConfigPaths) -> Actor {
        let (events, _) = broadcast::channel(8);
        let naming = Naming {
            nodes: "hako-test-actor-".into(),
            files: "hako-test-actor-".into(),
            args: String::new(),
        };
        Actor {
            graph: MixerGraph::new(naming, 256),
            file: None,
            dial: (1.0, 1.0),
            handed_over: false,
            suppressed: false,
            stopping: false,
            game: None,
            game_failed: None,
            latency: 256,
            listing_failed: None,
            suspended: Duration::ZERO,
            audio: Arc::new(AudioService::new()),
            shared: Arc::new(Shared {
                paths: paths.clone(),
                cache: Mutex::default(),
                status: Mutex::default(),
                meters: Mutex::default(),
                events,
                sent: Mutex::default(),
            }),
        }
    }

    #[test]
    fn a_suspend_of_a_second_or_more_counts_as_a_resume() {
        let mut last = Duration::from_secs(10);
        assert!(
            !woke(&mut last, Duration::from_millis(10_400)),
            "clock jitter"
        );
        assert!(woke(&mut last, Duration::from_secs(3_600)));
        assert_eq!(last, Duration::from_secs(3_600));
        assert!(
            !woke(&mut last, Duration::from_secs(3_600)),
            "once per resume"
        );
        assert!(time_suspended() < Duration::from_secs(365 * 24 * 3600));
    }

    /// After `MAX_CRASHES` in a row the engine stays down until an edit
    /// (one try each); a stop is answered at once.
    #[test]
    fn a_crashing_engine_gives_up_until_the_next_edit() {
        let mut crashes = 0;
        let waits: Vec<_> = (0..MAX_CRASHES)
            .map(|_| restart_wait(&mut crashes, Duration::ZERO))
            .collect();
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(waits, [secs(1), secs(2), secs(4), secs(8), None]);
        assert_eq!(restart_wait(&mut crashes, Duration::ZERO), None);
        assert_eq!(
            restart_wait(&mut crashes, RECOVERED_AFTER),
            Some(RESTART_FIRST),
            "ran long enough: starts over"
        );

        let paths = paths("given-up");
        let mut actor = actor(&paths);
        let (tx, rx) = mpsc::channel();
        let (reply, done) = mpsc::channel();
        for cmd in [
            Cmd::Dial(0.5, 1.0),
            Cmd::Latency(64),
            Cmd::Apply(MixerFile::default(), Some(reply)),
            Cmd::Latency(128),
        ] {
            tx.send(cmd).unwrap();
        }
        let mut backlog = VecDeque::new();
        assert!(back_off(&mut actor, &rx, None, &mut backlog));
        assert!(matches!(
            backlog.make_contiguous(),
            [Cmd::Dial(..), Cmd::Latency(64), Cmd::Apply(..)]
        ));
        assert!(done.try_recv().is_err(), "the restarted engine answers it");
        let (reply, done) = mpsc::channel();
        tx.send(Cmd::Shutdown(reply)).unwrap();
        assert!(!back_off(&mut actor, &rx, None, &mut backlog));
        assert_eq!(done.try_recv(), Ok(()));
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    /// Dial reports queued during a backoff collapse into the last of each
    /// run; the order of the rest is kept.
    #[test]
    fn dial_reports_queued_in_a_backoff_collapse() {
        let mut backlog = VecDeque::new();
        for cmd in [
            Cmd::Dial(0.1, 1.0),
            Cmd::Dial(0.2, 1.0),
            Cmd::Latency(64),
            Cmd::Dial(0.3, 1.0),
            Cmd::Dial(0.4, 1.0),
        ] {
            queue(&mut backlog, cmd);
        }
        assert!(matches!(
            backlog.make_contiguous(),
            [Cmd::Dial(0.2, 1.0), Cmd::Latency(64), Cmd::Dial(0.4, 1.0)]
        ));
    }

    /// A burst of dial reports is one sync with the last; whatever came
    /// after them is next, in order.
    #[test]
    fn queued_dial_reports_collapse_into_the_last() {
        let (tx, rx) = mpsc::channel();
        for cmd in [
            Cmd::Dial(0.2, 1.0),
            Cmd::Dial(0.4, 1.0),
            Cmd::Latency(64),
            Cmd::Dial(0.9, 1.0),
        ] {
            tx.send(cmd).unwrap();
        }
        let (dial, next) = latest_dial((0.0, 1.0), &rx);
        assert_eq!(dial, (0.4, 1.0));
        assert!(matches!(next, Some(Cmd::Latency(64))));
        assert!(matches!(rx.try_recv(), Ok(Cmd::Dial(0.9, 1.0))));
        assert!(matches!(latest_dial(dial, &rx), ((0.4, 1.0), None)));
    }

    #[test]
    fn patches_are_all_or_nothing_and_fader_drags_write_later() {
        let paths = paths("patch");
        let (mixer, mut events) = service(&paths);
        let on_disk = || load_mixer(&paths).unwrap();

        let ops = vec![b1(); MAX_MIXER_OPS + 1];
        assert!(matches!(mixer.patch(&ops), Err(PatchError::Invalid(_))));
        // The second op fails: the first is not applied either.
        let bad = [
            b1(),
            MixerOp::SetOutputGain {
                output: "B7".into(),
                gain_db: 0.0,
            },
        ];
        assert!(matches!(mixer.patch(&bad), Err(PatchError::Invalid(_))));
        assert!(!mixer_path(&paths).exists());

        // Structural: written at once.
        let state = mixer.patch(&[b1()]).unwrap();
        assert_eq!(state.file.live.outputs.len(), 1);
        assert_eq!(on_disk().live.outputs.len(), 1);
        assert!(!state.status.running, "off: nothing built");

        // A drag: the reply and GetMixer have it at once, the disk later.
        let drag = |db| MixerOp::SetOutputGain {
            output: "B1".into(),
            gain_db: db,
        };
        for db in [-1.0, -2.0, -3.0] {
            mixer.patch(&[drag(db)]).unwrap();
        }
        assert_eq!(mixer.state().unwrap().file.live.outputs[0].gain_db, -3.0);
        assert_eq!(on_disk().live.outputs[0].gain_db, 0.0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while on_disk().live.outputs[0].gain_db != -3.0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(on_disk().live.outputs[0].gain_db, -3.0);

        // A structural patch during a drag keeps the drag's value.
        mixer.patch(&[drag(-4.0)]).unwrap();
        mixer
            .patch(&[MixerOp::SetOutputMute {
                output: "B1".into(),
                mute: true,
            }])
            .unwrap();
        let file = on_disk();
        assert_eq!(file.live.outputs[0].gain_db, -4.0);
        assert!(file.live.outputs[0].mute);

        // Subscribers heard about each file: the first, the output, three
        // drags, the fourth and the mute (status-only changes are PipeWire's).
        let mut files: Vec<MixerFile> = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let AdapterEvent::MixerUpdated(state) = ev {
                assert!(!state.file.enabled);
                if files.last() != Some(&state.file) {
                    files.push(state.file);
                }
            }
        }
        assert_eq!(files.len(), 7, "{files:?}");
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn line_in_that_was_on_moves_into_a_mixer_never_set_up() {
        let mut file = MixerFile::default();
        assert!(migrates(true, &file), "no mixer.toml yet");
        assert!(!migrates(false, &file), "line-in was off: nothing changes");
        file.enabled = true;
        assert!(!migrates(true, &file), "on, even if empty: set up");
        file.enabled = false;
        if let MixerOp::PutOutput { output } = b1() {
            file.live.outputs.push(output);
        }
        assert!(!migrates(true, &file), "a layout exists (mixer turned off)");
        let moved = MixerFile {
            line_in_moved: true,
            ..MixerFile::default()
        };
        assert!(!migrates(true, &moved), "moved once already");

        // The headset's device file says whether line-in was on.
        let paths = paths("legacy");
        assert_eq!(legacy_line_in(&paths), (false, None));
        let save = |on: bool| {
            let settings = [
                (SettingKey::AuxEnabled, hako_core::SettingValue::Bool(on)),
                (
                    SettingKey::AuxCapturePercent,
                    hako_core::SettingValue::Int(140),
                ),
            ]
            .map(|(k, v)| (k.as_str().to_string(), v))
            .into();
            hako_core::config::save_device_settings(&paths, 0x1038, 0x12e5, &settings).unwrap();
        };
        std::fs::write(paths.devices_dir.join("notes.txt"), "x").unwrap();
        save(true);
        assert_eq!(legacy_line_in(&paths), (true, Some(100)));
        save(false);
        assert_eq!(legacy_line_in(&paths), (false, Some(100)));
        // Off: the mixer file is left as it is (nothing written).
        let (events, _) = broadcast::channel(8);
        let mixer = MixerService::start(paths.clone(), Arc::new(AudioService::new()), events, 256);
        assert!(!mixer_path(&paths).exists());
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn a_line_in_on_in_any_headset_file_counts() {
        let save = |paths: &ConfigPaths, pid, on: bool| {
            let settings = [(
                SettingKey::AuxEnabled.as_str().to_string(),
                hako_core::SettingValue::Bool(on),
            )]
            .into();
            hako_core::config::save_device_settings(paths, 0x1038, pid, &settings).unwrap();
        };
        // Both write orders: one of them lists the file with it off first.
        for (n, order) in [[0x12e0, 0x12e5], [0x12e5, 0x12e0]].iter().enumerate() {
            let paths = paths(&format!("legacy-two-{n}"));
            for &pid in order {
                save(&paths, pid, pid == 0x12e5);
            }
            assert_eq!(legacy_line_in(&paths), (true, None), "{order:x?}");
            let _ = std::fs::remove_dir_all(&paths.root);
        }
    }

    #[test]
    fn an_existing_layout_gets_the_old_line_in_jack_once() {
        let source = |node: &str, input: Option<&str>| Source {
            node: node.into(),
            description: String::new(),
            trim_db: 0.0,
            mute: false,
            alsa_input: input.map(Into::into),
            capture_percent: input.map(|_| 47),
        };
        let line_in = source("alsa_input.pci-line", Some("Line"));
        let strip = |id: &str, sources: Vec<Source>| hako_core::mixer::Input {
            id: id.into(),
            label: id.into(),
            kind: InputKind::Hardware { sources },
            chain: Default::default(),
            gain_db: 0.0,
            mute: false,
            solo: false,
            routes: Vec::new(),
            chatmix: None,
        };
        let mut file = MixerFile::default();
        file.live.inputs = vec![
            strip("line-in", vec![source("alsa_input.pci-line", None)]),
            strip("mic", vec![source("alsa_input.usb-mic", None)]),
        ];
        file.scenes.push(hako_core::mixer::NamedScene {
            name: "Saved".into(),
            scene: file.live.clone(),
        });
        assert!(fill_line_in_capture(&mut file, &line_in));
        let first = |scene: &Scene, i: usize| match &scene.inputs[i].kind {
            InputKind::Hardware { sources } => sources[0].clone(),
            InputKind::Virtual { .. } => unreachable!(),
        };
        for scene in [&file.live, &file.scenes[0].scene] {
            assert_eq!(first(scene, 0).alsa_input.as_deref(), Some("Line"));
            assert_eq!(first(scene, 0).capture_percent, Some(47));
            assert_eq!(first(scene, 1).alsa_input, None, "other devices untouched");
        }
        // A choice the user made later ("Leave as is" or another jack) stays.
        if let InputKind::Hardware { sources } = &mut file.live.inputs[0].kind {
            sources[0].alsa_input = Some("Rear Mic".into());
        }
        assert!(
            !fill_line_in_capture(&mut file, &line_in),
            "nothing left to fill"
        );
        assert_eq!(first(&file.live, 0).alsa_input.as_deref(), Some("Rear Mic"));
    }

    #[test]
    fn a_profile_layout_replaces_the_live_one_only() {
        let paths = paths("set-live");
        let (mixer, _events) = service(&paths);
        mixer.patch(&[b1()]).unwrap();
        // A drag whose write is still pending.
        mixer
            .patch(&[MixerOp::SetOutputGain {
                output: "B1".into(),
                gain_db: -9.0,
            }])
            .unwrap();
        let MixerOp::PutOutput { output: mut b2 } = b1() else {
            unreachable!()
        };
        b2.id = "B2".into();
        let layout = Scene {
            inputs: Vec::new(),
            outputs: vec![b2],
        };

        let mut bad = layout.clone();
        bad.outputs[0].id = "X9".into();
        assert!(matches!(mixer.set_live(bad), Err(PatchError::Invalid(_))));
        assert_eq!(mixer.state().unwrap().file.live.outputs[0].gain_db, -9.0);

        // A lone source's trim out of range is refused, not folded away.
        let lone = |trim_db, gain_db| {
            let mut scene = layout.clone();
            scene.inputs.push(hako_core::mixer::Input {
                id: "mic".into(),
                label: "Mic".into(),
                kind: InputKind::Hardware {
                    sources: vec![Source {
                        node: "alsa_input.usb-mic".into(),
                        description: String::new(),
                        trim_db,
                        mute: false,
                        alsa_input: None,
                        capture_percent: None,
                    }],
                },
                chain: Default::default(),
                gain_db,
                mute: false,
                solo: false,
                routes: Vec::new(),
                chatmix: None,
            });
            scene
        };
        assert!(matches!(
            mixer.set_live(lone(30.0, -40.0)),
            Err(PatchError::Invalid(_))
        ));
        let state = mixer.set_live(lone(4.0, -10.0)).unwrap();
        assert_eq!(state.file.live, lone(0.0, -6.0), "valid: normalised");

        let state = mixer.set_live(layout.clone()).unwrap();
        assert_eq!(state.file.live, layout);
        assert!(!state.file.enabled && !state.status.running, "still off");
        assert_eq!(load_mixer(&paths).unwrap().live, layout, "written at once");
        // The drag's late write does not bring the old layout back.
        mixer.shutdown();
        assert_eq!(load_mixer(&paths).unwrap().live, layout);
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn saved_scenes_become_profiles_once() {
        assert_eq!(scene_stays("Streaming", &["Night".into()]), None);
        assert!(scene_stays("Night", &["Night".into()]).is_some());
        assert!(scene_stays("Late: night", &[]).is_some());

        let paths = paths("scenes");
        let MixerOp::PutOutput { output } = b1() else {
            unreachable!()
        };
        let scene = Scene {
            inputs: Vec::new(),
            outputs: vec![output],
        };
        let taken = ProfileFile {
            version: 1,
            name: "Night".into(),
            devices: Default::default(),
            mixer: None,
        };
        save_profile(&paths, &taken).unwrap();
        update_mixer(&paths, |f| {
            f.scenes = ["Streaming", "Night", "Late: night"]
                .map(|name| hako_core::mixer::NamedScene {
                    name: name.into(),
                    scene: scene.clone(),
                })
                .into();
            Ok(())
        })
        .unwrap();

        let names = |file: &MixerFile| -> Vec<String> {
            file.scenes.iter().map(|s| s.name.clone()).collect()
        };
        let file = scenes_to_profiles(&paths, load_mixer(&paths).unwrap());
        assert_eq!(names(&file), ["Night", "Late: night"]);
        assert_eq!(names(&load_mixer(&paths).unwrap()), names(&file));
        let load = |name| hako_core::config::load_profile(&paths, name).unwrap();
        let profile = load("Streaming");
        assert_eq!(profile.mixer, Some(scene));
        assert!(profile.devices.is_empty());
        assert_eq!(load("Night").mixer, None, "an existing profile is kept");
        assert_eq!(list_profiles(&paths).unwrap(), ["Night", "Streaming"]);
        // Nothing left to move: the file is not touched again.
        let again = scenes_to_profiles(&paths, file.clone());
        assert_eq!(again, file);
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn edits_after_shutdown_are_refused_and_write_nothing() {
        let paths = paths("after-shutdown");
        let (mixer, _events) = service(&paths);
        mixer.patch(&[b1()]).unwrap();
        mixer.shutdown();
        let before = std::fs::read(mixer_path(&paths)).unwrap();
        let mute = MixerOp::SetOutputMute {
            output: "B1".into(),
            mute: true,
        };
        assert!(matches!(mixer.patch(&[mute]), Err(PatchError::Io(_))));
        assert!(matches!(
            mixer.set_live(Scene::default()),
            Err(PatchError::Io(_))
        ));
        assert_eq!(std::fs::read(mixer_path(&paths)).unwrap(), before);
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn an_old_single_source_trim_is_folded_on_disk_at_start() {
        let paths = paths("normalise");
        std::fs::write(
            mixer_path(&paths),
            "version = 1\n[[live.inputs]]\nid = \"l\"\nlabel = \"L\"\n[live.inputs.kind]\ntype = \"hardware\"\n[[live.inputs.kind.sources]]\nnode = \"alsa_input.x\"\ntrim_db = 4.0\n",
        )
        .unwrap();
        let (mixer, _events) = service(&paths);
        let text = std::fs::read_to_string(mixer_path(&paths)).unwrap();
        assert!(
            text.contains("gain_db = 4.0") && text.contains("trim_db = 0.0"),
            "{text}"
        );
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn a_pending_drag_is_saved_at_shutdown() {
        let paths = paths("shutdown");
        let (mixer, _events) = service(&paths);
        mixer.patch(&[b1()]).unwrap();
        mixer
            .patch(&[MixerOp::SetOutputGain {
                output: "B1".into(),
                gain_db: -9.0,
            }])
            .unwrap();
        mixer.shutdown();
        assert_eq!(load_mixer(&paths).unwrap().live.outputs[0].gain_db, -9.0);
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn a_crashed_engine_restarts_and_a_dead_one_fails_patches() {
        let paths = paths("crash");
        let (mixer, mut events) = service(&paths);
        // The change that crashed it gets an error, not its old state.
        let (reply, done) = mpsc::channel();
        mixer.tx.send(Cmd::Panic(reply)).unwrap();
        assert_eq!(done.recv(), Err(mpsc::RecvError));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut told = false;
        while !told && Instant::now() < deadline {
            match events.try_recv() {
                Ok(AdapterEvent::Error { message, .. }) => told = message.contains("crashed"),
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(told, "no Error event");
        // Restarted (after its backoff): patches are applied again.
        let state = mixer.patch(&[b1()]).unwrap();
        assert_eq!(state.file.live.outputs.len(), 1);

        let (tx, rx) = mpsc::channel();
        drop(rx);
        let dead = MixerService {
            tx,
            shared: mixer.shared.clone(),
            audio: mixer.audio.clone(),
        };
        let mute = |mute| MixerOp::SetOutputMute {
            output: "B1".into(),
            mute,
        };
        // Written, not confirmed: kept (a profile's layout has landed).
        assert!(matches!(
            dead.patch(&[mute(true)]),
            Err(PatchError::Kept(_))
        ));
        assert!(load_mixer(&paths).unwrap().live.outputs[0].mute);
        assert!(dead.reset().is_ok(), "no engine: nothing left to tear down");

        // An engine that drops the kill-switch's reply did not confirm it.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                drop(cmd);
            }
        });
        let wedged = MixerService {
            tx,
            shared: mixer.shared.clone(),
            audio: mixer.audio.clone(),
        };
        let e = wedged.reset().unwrap_err();
        assert!(format!("{e:#}").contains("crashed while stopping"), "{e:#}");
        assert!(matches!(
            wedged.patch(&[mute(false)]),
            Err(PatchError::Kept(_))
        ));
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn pending_faders_never_replace_an_external_layout() {
        let paths = paths("external-drag");
        let (mixer, _events) = service(&paths);
        mixer.patch(&[b1()]).unwrap();
        mixer
            .patch(&[MixerOp::SetOutputGain {
                output: "B1".into(),
                gain_db: -9.0,
            }])
            .unwrap();
        let (external, ()) = update_mixer(&paths, |file| {
            file.live.outputs[0].label = "External".into();
            Ok(())
        })
        .unwrap();
        mixer.shared.flush(true);
        assert_eq!(load_mixer(&paths).unwrap(), external);
        assert!(lock(&mixer.shared.cache).dirty.is_some());
        let mute = MixerOp::SetOutputMute {
            output: "B1".into(),
            mute: true,
        };
        assert!(matches!(mixer.patch(&[mute]), Err(PatchError::Io(_))));
        mixer.shutdown();
        assert_eq!(load_mixer(&paths).unwrap(), external);
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn a_failed_fader_write_stays_pending_and_is_retried() {
        let paths = paths("flush-retry");
        let (mixer, _events) = service(&paths);
        mixer.patch(&[b1()]).unwrap();
        mixer
            .patch(&[MixerOp::SetOutputGain {
                output: "B1".into(),
                gain_db: -9.0,
            }])
            .unwrap();
        // A directory in the file's place: reading it fails.
        std::fs::remove_file(mixer_path(&paths)).unwrap();
        std::fs::create_dir(mixer_path(&paths)).unwrap();
        mixer.shared.flush(true);
        assert!(lock(&mixer.shared.cache).dirty.is_some(), "still pending");
        std::fs::remove_dir(mixer_path(&paths)).unwrap();
        mixer.shared.flush(true);
        assert_eq!(load_mixer(&paths).unwrap().live.outputs[0].gain_db, -9.0);
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);
    }

    #[test]
    fn an_unreadable_file_is_an_error_not_replaced() {
        let paths = paths("broken");
        std::fs::write(mixer_path(&paths), "version = \"x\"").unwrap();
        let (mixer, mut events) = service(&paths);
        assert!(mixer.state().is_err());
        // No file: no heal publishes an empty mixer meanwhile.
        std::thread::sleep(HEAL * 2);
        assert!(!std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, AdapterEvent::MixerUpdated(_))));
        assert!(matches!(mixer.patch(&[b1()]), Err(PatchError::Io(_))));
        assert_eq!(
            std::fs::read_to_string(mixer_path(&paths)).unwrap(),
            "version = \"x\""
        );
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);

        // A fader drag pending when the file turns unreadable: kept, not
        // written over it, told once.
        let paths = self::paths("broken-drag");
        let (mixer, mut events) = service(&paths);
        mixer.patch(&[b1()]).unwrap();
        mixer
            .patch(&[MixerOp::SetOutputGain {
                output: "B1".into(),
                gain_db: -9.0,
            }])
            .unwrap();
        std::fs::write(mixer_path(&paths), "version = \"x\"").unwrap();
        mixer.shared.flush(true);
        mixer.shared.flush(true);
        assert_eq!(
            std::fs::read_to_string(mixer_path(&paths)).unwrap(),
            "version = \"x\""
        );
        assert!(lock(&mixer.shared.cache).dirty.is_some(), "still pending");
        let errors = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|e| matches!(e, AdapterEvent::Error { .. }))
            .count();
        assert_eq!(errors, 1);
        mixer.shutdown();
        let _ = std::fs::remove_dir_all(&paths.root);
    }
}
