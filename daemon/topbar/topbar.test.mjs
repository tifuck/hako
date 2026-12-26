// node --test daemon/topbar/topbar.test.mjs (no GNOME session or hardware)
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';

// Supply the GJS globals in memory instead of loading the GI and Shell imports.
function load(filename, names, globals) {
    const source = readFileSync(new URL(filename, import.meta.url), 'utf8')
        .replace(/^import .*$/gm, '')
        .replace(/^export (default )?/gm, '')
        .replace('import(', 'loadModule(')
        .replace('import.meta.url', JSON.stringify(import.meta.url));
    return runInNewContext(`${source}\n({${names}})`, {TextDecoder, ...globals}, {filename});
}

const {Island, formatResetIn, textColor} = load('island.js', 'Island, formatResetIn, textColor', {
    Date: {parse: Date.parse, now: () => 0},
});

function services(GLib, Gio = {}) {
    const dir = {
        get_parent: () => dir, get_child: () => dir, get_path: () => '',
        query_filesystem_info: () => ({get_attribute_uint64: () => 1}),
    };
    return load('services.js', 'UsageService, SystemSampler, readSysfsGpu', {
        Gio: {File: {new_for_uri: () => dir, new_for_path: () => dir}, ...Gio}, GLib,
    });
}

function sampler() {
    let argv;
    let now = 0;
    const files = {
        '/proc/stat': 'cpu 1 2 3 4 5 6 7 8',
        '/proc/meminfo': 'MemTotal: 16 kB\nMemAvailable: 8 kB',
        '/proc/net/dev': 'header\nheader\n',
    };
    const {SystemSampler} = services({
        file_get_contents: path => [true, Buffer.from(files[path])],
        get_monotonic_time: () => now,
        FileTest: {}, file_test: () => true, timeout_add_seconds() {},
    }, {
        Cancellable: class {}, SubprocessFlags: {},
        Subprocess: {new(args) { argv = args; return {get_stdout_pipe() {}}; }},
        DataInputStream: class { read_line_async() {} },
    });
    const system = new SystemSampler();
    return {argv, tick(interfaces) {
        now += 2e6;
        files['/proc/net/dev'] = 'header\nheader\n' + Object.entries(interfaces)
            .map(([name, [rx, tx]]) => `${name}: ${rx} 0 0 0 0 0 0 0 ${tx} 0 0 0 0 0 0 0`).join('\n');
        system._tick();
        return {...system.state.network};
    }};
}

test('text falls back on Paper, low-contrast overrides and hover, not on readable accents', () => {
    const paper = {bg: '#f6f7f9', hover: '#e6e8ec', text: '#16181d'};
    for (const accent of ['#df8a68', '#63d7fa', '#6fdaa9', '#ffffff', '#dc2626'])
        assert.equal(textColor(accent, paper), paper.text);
    const dark = {bg: '#111318', hover: '#22252c', text: '#f2f3f5'};
    assert.equal(textColor('#000000', dark), dark.text);
    assert.equal(textColor('#63d7fa', dark), '#63d7fa');
    assert.equal(textColor('#7c3aed', paper), '#7c3aed');
});

function capsule(settings, usage) {
    class Actor {
        constructor(props) { Object.assign(this, {visible: true, children: []}, props); }
        add_child(actor) { this.children.push(actor); }
        connect(signal, callback) { this[signal] = callback; }
        set_style() {}
    }
    const {Island} = load('island.js', 'Island', {
        St: {BoxLayout: Actor, Button: Actor, Label: Actor}, Clutter: {ActorAlign: {}},
        Main: {panel: {_centerBox: {insert_child_at_index() {}}, statusArea: {}}},
    });
    const island = new Island({services: {AI_PROVIDERS: [{id: 'grok', label: 'Grok', percentKey: 'weekly_percent'}]}});
    island._settings = settings;
    island._layout = {metric: () => ({actor: new Actor(), set() {}})};
    island._system = {gpuAvailable: false};
    island._usage = usage;
    island._usageNote = {};
    island._plans = {grok: {row: {}, meter: {set() {}}, lines: [{}], state: {}}};
    island._buildCapsule();
    island._renderUsage();
    return island;
}

test('a visible, focusable sheet trigger survives empty readings and disappearing plans', () => {
    const empty = capsule({cpu: false, memory: false, gpu: false}, null);
    assert.equal(empty._left.child.children.find(actor => actor.visible).text, 'hako');
    assert.equal(empty._left.can_focus, true);
    let opened = false;
    empty._sheet = {toggle() { opened = true; }};
    empty._left.clicked();
    assert.ok(opened);

    const grok = {visible: true, payload: {weekly_percent: 30}};
    const island = capsule({gpu: true, grok: true}, {state: {grok}, checkedAt: {format: () => '12:00'}});
    assert.equal(island._left.visible, false);
    assert.equal(island._right.visible, true);
    grok.visible = false;
    grok.inactive = true;
    island._renderUsage();
    assert.equal(island._right.visible, false);
    assert.equal(island._left.visible, true);
    assert.equal(island._left.child.children.find(actor => actor.visible).text, 'hako');
});

test('a pending enable cannot leave a sampler running across disable and re-enable', async () => {
    let timers = 0;
    class Island {
        enable() { timers++; }
        disable() { timers--; }
    }
    const info = {get_attribute_uint64: () => 1, get_attribute_uint32: () => 0};
    const {HakoTopbarExtension} = load('extension.js', 'HakoTopbarExtension', {
        Extension: class {}, Gio: {FileQueryInfoFlags: {}}, loadModule: async () => ({Island}),
    });
    const extension = new HakoTopbarExtension();
    extension.dir = {get_child: name => ({query_info: () => info, get_uri: () => name})};
    const first = extension.enable();
    extension.disable();
    await Promise.all([first, extension.enable()]);
    assert.equal(timers, 1);
    extension.disable();
    assert.equal(timers, 0);
});

test('missing GPU readings are not zero, but an idle GPU is valid', () => {
    const files = {};
    const {readSysfsGpu} = services({file_get_contents: path => [true, Buffer.from(files[path])]});
    assert.equal(readSysfsGpu('card'), null);
    files['card/gpu_busy_percent'] = '  ';
    assert.equal(readSysfsGpu('card'), null);
    files['card/gpu_busy_percent'] = '0';
    const sample = readSysfsGpu('card');
    assert.equal(sample.percent, 0);
    assert.equal(sample.memoryUsedBytes, null);
    assert.equal(sample.memoryTotalBytes, null);
});

test('NVIDIA samples only the first card in every interval', () => {
    assert.ok(sampler().argv.includes('--id=0'));
});

test('network rates count only comparable counters on each interface', () => {
    const {tick} = sampler();
    assert.deepEqual(tick({eth0: [1000, 1000]}), {down: 0, up: 0});
    assert.deepEqual(tick({eth0: [1020, 1010], wifi: [8000, 9000]}), {down: 10, up: 5});
    assert.deepEqual(tick({eth0: [1040, 1020], wifi: [8020, 9010]}), {down: 20, up: 10});
    assert.deepEqual(tick({eth0: [1060, 1030]}), {down: 10, up: 5});
    tick({eth0: [1080, 1040], wifi: [10000, 10000]});
    assert.deepEqual(tick({eth0: [1100, 1050], wifi: [1, 2], lo: [100, 100]}), {down: 10, up: 5});
    assert.deepEqual(tick({wifi: [3, 8], lo: [500, 500]}), {down: 1, up: 3});
});

test('failed checks retry in five minutes; only confirmed inactivity waits a day', () => {
    let finish;
    const {UsageService} = services({
        get_real_time: () => 0, timeout_add_seconds() {},
        DateTime: {new_now_local: () => ({format: () => '12:00'})},
    }, {
        SubprocessFlags: {},
        Subprocess: {new: () => ({
            communicate_utf8_async(_input, _cancel, done) {
                finish = payload => done({
                    get_successful: () => Boolean(payload),
                    communicate_utf8_finish: () => [true, JSON.stringify({grok: payload})],
                });
            },
        })},
    });
    const usage = new UsageService();
    usage._watchLogin = () => {};
    const island = capsule({grok: true}, usage);
    usage.connect(() => island._renderUsage());
    finish(null);
    assert.match(island._usageNote.text, /Grok: usage check failed.*5 minutes.*Refresh/);
    assert.doesNotMatch(island._usageNote.text, /no active plan/);
    assert.equal(usage.state.grok.nextDue, 300);
    usage.refresh(true);
    assert.match(island._usageNote.text, /Checking usage/);
    finish({status: 'unavailable', reason: 'no_subscription'});
    assert.match(island._usageNote.text, /no active plan.*daily.*Refresh/);
    assert.doesNotMatch(island._usageNote.text, /5 minutes/);
    assert.equal(usage.state.grok.nextDue, 86400);
    usage.refresh(true);
    finish({status: 'unavailable', reason: 'helper_missing'});
    assert.match(island._usageNote.text, /usage check failed/);
    assert.equal(usage.state.grok.nextDue, 300);
    usage.refresh(true);
    finish({status: 'ok', available: true, weekly_percent: 25});
    assert.equal(island._right.visible, true);
    assert.doesNotMatch(island._usageNote.text, /failed|no active plan/);
    usage.refresh(true);
    finish(null);
    assert.equal(usage.state.grok.stale, true);
    assert.equal(island._right.visible, true);
    assert.match(island._right.accessible_name, /25 percent, stale/);
});

test('an active plan with unknown usage stays visible without a meter value', () => {
    const {UsageService} = services({get_real_time: () => 0});
    const state = {inactive: true, visible: false};
    const service = {state: {grok: state}, _cache: {}, _watchLogin() {}};
    const payload = {status: 'unavailable', reason: 'usage_unknown', period_name: 'weekly'};
    UsageService.prototype._resolve.call(service, 'grok', payload);
    assert.equal(state.visible, true);
    assert.equal(state.failed, true);
    assert.equal(Island.prototype._planDetails('grok', payload).filter(Boolean).join(' '), 'Weekly Usage unknown');
});

test('reset countdown excludes expired times and distinguishes less than one hour', () => {
    const reset = seconds => formatResetIn(new Date(seconds * 1000).toISOString());
    assert.equal(reset(-1), null);
    assert.equal(reset(0), null);
    assert.equal(reset(1), 'resets in <1h');
    assert.equal(reset(3599), 'resets in <1h');
    assert.equal(reset(3600), 'resets in 1h');
    assert.equal(formatResetIn('invalid'), null);
});

test('calculated monthly usage is not described as a new unused cycle', () => {
    const details = Island.prototype._planDetails('grok', {
        weekly_percent: 25, period_name: 'monthly', usage_reported: false,
    });
    assert.equal(details.filter(Boolean).join(' '), 'Monthly Calculated from credits');
});
