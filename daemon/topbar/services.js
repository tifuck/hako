import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

const TEXT_DECODER = new TextDecoder();
const EXTENSION_DIR = Gio.File.new_for_uri(import.meta.url.split('?')[0]).get_parent();

export const SYSTEM_INTERVAL_SECONDS = 2;
// 5 minutes of 2 s samples for the sheet's sparklines.
export const HISTORY_SAMPLES = 150;
const NVIDIA_SMI = '/usr/bin/nvidia-smi';
const NVIDIA_RESTART_SECONDS = 10;
const PCI_VENDOR_NVIDIA = '0x10de';

// Providers with a plan are checked every 5 minutes. Hidden ones (no plan or
// no login) are checked again when their CLI's login file changes, after a
// day at the latest, or on Refresh, so no request goes out without a login.
const USAGE_INTERVAL_SECONDS = 300;
const USAGE_INACTIVE_INTERVAL_SECONDS = 24 * 3600;
// A login writes its file in a burst: check once it has been quiet this long,
// and at most once a minute per provider however often the file changes.
const LOGIN_SETTLE_SECONDS = 3;
const LOGIN_MIN_GAP_SECONDS = 60;
const USAGE_HELPER_TIMEOUT_SECONDS = 40;
const USAGE_HELPER = EXTENSION_DIR.get_child('fetch-ai-usage.sh').get_path();
// login: the CLI's login file under ~, watched while the provider is hidden.
export const AI_PROVIDERS = [
    {id: 'claude', label: 'Claude', percentKey: 'weekly_percent', login: '.claude/.credentials.json'},
    {id: 'grok', label: 'Grok', percentKey: 'weekly_percent', login: '.grok/auth.json'},
    {id: 'chatgpt', label: 'ChatGPT', percentKey: 'display_percent', login: '.codex/auth.json'},
];
const HIDING_REASONS = new Set(
    ['no_subscription', 'not_configured', 'credentials_invalid', 'auth_required']);

class Emitter {
    constructor() {
        this._listeners = new Set();
    }

    connect(listener) {
        this._listeners.add(listener);
        return () => this._listeners.delete(listener);
    }

    emit(...args) {
        for (const listener of this._listeners) {
            try {
                listener(...args);
            } catch (error) {
                console.error('[hako topbar]', error);
            }
        }
    }

    disconnectAll() {
        this._listeners.clear();
    }
}

function readText(path) {
    const [ok, contents] = GLib.file_get_contents(path);
    if (!ok)
        throw new Error(`Unable to read ${path}`);
    return TEXT_DECODER.decode(contents);
}

function tryReadText(path) {
    try {
        return readText(path).trim();
    } catch {
        return null;
    }
}

function readJson(path, fallback) {
    try {
        const parsed = JSON.parse(readText(path));
        return parsed && typeof parsed === 'object' ? parsed : fallback;
    } catch {
        return fallback;
    }
}

// Written by hakod next to this file: the capsule's options, layout and theme.
export function readSettings() {
    const settings = readJson(EXTENSION_DIR.get_child('settings.json').get_path(), {});
    const flag = (value, fallback) => typeof value === 'boolean' ? value : fallback;
    const percent = (value, fallback) =>
        Number.isInteger(value) && value >= 1 && value <= 100 ? value : fallback;
    const warnAt = Math.min(99, percent(settings.warn_at, 80));
    const critAt = Math.max(warnAt + 1, percent(settings.crit_at, 95));
    const alertRules = {};
    for (const key of ['cpu', 'memory', 'gpu', 'disk', ...AI_PROVIDERS.map(p => p.id)]) {
        const rule = settings.alert_rules?.[key];
        if (!rule || typeof rule !== 'object')
            continue;
        const warn = Math.min(99, percent(rule.warn_at, warnAt));
        alertRules[key] = {
            enabled: flag(rule.enabled, true),
            warn_at: warn,
            crit_at: Math.max(warn + 1, percent(rule.crit_at, critAt)),
        };
    }
    const layout = typeof settings.layout === 'string' ? settings.layout : '';
    return {
        cpu: flag(settings.cpu, true),
        memory: flag(settings.memory, true),
        gpu: flag(settings.gpu, true),
        disk: flag(settings.disk, false),
        network: flag(settings.network, false),
        details: flag(settings.details, true),
        ai_plans: flag(settings.ai_plans, false),
        claude: flag(settings.claude, true),
        grok: flag(settings.grok, true),
        chatgpt: flag(settings.chatgpt, true),
        alerts: flag(settings.alerts, true),
        warn_at: warnAt,
        crit_at: critAt,
        alert_rules: alertRules,
        layout,
        sheet: typeof settings.sheet === 'string' ? settings.sheet : layout,
        clock: ['left', 'center', 'right'].includes(settings.clock) ? settings.clock : 'auto',
        chart: ['line', 'area'].includes(settings.chart) ? settings.chart : 'auto',
        colors: Object.fromEntries(Object.entries(settings.colors ?? {}).filter(
            ([, hex]) => typeof hex === 'string' && /^#[0-9a-f]{6}$/i.test(hex))),
    };
}

export function clampPercent(value) {
    if (value === null || value === undefined || value === '')
        return null;
    const number = Number(value);
    return Number.isFinite(number) ? Math.min(100, Math.max(0, number)) : null;
}

export class RingBuffer {
    constructor(capacity) {
        this._values = new Array(capacity);
        this._capacity = capacity;
        this._start = 0;
        this.size = 0;
    }

    push(value) {
        if (!Number.isFinite(value))
            return;
        if (this.size < this._capacity) {
            this._values[(this._start + this.size) % this._capacity] = value;
            this.size += 1;
        } else {
            this._values[this._start] = value;
            this._start = (this._start + 1) % this._capacity;
        }
    }

    last() {
        return this.size === 0
            ? null
            : this._values[(this._start + this.size - 1) % this._capacity];
    }

    values() {
        const out = new Array(this.size);
        for (let i = 0; i < this.size; i++)
            out[i] = this._values[(this._start + i) % this._capacity];
        return out;
    }
}

// ---------------------------------------------------------------- system

function readCpu() {
    const line = readText('/proc/stat').split('\n').find(l => l.startsWith('cpu '));
    const values = (line ?? '').trim().split(/\s+/).slice(1, 9).map(Number);
    if (values.length !== 8 || values.some(v => !Number.isFinite(v)))
        throw new Error('The aggregate CPU line in /proc/stat is invalid');
    return {idle: values[3] + values[4], total: values.reduce((a, b) => a + b, 0)};
}

function readMemory() {
    const info = readText('/proc/meminfo');
    const total = Number(info.match(/^MemTotal:\s+(\d+) kB$/m)?.[1]);
    const available = Number(info.match(/^MemAvailable:\s+(\d+) kB$/m)?.[1]);
    if (!(total > 0) || !Number.isFinite(available))
        throw new Error('Required values are missing from /proc/meminfo');
    const used = (total - available) * 1024;
    return {usedBytes: used, totalBytes: total * 1024, percent: used / (total * 1024) * 100};
}

function readNetwork() {
    const interfaces = new Map();
    for (const line of readText('/proc/net/dev').split('\n').slice(2)) {
        const separator = line.indexOf(':');
        if (separator < 0)
            continue;
        const name = line.slice(0, separator).trim();
        if (!name || name === 'lo')
            continue;
        const fields = line.slice(separator + 1).trim().split(/\s+/).map(Number);
        if (fields.length < 16 || fields.some(v => !Number.isFinite(v)))
            continue;
        interfaces.set(name, {received: fields[0], transmitted: fields[8]});
    }
    return {interfaces, at: GLib.get_monotonic_time() / 1e6};
}

function readDisk() {
    const info = Gio.File.new_for_path('/').query_filesystem_info(
        'filesystem::size,filesystem::free', null);
    const total = info.get_attribute_uint64('filesystem::size');
    const free = info.get_attribute_uint64('filesystem::free');
    return {usedBytes: total - free, totalBytes: total, percent: total > 0 ? (total - free) / total * 100 : 0};
}

function readSysfsGpu(devicePath) {
    const percent = clampPercent(tryReadText(`${devicePath}/gpu_busy_percent`));
    if (percent === null)
        return null;
    const used = Number(tryReadText(`${devicePath}/mem_info_vram_used`) || NaN);
    const total = Number(tryReadText(`${devicePath}/mem_info_vram_total`) || NaN);
    const vendor = tryReadText(`${devicePath}/vendor`);
    const names = {'0x1002': 'AMD GPU', '0x8086': 'Intel GPU', [PCI_VENDOR_NVIDIA]: 'NVIDIA GPU'};
    return {
        percent,
        name: tryReadText(`${devicePath}/label`) || names[vendor] || 'GPU',
        memoryUsedBytes: Number.isFinite(used) ? used : null,
        memoryTotalBytes: Number.isFinite(total) ? total : null,
    };
}

function findSysfsGpu() {
    let best = null;
    let enumerator;
    try {
        enumerator = Gio.File.new_for_path('/sys/class/drm').enumerate_children(
            'standard::name', Gio.FileQueryInfoFlags.NONE, null);
    } catch {
        return null;
    }
    for (let info; (info = enumerator.next_file(null));) {
        if (!/^card\d+$/.test(info.get_name()))
            continue;
        const devicePath = `/sys/class/drm/${info.get_name()}/device`;
        const sample = readSysfsGpu(devicePath);
        const score = sample?.memoryTotalBytes ?? 0;
        if (sample && (!best || score > best.score))
            best = {devicePath, score};
    }
    return best?.devicePath ?? null;
}

export function parseNvidiaLine(line) {
    const parts = String(line ?? '').split(',').map(part => part.trim());
    const percent = Number(parts[0]);
    if (parts.length < 4 || parts[0] === '' || !Number.isFinite(percent))
        return null;
    const used = Number(parts[1]);
    const total = Number(parts[2]);
    return {
        percent: Math.min(100, Math.max(0, percent)),
        name: parts.slice(3).join(', ').replace(/^NVIDIA\s+/i, '') || 'NVIDIA GPU',
        memoryUsedBytes: Number.isFinite(used) ? used * 1024 ** 2 : null,
        memoryTotalBytes: Number.isFinite(total) ? total * 1024 ** 2 : null,
    };
}

// One long-lived nvidia-smi streams a line per interval instead of a spawn
// per tick. It restarts after a pause if it exits.
class NvidiaStream {
    constructor(onSample) {
        this._onSample = onSample;
        this._process = null;
        this._cancellable = null;
        this._restartId = 0;
        this._start();
    }

    _start() {
        this._restartId = 0;
        this._cancellable = new Gio.Cancellable();
        try {
            this._process = Gio.Subprocess.new([
                NVIDIA_SMI,
                '--id=0',
                '--query-gpu=utilization.gpu,memory.used,memory.total,name',
                '--format=csv,noheader,nounits',
                `-lms=${SYSTEM_INTERVAL_SECONDS * 1000}`,
            ], Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
        } catch (error) {
            console.error(`[hako topbar] nvidia-smi: ${error.message}`);
            this._scheduleRestart();
            return;
        }
        const stream = new Gio.DataInputStream({
            base_stream: this._process.get_stdout_pipe(),
            close_base_stream: true,
        });
        this._read(stream, this._cancellable);
    }

    _read(stream, cancellable) {
        stream.read_line_async(GLib.PRIORITY_DEFAULT, cancellable, (source, result) => {
            let line = null;
            try {
                [line] = source.read_line_finish_utf8(result);
            } catch (error) {
                if (!error.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED))
                    console.error(`[hako topbar] nvidia-smi: ${error.message}`);
                return;
            }
            if (line === null) {
                this._onSample(null);
                this._scheduleRestart();
                return;
            }
            const sample = parseNvidiaLine(line);
            if (sample)
                this._onSample(sample);
            this._read(stream, cancellable);
        });
    }

    _scheduleRestart() {
        if (this._restartId || this._cancellable?.is_cancelled())
            return;
        this._restartId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT,
            NVIDIA_RESTART_SECONDS, () => {
                this._start();
                return GLib.SOURCE_REMOVE;
            });
    }

    destroy() {
        this._cancellable?.cancel();
        if (this._restartId)
            GLib.Source.remove(this._restartId);
        this._restartId = 0;
        this._process?.force_exit();
        this._process = null;
    }
}

export class SystemSampler extends Emitter {
    constructor() {
        super();
        this.state = {cpu: null, memory: null, gpu: null, network: null, disk: null};
        this.history = {
            cpu: new RingBuffer(HISTORY_SAMPLES),
            memory: new RingBuffer(HISTORY_SAMPLES),
            gpu: new RingBuffer(HISTORY_SAMPLES),
            down: new RingBuffer(HISTORY_SAMPLES),
            up: new RingBuffer(HISTORY_SAMPLES),
        };
        this._previousCpu = null;
        this._previousNetwork = null;
        this._gpuStream = null;
        this._gpuDevice = null;
        if (GLib.file_test(NVIDIA_SMI, GLib.FileTest.IS_EXECUTABLE)) {
            this.gpuAvailable = true;
            this._gpuStream = new NvidiaStream(sample => {
                this.state.gpu = sample;
            });
        } else {
            this._gpuDevice = findSysfsGpu();
            this.gpuAvailable = this._gpuDevice !== null;
        }
        this._tick();
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT,
            SYSTEM_INTERVAL_SECONDS, () => {
                this._tick();
                return GLib.SOURCE_CONTINUE;
            });
    }

    _tick() {
        try {
            const cpu = readCpu();
            if (this._previousCpu) {
                const total = cpu.total - this._previousCpu.total;
                const idle = cpu.idle - this._previousCpu.idle;
                if (total > 0)
                    this.state.cpu = Math.min(100, Math.max(0, (total - idle) / total * 100));
            }
            this._previousCpu = cpu;

            this.state.memory = readMemory();

            const network = readNetwork();
            const previous = this._previousNetwork;
            const elapsed = previous ? network.at - previous.at : 0;
            if (elapsed > 0) {
                let received = 0;
                let transmitted = 0;
                for (const [name, current] of network.interfaces) {
                    const before = previous.interfaces.get(name);
                    if (!before)
                        continue;
                    received += Math.max(0, current.received - before.received);
                    transmitted += Math.max(0, current.transmitted - before.transmitted);
                }
                this.state.network = {down: received / elapsed, up: transmitted / elapsed};
            }
            this._previousNetwork = network;

            this.state.disk = readDisk();
            if (this._gpuDevice)
                this.state.gpu = readSysfsGpu(this._gpuDevice);

            // One sample per tick keeps the history on a uniform time base.
            this.history.cpu.push(this.state.cpu);
            this.history.memory.push(this.state.memory.percent);
            this.history.gpu.push(this.state.gpu?.percent);
            this.history.down.push(this.state.network?.down);
            this.history.up.push(this.state.network?.up);
        } catch (error) {
            console.error(`[hako topbar] system: ${error.message}`);
        }
        this.emit(this.state);
    }

    destroy() {
        if (this._timerId)
            GLib.Source.remove(this._timerId);
        this._timerId = 0;
        this._gpuStream?.destroy();
        this._gpuStream = null;
        this.disconnectAll();
    }
}

// ---------------------------------------------------------------- AI usage

function nowSeconds() {
    return GLib.get_real_time() / 1e6;
}

function loginFile(provider) {
    return Gio.File.new_for_path(GLib.build_filenamev([GLib.get_home_dir(), provider.login]));
}

function hidesProvider(payload) {
    return payload?.status === 'unavailable' && HIDING_REASONS.has(payload.reason);
}

function isValidPayload(provider, payload) {
    const value = payload?.[provider.percentKey];
    if (payload?.status !== 'ok' || payload.available !== true ||
        typeof value !== 'number' || !Number.isFinite(value))
        return false;
    return value >= 0 && value <= 100;
}

// Each provider resolves to {payload, stale, failed, visible}. A temporary
// failure keeps the last good payload (stale); a missing plan or login hides
// the provider until a check finds one (see USAGE_INACTIVE_INTERVAL_SECONDS).
export class UsageService extends Emitter {
    constructor() {
        super();
        this.state = Object.fromEntries(AI_PROVIDERS.map(provider => [provider.id, {
            payload: null,
            stale: false,
            failed: false,
            visible: false,
            inactive: false,
            nextDue: 0,
            loginCheckAt: -Infinity,
        }]));
        this.checkedAt = null;
        this.loading = true;
        this._cache = {};
        this._process = null;
        this._processForced = false;
        this._queued = null;
        this._destroyed = false;
        this._timerId = 0;
        this._monitors = {};
        this._loginChanges = new Set();
        this._loginTimerId = 0;
        this.refresh(true);
    }

    // forceAll (Refresh): every provider, hidden ones included. Otherwise
    // only the due ones. A call while a check runs is queued behind it,
    // unless a forced one already covers it.
    refresh(forceAll = false) {
        if (this._destroyed)
            return;
        if (this._process) {
            if (!this._processForced)
                this._queued ||= forceAll;
            return;
        }
        const now = nowSeconds();
        const due = AI_PROVIDERS
            .filter(provider => forceAll || this.state[provider.id].nextDue <= now)
            .map(provider => provider.id);
        if (due.length === 0) {
            this._schedule();
            return;
        }

        const argv = ['/usr/bin/timeout', '--kill-after=2s',
            `${USAGE_HELPER_TIMEOUT_SECONDS}s`, '/usr/bin/bash', USAGE_HELPER];
        if (due.length < AI_PROVIDERS.length)
            argv.push('--only', due.join(','));
        try {
            this._process = Gio.Subprocess.new(argv,
                Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_SILENCE);
        } catch (error) {
            this._fail(due, error);
            return;
        }
        this._processForced = forceAll;
        this.loading = true;
        this.emit(this.state);
        this._process.communicate_utf8_async(null, null, (source, result) => {
            this._process = null;
            if (this._destroyed)
                return;
            try {
                const [, stdout] = source.communicate_utf8_finish(result);
                if (!source.get_successful())
                    throw new Error('Usage helper exited unsuccessfully');
                const data = JSON.parse(stdout);
                if (!data || typeof data !== 'object' || Array.isArray(data))
                    throw new Error('Usage helper returned an invalid document');
                for (const id of due)
                    this._resolve(id, data[id]);
                this._finish();
            } catch (error) {
                this._fail(due, error);
            }
        });
    }

    _fail(due, error) {
        console.error(`[hako topbar] usage: ${error.message}`);
        for (const id of due)
            this._resolve(id, {status: 'error', available: false, reason: 'helper_failed'});
        this._finish();
    }

    _finish() {
        this.loading = false;
        this.checkedAt = GLib.DateTime.new_now_local();
        this.emit(this.state);
        const queued = this._queued;
        this._queued = null;
        if (queued !== null)
            this.refresh(queued);
        else
            this._schedule();
    }

    // One timer for the earliest due provider. It wakes at least every
    // USAGE_INTERVAL_SECONDS because it counts awake time while nextDue is
    // wall-clock time: a day-long wait still ends on time after a suspend.
    _schedule() {
        if (this._timerId)
            GLib.Source.remove(this._timerId);
        const next = Math.min(...Object.values(this.state).map(state => state.nextDue));
        const delay = Math.min(USAGE_INTERVAL_SECONDS, Math.max(1, Math.ceil(next - nowSeconds())));
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, delay, () => {
            this._timerId = 0;
            this.refresh(false);
            return GLib.SOURCE_REMOVE;
        });
    }

    _resolve(id, incoming) {
        const provider = AI_PROVIDERS.find(p => p.id === id);
        const state = this.state[id];
        const payload = incoming && typeof incoming === 'object' && !Array.isArray(incoming)
            ? incoming
            : {status: 'error', available: false, reason: 'missing_payload'};

        if (isValidPayload(provider, payload)) {
            this._cache[id] = payload;
            Object.assign(state, {payload, stale: false, failed: false});
        } else if (payload.status === 'unavailable' || !this._cache[id]) {
            this._cache[id] = null;
            Object.assign(state, {payload, stale: false, failed: true});
        } else {
            Object.assign(state, {payload: this._cache[id], stale: true, failed: true});
        }

        // Only a confirmed missing plan or login warrants waiting a day.
        // A failed check can be invisible too, but retries at the normal rate.
        state.inactive = hidesProvider(payload);
        const hasPlan = !state.failed || state.payload.reason === 'usage_unknown';
        state.visible = !state.inactive && (state.visible || hasPlan);
        state.nextDue = nowSeconds() +
            (state.inactive ? USAGE_INACTIVE_INTERVAL_SECONDS : USAGE_INTERVAL_SECONDS);
        this._watchLogin(provider, state.inactive);
    }

    // inotify through Gio: no polling, and only for hidden providers, so a
    // CLI rewriting its tokens while in use wakes nothing. (A missing parent
    // folder is the exception: GLib looks for it every few seconds.)
    _watchLogin(provider, watch) {
        const monitor = this._monitors[provider.id];
        if (watch === Boolean(monitor))
            return;
        if (!watch) {
            monitor.cancel();
            delete this._monitors[provider.id];
            this._loginChanges.delete(provider.id);
            return;
        }
        const added = loginFile(provider).monitor_file(Gio.FileMonitorFlags.WATCH_MOVES, null);
        added.connect('changed', (_monitor, _file, _other, event) => {
            if (event !== Gio.FileMonitorEvent.CHANGED &&
                event !== Gio.FileMonitorEvent.ATTRIBUTE_CHANGED)
                this._loginChanged(provider.id);
        });
        this._monitors[provider.id] = added;
    }

    _loginChanged(id) {
        this._loginChanges.add(id);
        if (this._loginTimerId)
            GLib.Source.remove(this._loginTimerId);
        this._loginTimerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT,
            LOGIN_SETTLE_SECONDS, () => {
                this._loginTimerId = 0;
                this._loginSettled();
                return GLib.SOURCE_REMOVE;
            });
    }

    // Deletions, and GLib's CREATED when a missing parent folder appears,
    // leave no login file behind: those need no check.
    _loginSettled() {
        const now = nowSeconds();
        let changed = false;
        for (const id of this._loginChanges) {
            const state = this.state[id];
            const provider = AI_PROVIDERS.find(p => p.id === id);
            if (!state.inactive || !loginFile(provider).query_exists(null))
                continue;
            state.loginCheckAt = Math.max(now, state.loginCheckAt + LOGIN_MIN_GAP_SECONDS);
            state.nextDue = Math.min(state.nextDue, state.loginCheckAt);
            changed = true;
        }
        this._loginChanges.clear();
        if (changed)
            this.refresh(false);
    }

    destroy() {
        this._destroyed = true;
        for (const id of ['_timerId', '_loginTimerId']) {
            if (this[id])
                GLib.Source.remove(this[id]);
            this[id] = 0;
        }
        Object.values(this._monitors).forEach(monitor => monitor.cancel());
        this._monitors = {};
        this._process?.force_exit();
        this._process = null;
        this.disconnectAll();
    }
}
