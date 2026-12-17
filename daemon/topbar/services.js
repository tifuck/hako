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

const USAGE_INTERVAL_SECONDS = 300;
// Providers without a plan or login are rechecked far less often.
const USAGE_INACTIVE_INTERVAL_SECONDS = 3600;
const USAGE_HELPER_TIMEOUT_SECONDS = 40;
const USAGE_HELPER = EXTENSION_DIR.get_child('fetch-ai-usage.sh').get_path();
export const AI_PROVIDERS = [
    {id: 'claude', label: 'Claude', percentKey: 'weekly_percent', subscription: true},
    {id: 'grok', label: 'Grok', percentKey: 'weekly_percent', subscription: true},
    {id: 'chatgpt', label: 'ChatGPT', percentKey: 'display_percent', subscription: true},
    {id: 'openrouter', label: 'OpenRouter', percentKey: 'remaining_usd', subscription: false},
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

// Written by hakod next to this file: the capsule's options and theme.
export function readSettings() {
    const settings = readJson(EXTENSION_DIR.get_child('settings.json').get_path(), {});
    const flag = (value, fallback) => typeof value === 'boolean' ? value : fallback;
    return {
        cpu: flag(settings.cpu, true),
        memory: flag(settings.memory, true),
        gpu: flag(settings.gpu, true),
        ai_plans: flag(settings.ai_plans, false),
        colors: settings.colors && typeof settings.colors === 'object' ? settings.colors : {},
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
    let received = 0;
    let transmitted = 0;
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
        received += fields[0];
        transmitted += fields[8];
    }
    return {received, transmitted, at: GLib.get_monotonic_time() / 1e6};
}

function readDisk() {
    const info = Gio.File.new_for_path('/').query_filesystem_info(
        'filesystem::size,filesystem::free', null);
    const total = info.get_attribute_uint64('filesystem::size');
    const free = info.get_attribute_uint64('filesystem::free');
    return {usedBytes: total - free, totalBytes: total, percent: total > 0 ? (total - free) / total * 100 : 0};
}

function readSysfsGpu(devicePath) {
    const percent = Number(tryReadText(`${devicePath}/gpu_busy_percent`));
    if (!Number.isFinite(percent))
        return null;
    const used = Number(tryReadText(`${devicePath}/mem_info_vram_used`));
    const total = Number(tryReadText(`${devicePath}/mem_info_vram_total`));
    const vendor = tryReadText(`${devicePath}/vendor`);
    const names = {'0x1002': 'AMD GPU', '0x8086': 'Intel GPU', [PCI_VENDOR_NVIDIA]: 'NVIDIA GPU'};
    return {
        percent: Math.min(100, Math.max(0, percent)),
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
            // Multi-GPU machines print one line per card each interval;
            // the first card wins.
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
                this.state.network = {
                    down: Math.max(0, (network.received - previous.received) / elapsed),
                    up: Math.max(0, (network.transmitted - previous.transmitted) / elapsed),
                };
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

function hidesProvider(payload) {
    return payload?.status === 'unavailable' && HIDING_REASONS.has(payload.reason);
}

function isValidPayload(provider, payload) {
    const value = payload?.[provider.percentKey];
    if (payload?.status !== 'ok' || payload.available !== true ||
        typeof value !== 'number' || !Number.isFinite(value))
        return false;
    return provider.subscription ? value >= 0 && value <= 100 : true;
}

// Each provider resolves to {payload, stale, failed, visible}. A temporary
// failure keeps the last good payload (stale); a missing plan or login hides
// subscription providers and moves them to an hourly recheck.
export class UsageService extends Emitter {
    constructor() {
        super();
        this.state = Object.fromEntries(AI_PROVIDERS.map(provider => [provider.id, {
            payload: null,
            stale: false,
            failed: false,
            visible: !provider.subscription,
            inactive: false,
            nextDue: 0,
        }]));
        this.checkedAt = null;
        this.loading = true;
        this._cache = {};
        this._process = null;
        this._destroyed = false;
        this.refresh(true);
        this._timerId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT,
            USAGE_INTERVAL_SECONDS, () => {
                this.refresh(false);
                return GLib.SOURCE_CONTINUE;
            });
    }

    refresh(forceAll = false) {
        if (this._destroyed || this._process)
            return;
        const now = GLib.get_monotonic_time() / 1e6;
        const due = AI_PROVIDERS
            .filter(provider => forceAll || this.state[provider.id].nextDue <= now)
            .map(provider => provider.id);
        if (due.length === 0)
            return;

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

        if (provider.subscription) {
            // Reappear only on a validated plan; transient errors keep the
            // current visibility and cadence.
            if (hidesProvider(state.payload) && !state.stale)
                state.inactive = true;
            else if (!state.failed)
                state.inactive = false;
            state.visible = !state.inactive && (state.visible || !state.failed);
        }
        const interval = state.inactive ? USAGE_INACTIVE_INTERVAL_SECONDS : USAGE_INTERVAL_SECONDS;
        state.nextDue = GLib.get_monotonic_time() / 1e6 + interval;
    }

    destroy() {
        this._destroyed = true;
        if (this._timerId)
            GLib.Source.remove(this._timerId);
        this._timerId = 0;
        this._process?.force_exit();
        this._process = null;
        this.disconnectAll();
    }
}
