//! The PipeWire control plane: one connection on its own thread, a registry
//! cache callers read without a round trip, and the few requests hako makes
//! (links, node `Props`, the default sink).
//!
//! The thread reconnects with backoff when the server goes away; meanwhile the
//! cache is empty and `connected` is false, and `AudioService`'s healing
//! rebuilds ChatMix / AUX once the nodes are back.
//!
//! Links are created without `object.linger`, so the server destroys them with
//! their proxy. Observed on PipeWire 1.6.2 with two `hako-test-` loopbacks
//! (`pw-link -l` while a test client held / dropped the proxy): present while
//! the proxy lives; gone after dropping it, after the client exits, and after
//! the client is SIGKILLed. A daemon crash therefore leaves no orphan links.

use anyhow::{anyhow, bail, Result};
use pipewire as pw;
use pw::{
    link::{Link as PwLink, LinkListener},
    metadata::{Metadata, MetadataListener},
    node::{Node as PwNode, NodeListener},
    properties::properties,
    proxy::{ProxyListener, ProxyT},
    spa,
    types::ObjectType,
};
use spa::param::ParamType;
use spa::pod::{serialize::PodSerializer, Object, Pod, Property, Value, ValueArray};
use spa::utils::dict::DictRef;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Longest a request waits for the engine thread (a hung server must not
/// hold the audio lock forever).
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// A fresh engine waits this long for its first registry snapshot.
const CONNECT_WAIT: Duration = Duration::from_secs(2);
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
/// Metadata key `wpctl set-default` writes; WirePlumber follows it.
const CONFIGURED_SINK: &str = "default.configured.audio.sink";
/// Metadata key pavucontrol's "move" writes; WirePlumber links the stream
/// to that node.
const TARGET: &str = "target.object";
/// The older key (a node id): the only one WirePlumber 0.4.8 (Ubuntu 22.04) reads.
const TARGET_NODE: &str = "target.node";
/// Linux `EPIPE`: the core error a lost connection reports.
const EPIPE: i32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    In,
    Out,
}

#[derive(Debug, Clone, Default)]
pub struct Node {
    pub name: String,
    pub media_class: String,
    pub running: bool,
    /// ALSA capture: negotiated `Format` and requested `audio.rate` (0 = automatic).
    pub format_rate: Option<u32>,
    pub requested_rate: Option<u32>,
    /// ALSA capture: requested `api.alsa.headroom`. The `api.alsa.headroom`
    /// prop is what the device opened with, and goes stale when this changes.
    pub requested_headroom: Option<u32>,
    /// Global props, then the bound node's full info props.
    pub props: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct Port {
    pub node: u32,
    pub name: String,
    pub direction: Direction,
    /// `audio.channel` (`FL`, `MONO`, `AUX0`, ...); the mixer links by it.
    pub channel: String,
}

#[derive(Debug, Clone)]
pub struct Link {
    pub output_port: u32,
    pub input_port: u32,
    /// Global props; links hako made also get their info props (`link.async`).
    pub props: HashMap<String, String>,
}

/// Registry cache, keyed by global id (id order is roughly creation order).
#[derive(Debug, Default)]
pub struct Graph {
    /// Holds a complete snapshot of a live server.
    pub connected: bool,
    /// The first connection attempt has finished (either way).
    settled: bool,
    pub nodes: BTreeMap<u32, Node>,
    pub ports: BTreeMap<u32, Port>,
    pub links: BTreeMap<u32, Link>,
    /// Node name in the `default` metadata's `default.audio.sink`.
    pub default_sink: Option<String>,
    /// Node name in `default.configured.audio.sink`: the user's choice,
    /// kept while that node is absent (`default_sink` is then a fallback).
    pub configured_sink: Option<String>,
}

impl Graph {
    /// PipeWire reuses global ids when devices come and go.
    pub fn node_instance(&self, id: u32, serial: &str) -> Option<&Node> {
        self.nodes
            .get(&id)
            .filter(|n| n.props.get("object.serial").map(String::as_str) == Some(serial))
    }

    pub fn node_id(&self, name: &str) -> Option<u32> {
        self.nodes
            .iter()
            .find(|(_, node)| node.name == name)
            .map(|(&id, _)| id)
    }

    /// `(node name, port name)` of every port in `direction`, in id order.
    pub fn port_names(&self, direction: Direction) -> Vec<(&str, &str)> {
        self.ports
            .values()
            .filter(|port| port.direction == direction)
            .filter_map(|port| {
                Some((
                    self.nodes.get(&port.node)?.name.as_str(),
                    port.name.as_str(),
                ))
            })
            .collect()
    }

    /// `(node id, port id)` of `node:port`.
    pub fn port(&self, node: &str, port: &str, direction: Direction) -> Option<(u32, u32)> {
        self.ports
            .iter()
            .find(|(_, p)| {
                p.direction == direction
                    && p.name == port
                    && self.nodes.get(&p.node).is_some_and(|n| n.name == node)
            })
            .map(|(&id, p)| (p.node, id))
    }

    pub fn has_ports(&self, node: &str, direction: Direction, ports: &[&str]) -> bool {
        ports
            .iter()
            .all(|port| self.port(node, port, direction).is_some())
    }

    /// Audio ports of `node` in `direction` (a sink's monitor ports are not),
    /// as `(port id, channel)` in id order.
    pub fn channels(&self, node: &str, direction: Direction) -> Vec<(u32, &str)> {
        let Some(id) = self.node_id(node) else {
            return Vec::new();
        };
        self.ports
            .iter()
            .filter(|(_, p)| {
                p.node == id && p.direction == direction && !p.name.starts_with("monitor_")
            })
            .map(|(&port, p)| (port, p.channel.as_str()))
            .collect()
    }

    /// `(node id, port id)` of `node`'s `channel` port in `direction`.
    pub fn channel_port(
        &self,
        node: &str,
        channel: &str,
        direction: Direction,
    ) -> Option<(u32, u32)> {
        let id = self.node_id(node)?;
        self.channels(node, direction)
            .into_iter()
            .find(|(_, c)| *c == channel)
            .map(|(port, _)| (id, port))
    }

    fn port_label(&self, id: u32) -> Option<String> {
        let port = self.ports.get(&id)?;
        Some(format!(
            "{}:{}",
            self.nodes.get(&port.node)?.name,
            port.name
        ))
    }

    /// Every link as `("node:port", "node:port")`, like `pw-link -l`.
    pub fn link_names(&self) -> HashSet<(String, String)> {
        self.links
            .values()
            .filter_map(|link| {
                Some((
                    self.port_label(link.output_port)?,
                    self.port_label(link.input_port)?,
                ))
            })
            .collect()
    }

    pub fn links_between(&self, output_port: u32, input_port: u32) -> Vec<u32> {
        self.links
            .iter()
            .filter(|(_, l)| l.output_port == output_port && l.input_port == input_port)
            .map(|(&id, _)| id)
            .collect()
    }

    fn capture_param(&mut self, id: u32, kind: ParamType, pod: Option<&Pod>) {
        let Some(node) = self.nodes.get_mut(&id) else {
            return;
        };
        match kind {
            ParamType::Format => {
                node.format_rate = pod.and_then(|pod| {
                    let mut format = spa::param::audio::AudioInfoRaw::new();
                    format.parse(pod).ok()?;
                    Some(format.rate())
                });
            }
            ParamType::Props => {
                if let Some(rate) = pod.and_then(|pod| requested(pod, c"audio.rate")) {
                    node.requested_rate = Some(rate);
                }
                if let Some(frames) = pod.and_then(|pod| requested(pod, c"api.alsa.headroom")) {
                    node.requested_headroom = Some(frames);
                }
            }
            _ => {}
        }
    }

    fn merge_node(&mut self, id: u32, props: HashMap<String, String>) {
        let node = self.nodes.entry(id).or_default();
        if let Some(name) = props.get("node.name") {
            node.name = name.clone();
        }
        if let Some(class) = props.get("media.class") {
            node.media_class = class.clone();
        }
        node.props.extend(props);
    }

    fn merge_link(&mut self, id: u32, ports: (u32, u32), props: HashMap<String, String>) {
        self.links
            .entry(id)
            .or_insert_with(|| Link {
                output_port: ports.0,
                input_port: ports.1,
                props: HashMap::new(),
            })
            .props
            .extend(props);
    }
}

/// The node name in a `default.audio.sink` value (`{ "name": "..." }`).
pub fn parse_default_name(json: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()?
        .get("name")?
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The `Spa:String:JSON` value `wpctl set-default` writes.
pub fn format_default_name(name: &str) -> String {
    serde_json::json!({ "name": name }).to_string()
}

/// A core error that means the connection is gone. The server also reports
/// harmless ones on the core ("unknown resource" when a proxy is destroyed
/// after its object went, e.g. links of a node that exited).
pub(crate) fn connection_lost(id: u32, res: i32) -> bool {
    id == pw::core::PW_ID_CORE && res == -EPIPE
}

/// The `(key, type, value)` metadata properties that move a stream to
/// `target` (`id`: its node id), or clear them (`None`).
fn target_properties(
    target: Option<&str>,
    id: Option<u32>,
) -> [(&'static str, Option<&'static str>, Option<String>); 2] {
    [
        (TARGET, None, target.map(str::to_string)),
        (
            TARGET_NODE,
            Some("Spa:Id"),
            target.and(id).map(|id| id.to_string()),
        ),
    ]
}

/// `Props` with `channelVolumes` set, every channel to `volume` (mute untouched).
pub fn volume_pod(volume: f32, channels: usize) -> Result<Vec<u8>> {
    props_pod(vec![Property::new(
        spa::sys::SPA_PROP_channelVolumes,
        Value::ValueArray(ValueArray::Float(vec![volume; channels])),
    )])
}

/// `Props` with `channelVolumes` (every channel `volume`, linear) and `mute`.
pub fn fader_pod(volume: f32, mute: bool, channels: usize) -> Result<Vec<u8>> {
    props_pod(vec![
        Property::new(
            spa::sys::SPA_PROP_channelVolumes,
            Value::ValueArray(ValueArray::Float(vec![volume; channels])),
        ),
        Property::new(spa::sys::SPA_PROP_mute, Value::Bool(mute)),
    ])
}

/// `Props` with a filter-chain `params` struct: `"node:port" value` pairs.
pub fn params_pod(params: &[(String, f32)]) -> Result<Vec<u8>> {
    let values = params
        .iter()
        .flat_map(|(key, value)| [Value::String(key.clone()), Value::Float(*value)])
        .collect();
    props_pod(vec![Property::new(
        spa::sys::SPA_PROP_params,
        Value::Struct(values),
    )])
}

/// `Props` with an ALSA node's `api.alsa.headroom`: the frames it keeps
/// beyond a cycle (PipeWire applies it when the node opens or its driver
/// changes).
pub fn headroom_pod(frames: u32) -> Result<Vec<u8>> {
    alsa_int_pod("api.alsa.headroom", frames)
}

fn alsa_int_pod(key: &str, value: u32) -> Result<Vec<u8>> {
    props_pod(vec![Property::new(
        spa::sys::SPA_PROP_params,
        Value::Struct(vec![
            Value::String(key.into()),
            Value::Int(i32::try_from(value)?),
        ]),
    )])
}

/// The adapter emits more than one Props object. Only the ALSA one
/// carries `key` (the rate to restore, which need not match the running
/// format; the headroom).
fn requested(pod: &Pod, key: &std::ffi::CStr) -> Option<u32> {
    let params = pod
        .as_object()
        .ok()?
        .find_prop(spa::utils::Id(spa::sys::SPA_PROP_params))?;
    let mut fields = params.value().as_struct().ok()?.fields();
    while let Some(name) = fields.next() {
        let value = fields.next()?;
        if name.get_string_raw().ok()?? == key {
            return value.get_int().ok()?.try_into().ok();
        }
    }
    None
}

fn props_pod(properties: Vec<Property>) -> Result<Vec<u8>> {
    let object = Value::Object(Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Props,
        id: spa::sys::SPA_PARAM_Props,
        properties,
    });
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &object)
        .map_err(|error| anyhow!("serialize Props: {error:?}"))?;
    Ok(cursor.into_inner())
}

type Reply = mpsc::Sender<Result<u32, String>>;

enum Request {
    Link {
        token: u64,
        output: (u32, u32),
        input: (u32, u32),
        reply: Reply,
    },
    Unlink(u64),
    Destroy(u32, Reply),
    SetDefaultSink(Option<String>, Reply),
    SetTarget(u32, Option<String>, Reply),
    SetProps(u32, Vec<u8>, Reply),
    Suspend(u32, String, Option<Vec<u8>>, Reply),
}

impl Request {
    fn fail(self, message: &str) {
        let reply = match self {
            Request::Unlink(_) => return,
            Request::Link { reply, .. }
            | Request::Destroy(_, reply)
            | Request::SetDefaultSink(_, reply)
            | Request::SetTarget(_, _, reply)
            | Request::SetProps(_, _, reply)
            | Request::Suspend(_, _, _, reply) => reply,
        };
        let _ = reply.send(Err(message.to_string()));
    }
}

#[derive(Default)]
struct Shared {
    graph: Mutex<Graph>,
    changed: Condvar,
    /// Why the engine thread could not start (it is not restarted).
    failed: OnceLock<String>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Graph> {
        self.graph.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, f: impl FnOnce(&mut Graph)) {
        f(&mut self.lock());
        self.changed.notify_all();
    }

    /// The engine thread is gone for good: `engine` says why at once.
    fn fail(&self, error: String) {
        warn!("{error}");
        let _ = self.failed.set(error);
        self.update(|graph| graph.settled = true);
    }
}

pub struct Engine {
    shared: Arc<Shared>,
    requests: pw::channel::Sender<Request>,
    started: Instant,
}

static ENGINE: OnceLock<Engine> = OnceLock::new();

/// The process-wide engine, started on first use. Fails while PipeWire is
/// unreachable (right after start: once the first snapshot had its chance).
pub fn engine() -> Result<&'static Engine> {
    let engine = ENGINE.get_or_init(Engine::start);
    let wait = (engine.started + CONNECT_WAIT).saturating_duration_since(Instant::now());
    let (graph, _) = engine
        .shared
        .changed
        .wait_timeout_while(engine.shared.lock(), wait, |graph| !graph.settled)
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(error) = engine.shared.failed.get() {
        bail!("PipeWire engine failed to start: {error}");
    }
    if !graph.connected {
        bail!("PipeWire is not reachable");
    }
    Ok(engine)
}

impl Engine {
    fn start() -> Self {
        let shared = Arc::new(Shared::default());
        let (requests, receiver) = pw::channel::channel();
        let thread_shared = shared.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("hako-pipewire".into())
            .spawn(move || run(thread_shared, receiver))
        {
            shared.fail(format!("spawn PipeWire engine thread: {error}"));
        }
        Self {
            shared,
            requests,
            started: Instant::now(),
        }
    }

    /// Read the cache. `f` runs under its lock: no engine requests inside.
    pub fn with_graph<T>(&self, f: impl FnOnce(&Graph) -> T) -> T {
        f(&self.shared.lock())
    }

    /// Wait until `ready` holds for the cache (re-checked on every registry
    /// change, and at least every 100 ms so `ready` may poll a child process).
    pub fn wait_for(
        &self,
        timeout: Duration,
        mut ready: impl FnMut(&Graph) -> Result<bool>,
    ) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        let mut graph = self.shared.lock();
        loop {
            if ready(&graph)? {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            graph = self
                .shared
                .changed
                .wait_timeout(graph, left.min(Duration::from_millis(100)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn request(&self, request: impl FnOnce(Reply) -> Request) -> Result<u32> {
        let (reply, answer) = mpsc::channel();
        if self.requests.send(request(reply)).is_err() {
            bail!("PipeWire engine is not running");
        }
        match answer.recv_timeout(REPLY_TIMEOUT) {
            Ok(result) => result.map_err(anyhow::Error::msg),
            Err(RecvTimeoutError::Timeout) => {
                bail!("PipeWire did not answer within {REPLY_TIMEOUT:?}")
            }
            Err(RecvTimeoutError::Disconnected) => {
                bail!("PipeWire connection lost before the request completed")
            }
        }
    }

    /// Link `(node id, port id)` output to input. The link lives as long as
    /// the handle (and this process).
    pub fn link(&self, output: (u32, u32), input: (u32, u32)) -> Result<LinkHandle> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut handle = LinkHandle {
            id: 0,
            token: NEXT.fetch_add(1, Ordering::Relaxed),
            requests: self.requests.clone(),
        };
        let token = handle.token;
        handle.id = self.request(|reply| Request::Link {
            token,
            output,
            input,
            reply,
        })?;
        Ok(handle)
    }

    /// Destroy a global hako did not create (e.g. a lingering `pw-link` link).
    pub fn destroy(&self, id: u32) -> Result<()> {
        self.request(|reply| Request::Destroy(id, reply)).map(drop)
    }

    /// What `wpctl set-default` does: the configured default WirePlumber
    /// follows. `None` unsets it (WirePlumber picks one itself).
    pub fn set_default_sink(&self, name: Option<&str>) -> Result<()> {
        let name = name.map(str::to_string);
        self.request(|reply| Request::SetDefaultSink(name, reply))
            .map(drop)
    }

    /// Move a playback stream to the node named `target`, or (`None`) give
    /// it back to WirePlumber's choice.
    pub fn set_target(&self, stream: u32, target: Option<&str>) -> Result<()> {
        let target = target.map(str::to_string);
        self.request(|reply| Request::SetTarget(stream, target, reply))
            .map(drop)
    }

    /// `set_param(Props)` on a node (pod from `volume_pod` / `params_pod`).
    pub fn set_props(&self, node: u32, pod: Vec<u8>) -> Result<()> {
        self.request(|reply| Request::SetProps(node, pod, reply))
            .map(drop)
    }

    /// Reopen a device, optionally requesting a different ALSA rate first.
    /// A returning USB device can reuse another node's id, not its serial.
    pub fn suspend(&self, node: u32, serial: &str, rate: Option<u32>) -> Result<()> {
        let pod = rate.map(|r| alsa_int_pod("audio.rate", r)).transpose()?;
        self.request(|reply| Request::Suspend(node, serial.into(), pod, reply))
            .map(drop)
    }
}

/// Writes waiting for the sync issued after them, by its seq: the proxy
/// written to and the caller's reply.
type Writes = HashMap<i32, (u32, Reply)>;

/// Answer the write waiting for the sync `seq`; false when none is (one of
/// `connect`'s round trips).
fn sync_done(syncs: &mut Writes, seq: i32) -> bool {
    let Some((_, reply)) = syncs.remove(&seq) else {
        return false;
    };
    let _ = reply.send(Ok(0));
    true
}

/// The server refused a write to `proxy` (its error comes before the done
/// of the sync behind the write): the writes waiting on it fail with
/// `error`. False when none was waiting.
fn write_failed(syncs: &mut Writes, proxy: u32, error: &str) -> bool {
    let failed: Vec<i32> = syncs
        .iter()
        .filter(|(_, (p, _))| *p == proxy)
        .map(|(&seq, _)| seq)
        .collect();
    for seq in &failed {
        if let Some((_, reply)) = syncs.remove(seq) {
            let _ = reply.send(Err(error.to_string()));
        }
    }
    !failed.is_empty()
}

/// A link hako created; dropping it destroys the link.
pub struct LinkHandle {
    pub id: u32,
    token: u64,
    requests: pw::channel::Sender<Request>,
}

impl std::fmt::Debug for LinkHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LinkHandle({})", self.id)
    }
}

impl Drop for LinkHandle {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Unlink(self.token));
    }
}

fn dict(props: &DictRef) -> HashMap<String, String> {
    props
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn run(shared: Arc<Shared>, requests: pw::channel::Receiver<Request>) {
    pw::init();
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(mainloop) => mainloop,
        Err(error) => return shared.fail(format!("PipeWire main loop: {error}")),
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(context) => context,
        Err(error) => return shared.fail(format!("PipeWire context: {error}")),
    };
    let conn: Rc<RefCell<Option<Conn>>> = Rc::default();
    let handler = conn.clone();
    let _requests = requests.attach(mainloop.loop_(), move |request| {
        match handler.borrow().as_ref().filter(|conn| !conn.dead.get()) {
            Some(conn) => conn.handle(request),
            None => request.fail("PipeWire is not connected"),
        }
    });

    let mut backoff = BACKOFF_MIN;
    let mut next_try = Instant::now();
    let mut warned = false;
    loop {
        if conn.borrow().as_ref().is_some_and(|conn| conn.dead.get()) {
            drop(conn.borrow_mut().take());
            shared.update(|graph| {
                *graph = Graph {
                    settled: true,
                    ..Graph::default()
                }
            });
            warn!("PipeWire connection lost; reconnecting");
            next_try = Instant::now() + backoff;
        }
        if conn.borrow().is_none() && Instant::now() >= next_try {
            match Conn::connect(&context, &shared) {
                Ok(connected) => *conn.borrow_mut() = Some(connected),
                Err(error) => {
                    shared.update(|graph| graph.settled = true);
                    if !warned {
                        warn!("connect to PipeWire: {error:#}; retrying");
                        warned = true;
                    }
                    next_try = Instant::now() + backoff;
                }
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
        if shared.lock().connected {
            backoff = BACKOFF_MIN;
            warned = false;
        }
        mainloop
            .loop_()
            .iterate(pw::loop_::Timeout::Finite(Duration::from_millis(100)));
    }
}

/// One server connection. Field order is drop order: proxies and listeners
/// go before the registry and core they belong to.
struct Conn {
    bound: Rc<RefCell<Bound>>,
    syncs: Rc<RefCell<Writes>>,
    _core_listener: pw::core::Listener,
    _registry_listener: pw::registry::Listener,
    registry: pw::registry::RegistryRc,
    core: pw::core::CoreRc,
    shared: Arc<Shared>,
    dead: Rc<Cell<bool>>,
}

/// Proxies this connection holds (listener before its proxy: drop order).
#[derive(Default)]
struct Bound {
    nodes: HashMap<u32, (NodeListener, PwNode)>,
    metadata: Option<(u32, MetadataListener, Metadata)>,
    links: HashMap<u64, (ProxyListener, LinkListener, PwLink)>,
}

impl Conn {
    fn connect(context: &pw::context::ContextRc, shared: &Arc<Shared>) -> Result<Self> {
        let core = context.connect_rc(None)?;
        let registry = core.get_registry_rc()?;
        let bound: Rc<RefCell<Bound>> = Rc::default();
        let dead = Rc::new(Cell::new(false));

        let registry_listener = {
            let (weak, on_global, on_remove) = (registry.downgrade(), bound.clone(), bound.clone());
            let (shared, removed) = (shared.clone(), shared.clone());
            registry
                .add_listener_local()
                .global(move |global| {
                    let Some(props) = global.props else {
                        return;
                    };
                    let id = global.id;
                    match global.type_ {
                        ObjectType::Node => {
                            shared.update(|graph| graph.merge_node(id, dict(props)));
                            let Some(node) = weak
                                .upgrade()
                                .and_then(|registry| registry.bind::<PwNode, _>(global).ok())
                            else {
                                return;
                            };
                            let rates = shared.clone();
                            let shared = shared.clone();
                            let listener = node
                                .add_listener_local()
                                .info(move |info| {
                                    shared.update(|graph| {
                                        if let Some(props) = info.props() {
                                            graph.merge_node(id, dict(props));
                                        }
                                        if let Some(node) = graph.nodes.get_mut(&id) {
                                            node.running = matches!(
                                                info.state(),
                                                pw::node::NodeState::Running
                                            );
                                        }
                                    });
                                })
                                .param(move |_, kind, _, _, pod| {
                                    rates.update(|graph| graph.capture_param(id, kind, pod));
                                })
                                .register();
                            if props.get("media.class") == Some("Audio/Source")
                                && props
                                    .get("object.path")
                                    .is_some_and(|p| p.starts_with("alsa:"))
                            {
                                node.subscribe_params(&[ParamType::Format, ParamType::Props]);
                            }
                            on_global.borrow_mut().nodes.insert(id, (listener, node));
                        }
                        ObjectType::Port => {
                            let (Some(node), Some(name), Some(direction)) = (
                                props.get("node.id").and_then(|v| v.parse().ok()),
                                props.get("port.name"),
                                match props.get("port.direction") {
                                    Some("in") => Some(Direction::In),
                                    Some("out") => Some(Direction::Out),
                                    _ => None,
                                },
                            ) else {
                                return;
                            };
                            let port = Port {
                                node,
                                name: name.to_string(),
                                direction,
                                channel: props.get("audio.channel").unwrap_or_default().to_string(),
                            };
                            shared.update(|graph| {
                                graph.ports.insert(id, port);
                            });
                        }
                        ObjectType::Link => {
                            let port = |key| props.get(key).and_then(|v| v.parse().ok());
                            if let (Some(output), Some(input)) =
                                (port("link.output.port"), port("link.input.port"))
                            {
                                shared.update(|graph| {
                                    graph.merge_link(id, (output, input), dict(props))
                                });
                            }
                        }
                        ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
                            let Some(metadata) = weak
                                .upgrade()
                                .and_then(|registry| registry.bind::<Metadata, _>(global).ok())
                            else {
                                return;
                            };
                            let shared = shared.clone();
                            let listener = metadata
                                .add_listener_local()
                                .property(move |subject, key, _type, value| {
                                    if subject != 0 {
                                        return 0;
                                    }
                                    let name = || value.and_then(parse_default_name);
                                    match key {
                                        // Clears every property.
                                        None => shared.update(|graph| {
                                            graph.default_sink = None;
                                            graph.configured_sink = None;
                                        }),
                                        Some("default.audio.sink") => {
                                            shared.update(|graph| graph.default_sink = name())
                                        }
                                        Some(CONFIGURED_SINK) => {
                                            shared.update(|graph| graph.configured_sink = name())
                                        }
                                        Some(_) => {}
                                    }
                                    0
                                })
                                .register();
                            on_global.borrow_mut().metadata = Some((id, listener, metadata));
                        }
                        _ => {}
                    }
                })
                .global_remove(move |id| {
                    removed.update(|graph| {
                        graph.nodes.remove(&id);
                        graph.ports.remove(&id);
                        graph.links.remove(&id);
                    });
                    let mut bound = on_remove.borrow_mut();
                    bound.nodes.remove(&id);
                    if bound
                        .metadata
                        .as_ref()
                        .is_some_and(|(meta, ..)| *meta == id)
                    {
                        bound.metadata = None;
                        removed.update(|graph| {
                            graph.default_sink = None;
                            graph.configured_sink = None;
                        });
                    }
                })
                .register()
        };

        // Two round trips: the first returns every global, the second the
        // info of the nodes bound while handling them.
        // Compared by sequence number: PipeWire 0.3.x reports `done` without
        // the async bit that `sync` returns, newer versions keep it.
        let pending = Rc::new(Cell::new(Some(core.sync(0)?.seq())));
        let rounds = Rc::new(Cell::new(0));
        let syncs: Rc<RefCell<Writes>> = Rc::default();
        let core_listener = {
            let (weak, shared, dead) = (core.downgrade(), shared.clone(), dead.clone());
            let (syncs, refused) = (syncs.clone(), syncs.clone());
            core.add_listener_local()
                .done(move |id, seq| {
                    if id != pw::core::PW_ID_CORE
                        || sync_done(&mut syncs.borrow_mut(), seq.seq())
                        || pending.get() != Some(seq.seq())
                    {
                        return;
                    }
                    rounds.set(rounds.get() + 1);
                    if rounds.get() == 1 {
                        pending.set(
                            weak.upgrade()
                                .and_then(|core| core.sync(0).ok())
                                .map(|seq| seq.seq()),
                        );
                    } else {
                        pending.set(None);
                        shared.update(|graph| {
                            graph.connected = true;
                            graph.settled = true;
                        });
                        info!("PipeWire engine connected");
                    }
                })
                .error(move |id, _seq, res, message| {
                    // Errors of other objects reach their proxy's listener;
                    // only a broken connection is fatal. One for a proxy a
                    // write waits on is that write's answer.
                    if connection_lost(id, res) {
                        warn!("PipeWire: {message} ({res})");
                        dead.set(true);
                    } else if !write_failed(
                        &mut refused.borrow_mut(),
                        id,
                        &format!("{message} ({res})"),
                    ) {
                        debug!("PipeWire: object {id}: {message} ({res})");
                    }
                })
                .register()
        };

        Ok(Self {
            bound,
            syncs,
            _core_listener: core_listener,
            _registry_listener: registry_listener,
            registry,
            core,
            shared: shared.clone(),
            dead,
        })
    }

    fn handle(&self, request: Request) {
        match request {
            Request::Link {
                token,
                output,
                input,
                reply,
            } => self.link(token, output, input, reply),
            Request::Unlink(token) => {
                self.bound.borrow_mut().links.remove(&token);
            }
            Request::Destroy(id, reply) => {
                let result = self.registry.destroy_global(id).into_result();
                let _ = reply.send(result.map(|_| 0).map_err(|e| format!("destroy {id}: {e}")));
            }
            Request::SetDefaultSink(name, reply) => match &self.bound.borrow().metadata {
                Some((_, _, metadata)) => {
                    let value = name.as_deref().map(format_default_name);
                    let kind = value.as_ref().map(|_| "Spa:String:JSON");
                    metadata.set_property(0, CONFIGURED_SINK, kind, value.as_deref());
                    // What the server will echo: reads that follow see it.
                    self.shared.update(|graph| graph.configured_sink = name);
                    self.reply_after_sync(metadata.upcast_ref().id(), reply);
                }
                None => {
                    let _ = reply.send(Err(
                        "no default metadata (is WirePlumber running?)".to_string()
                    ));
                }
            },
            Request::SetTarget(stream, target, reply) => match &self.bound.borrow().metadata {
                Some((_, _, metadata)) => {
                    let id = target
                        .as_deref()
                        .and_then(|name| self.shared.lock().node_id(name));
                    for (key, kind, value) in target_properties(target.as_deref(), id) {
                        metadata.set_property(stream, key, kind, value.as_deref());
                    }
                    self.reply_after_sync(metadata.upcast_ref().id(), reply);
                }
                None => {
                    let _ = reply.send(Err(
                        "no default metadata (is WirePlumber running?)".to_string()
                    ));
                }
            },
            Request::SetProps(node, pod, reply) => {
                match (self.bound.borrow().nodes.get(&node), Pod::from_bytes(&pod)) {
                    (Some((_, proxy)), Some(pod)) => {
                        proxy.set_param(spa::param::ParamType::Props, 0, pod);
                        self.reply_after_sync(proxy.upcast_ref().id(), reply);
                    }
                    (None, _) => {
                        let _ = reply.send(Err(format!("PipeWire node {node} is gone")));
                    }
                    (_, None) => {
                        let _ = reply.send(Err("invalid Props pod".to_string()));
                    }
                }
            }
            Request::Suspend(node, serial, pod, reply) => {
                let bound = self.bound.borrow();
                let Some((_, proxy)) = bound
                    .nodes
                    .get(&node)
                    .filter(|_| self.shared.lock().node_instance(node, &serial).is_some())
                else {
                    let _ = reply.send(Err(format!("PipeWire node {node} is gone")));
                    return;
                };
                if let Some(bytes) = pod {
                    let Some(props) = Pod::from_bytes(&bytes) else {
                        let _ = reply.send(Err("invalid rate Props pod".to_string()));
                        return;
                    };
                    proxy.set_param(ParamType::Props, 0, props);
                }
                proxy.send_command(&spa::node::command::NodeCommand::new(
                    spa::node::command::NodeCommandId::SUSPEND,
                ));
                self.reply_after_sync(proxy.upcast_ref().id(), reply);
            }
        }
    }

    /// Answer a write just made on `proxy` once the server handled it: at the
    /// done of a sync issued after it (the server handles requests in order;
    /// a caller that exits next, at shutdown, does not lose it either), or
    /// with the error the server sends that proxy before.
    fn reply_after_sync(&self, proxy: u32, reply: Reply) {
        match self.core.sync(0) {
            Ok(seq) => {
                self.syncs.borrow_mut().insert(seq.seq(), (proxy, reply));
            }
            Err(e) => {
                let _ = reply.send(Err(format!("sync after a write: {e}")));
            }
        }
    }

    fn link(&self, token: u64, output: (u32, u32), input: (u32, u32), reply: Reply) {
        // No `object.linger`: the link dies with its proxy (see the module doc).
        let props = properties! {
            "link.output.node" => output.0.to_string(),
            "link.output.port" => output.1.to_string(),
            "link.input.node" => input.0.to_string(),
            "link.input.port" => input.1.to_string(),
            "object.linger" => "false",
        };
        let link: PwLink = match self.core.create_object("link-factory", &props) {
            Ok(link) => link,
            Err(error) => {
                let _ = reply.send(Err(format!("create link: {error}")));
                return;
            }
        };
        let reply = Rc::new(Cell::new(Some(reply)));
        let on_error = reply.clone();
        let proxy_listener = link
            .upcast_ref()
            .add_listener_local()
            .bound(move |id| {
                if let Some(reply) = reply.take() {
                    let _ = reply.send(Ok(id));
                }
            })
            .error(move |_seq, res, message| match on_error.take() {
                Some(reply) => {
                    let _ = reply.send(Err(format!("create link: {message} ({res})")));
                }
                None => warn!("hako link: {message} ({res})"),
            })
            .register();
        let shared = self.shared.clone();
        let info_listener = link
            .add_listener_local()
            .info(move |info| {
                let props = info.props().map(dict).unwrap_or_default();
                if props.get("link.async").is_some_and(|value| value == "true") {
                    warn!(
                        "hako link {} is async (adds a quantum of latency)",
                        info.id()
                    );
                }
                let ports = (info.output_port_id(), info.input_port_id());
                shared.update(|graph| graph.merge_link(info.id(), ports, props));
            })
            .register();
        self.bound
            .borrow_mut()
            .links
            .insert(token, (proxy_listener, info_listener, link));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_sink_json_round_trips() {
        assert_eq!(
            parse_default_name(r#"{ "name": "alsa_output.x" }"#).as_deref(),
            Some("alsa_output.x")
        );
        let odd = "a \"quoted\" \\ name";
        assert_eq!(
            parse_default_name(&format_default_name(odd)).as_deref(),
            Some(odd)
        );
        assert_eq!(format_default_name("Hako_Game"), r#"{"name":"Hako_Game"}"#);
        assert_eq!(parse_default_name(r#"{ "name": "" }"#), None);
        assert_eq!(parse_default_name("not json"), None);
        assert_eq!(parse_default_name(r#"{ "other": 1 }"#), None);
    }

    #[test]
    fn default_sink_reply_waits_for_its_sync() {
        let mut syncs = HashMap::new();
        let (reply, answer) = mpsc::channel();
        syncs.insert(7, (3, reply));
        assert!(!sync_done(&mut syncs, 6), "another round trip's done");
        assert!(answer.try_recv().is_err());
        assert!(sync_done(&mut syncs, 7));
        assert_eq!(answer.try_recv(), Ok(Ok(0)));
        assert!(syncs.is_empty());
    }

    /// A server error for the written proxy, ahead of the sync's done, is
    /// the write's answer; other proxies' writes still wait.
    #[test]
    fn a_refused_write_fails_its_reply() {
        let mut syncs = HashMap::new();
        let (refused, refused_answer) = mpsc::channel();
        let (other, other_answer) = mpsc::channel();
        syncs.insert(7, (3, refused));
        syncs.insert(8, (4, other));
        assert!(!write_failed(&mut syncs, 5, "no"), "nothing waits on it");
        assert!(write_failed(&mut syncs, 3, "not permitted (-1)"));
        assert_eq!(
            refused_answer.try_recv(),
            Ok(Err("not permitted (-1)".to_string()))
        );
        assert!(!sync_done(&mut syncs, 7), "answered already");
        assert!(other_answer.try_recv().is_err());
        assert!(sync_done(&mut syncs, 8));
        assert_eq!(other_answer.try_recv(), Ok(Ok(0)));
    }

    fn port(node: u32, name: &str, direction: Direction) -> Port {
        Port {
            node,
            name: name.into(),
            direction,
            channel: String::new(),
        }
    }

    #[test]
    fn graph_resolves_names_and_links() {
        let mut graph = Graph::default();
        for (id, name) in [(10, "line"), (20, "Hako_AUX_DSP")] {
            graph.merge_node(
                id,
                HashMap::from([("node.name".to_string(), name.to_string())]),
            );
        }
        graph
            .ports
            .insert(11, port(10, "capture_FL", Direction::Out));
        graph
            .ports
            .insert(12, port(10, "capture_FR", Direction::Out));
        graph
            .ports
            .insert(21, port(20, "playback_FL", Direction::In));
        graph.merge_link(30, (11, 21), HashMap::new());
        // A link to a port whose node is unknown is not listed.
        graph.merge_link(31, (12, 99), HashMap::new());

        assert_eq!(graph.node_id("Hako_AUX_DSP"), Some(20));
        assert_eq!(
            graph.port("line", "capture_FR", Direction::Out),
            Some((10, 12))
        );
        assert_eq!(graph.port("line", "capture_FR", Direction::In), None);
        assert!(graph.has_ports("line", Direction::Out, &["capture_FL", "capture_FR"]));
        assert!(!graph.has_ports("line", Direction::Out, &["capture_MONO"]));
        assert_eq!(
            graph.port_names(Direction::Out),
            [("line", "capture_FL"), ("line", "capture_FR")]
        );
        assert_eq!(
            graph.link_names(),
            HashSet::from([("line:capture_FL".into(), "Hako_AUX_DSP:playback_FL".into())])
        );
        assert_eq!(graph.links_between(11, 21), [30]);

        // Info props merge into a link's global props.
        graph.merge_link(
            30,
            (11, 21),
            HashMap::from([("link.async".into(), "false".into())]),
        );
        assert_eq!(graph.links[&30].props["link.async"], "false");
    }

    /// Kills and restarts a private server (its own `core.name`), never the
    /// session's. The engine is per process, so this needs its own run.
    #[test]
    #[ignore = "spawns a private PipeWire server; run alone with --exact"]
    fn live_engine_reconnects() {
        use std::process::{Command, Stdio};
        assert!(ENGINE.get().is_none(), "run this test alone");
        let name = format!("hako-test-pw-{}", std::process::id());
        let conf = std::env::temp_dir().join(format!("{name}.conf"));
        std::fs::write(
            &conf,
            format!(
                "context.properties = {{ core.daemon = true core.name = {name} support.dbus = false }}\n\
                 context.spa-libs = {{ support.* = support/libspa-support }}\n\
                 context.modules = [ {{ name = libpipewire-module-protocol-native }} {{ name = libpipewire-module-access }} ]\n"
            ),
        )
        .unwrap();
        let socket =
            std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join(&name);
        let spawn = || {
            let child = Command::new("pipewire")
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
            child
        };
        let stop = |mut child: std::process::Child| {
            let _ = child.kill();
            let _ = child.wait();
        };

        let server = spawn();
        std::env::set_var("PIPEWIRE_REMOTE", &name);
        let engine = engine().expect("connect to the private server");
        let connected = |want: bool| {
            engine
                .wait_for(Duration::from_secs(10), |graph| Ok(graph.connected == want))
                .unwrap()
        };
        assert!(connected(true));
        stop(server);
        assert!(connected(false), "server death not noticed");
        assert!(
            engine.destroy(u32::MAX).is_err(),
            "requests fail while down"
        );
        let server = spawn();
        let back = connected(true);
        stop(server);
        let _ = std::fs::remove_file(&conf);
        for suffix in ["", ".lock", "-manager", "-manager.lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", socket.display()));
        }
        assert!(back, "no reconnect after the server came back");
    }

    #[test]
    fn a_stream_target_is_written_for_old_and_new_wireplumber() {
        assert_eq!(
            target_properties(Some("hako_game"), Some(42)),
            [
                (TARGET, None, Some("hako_game".into())),
                (TARGET_NODE, Some("Spa:Id"), Some("42".into())),
            ]
        );
        // Handing back clears both keys.
        assert_eq!(
            target_properties(None, Some(42)),
            [(TARGET, None, None), (TARGET_NODE, Some("Spa:Id"), None)]
        );
    }

    #[test]
    fn only_a_broken_pipe_on_the_core_is_fatal() {
        assert!(connection_lost(pw::core::PW_ID_CORE, -EPIPE));
        // "unknown resource" (ENOENT) on the core, or any error of another object.
        assert!(!connection_lost(pw::core::PW_ID_CORE, -2));
        assert!(!connection_lost(7, -EPIPE));
    }

    #[test]
    fn requested_capture_rate_keeps_automatic_distinct_from_missing() {
        for rate in [0, 44_100, 48_000] {
            let bytes = alsa_int_pod("audio.rate", rate).unwrap();
            let pod = Pod::from_bytes(&bytes).unwrap();
            assert_eq!(requested(pod, c"audio.rate"), Some(rate));
        }
        let bytes = headroom_pod(256).unwrap();
        let pod = Pod::from_bytes(&bytes).unwrap();
        assert_eq!(requested(pod, c"audio.rate"), None);
        assert_eq!(requested(pod, c"api.alsa.headroom"), Some(256));
    }

    #[test]
    fn props_pods_serialize() {
        use spa::pod::deserialize::PodDeserializer;
        let props = |pod: &[u8]| -> Vec<(u32, Value)> {
            let (_, value) = PodDeserializer::deserialize_any_from(pod).unwrap();
            let Value::Object(object) = value else {
                panic!("not an object: {value:?}")
            };
            assert_eq!(object.type_, spa::sys::SPA_TYPE_OBJECT_Props);
            assert_eq!(object.id, spa::sys::SPA_PARAM_Props);
            object
                .properties
                .into_iter()
                .map(|p| (p.key, p.value))
                .collect()
        };
        let volumes = |v: f32| Value::ValueArray(ValueArray::Float(vec![v; 2]));
        assert_eq!(
            props(&volume_pod(0.125, 2).unwrap()),
            [(spa::sys::SPA_PROP_channelVolumes, volumes(0.125))]
        );
        assert_eq!(
            props(&fader_pod(0.5, true, 2).unwrap()),
            [
                (spa::sys::SPA_PROP_channelVolumes, volumes(0.5)),
                (spa::sys::SPA_PROP_mute, Value::Bool(true)),
            ]
        );
        let params = [("fx0:Ratio".to_string(), 4.0), ("mix_l:Gain 1".into(), 0.5)];
        assert_eq!(
            props(&params_pod(&params).unwrap()),
            [(
                spa::sys::SPA_PROP_params,
                Value::Struct(vec![
                    Value::String("fx0:Ratio".into()),
                    Value::Float(4.0),
                    Value::String("mix_l:Gain 1".into()),
                    Value::Float(0.5),
                ])
            )]
        );
        assert_eq!(
            props(&headroom_pod(256).unwrap()),
            [(
                spa::sys::SPA_PROP_params,
                Value::Struct(vec![
                    Value::String("api.alsa.headroom".into()),
                    Value::Int(256),
                ])
            )]
        );
    }
}
