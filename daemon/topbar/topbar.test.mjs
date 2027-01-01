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
    return load('services.js', 'UsageService, SystemSampler, readSysfsGpu, readSettings, AI_PROVIDERS', {
        Gio: {File: {new_for_uri: () => dir, new_for_path: () => dir}, ...Gio}, GLib,
    });
}

function settings(data) {
    return services({file_get_contents: () => [true, Buffer.from(JSON.stringify(data))]}).readSettings();
}

test('legacy options keep the matching sheet, automatic chart and clock, and no extra bar readings', () => {
    const old = settings({layout: 'ticker'});
    assert.equal(old.sheet, 'ticker');
    assert.equal(old.chart, 'auto');
    assert.equal(old.clock, 'auto');
    assert.ok(old.details && !old.disk && !old.network);
    assert.deepEqual({...old.alert_rules}, {});

    const custom = settings({layout: 'pulse', sheet: 'meters', clock: 'right', chart: 'area',
        disk: true, network: true, details: false, alert_rules: {
            cpu: {enabled: false}, grok: {enabled: true, warn_at: 30, crit_at: 60},
            disk: {warn_at: 100, crit_at: 10}, network: {},
        }});
    assert.equal(custom.sheet, 'meters');
    assert.equal(custom.chart, 'area');
    assert.equal(custom.clock, 'right');
    assert.ok(!custom.details && custom.disk && custom.network);
    assert.deepEqual({...custom.alert_rules.cpu}, {enabled: false, warn_at: 80, crit_at: 95});
    assert.deepEqual({...custom.alert_rules.grok}, {enabled: true, warn_at: 30, crit_at: 60});
    assert.deepEqual({...custom.alert_rules.disk}, {enabled: true, warn_at: 99, crit_at: 100});
    assert.equal(custom.alert_rules.network, undefined);
});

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

class Actor {
    constructor(props) {
        Object.assign(this, {visible: true, children: [], clutter_text: {}, style_class: ''}, props);
        if (this.child)
            this.add_child(this.child);
    }
    add_child(actor) { this.insert_child_at_index(actor, this.children.length); }
    insert_child_at_index(actor, index) {
        assert.ok(!actor.parent);
        actor.parent = this;
        this.children.splice(index, 0, actor);
    }
    get_children() { return this.children; }
    get_parent() { return this.parent; }
    remove_child(actor) {
        actor.parent = null;
        this.children.splice(this.children.indexOf(actor), 1);
    }
    destroy() { this.parent?.remove_child(this); }
    connect(signal, callback) { this[signal] = callback; }
    set_style(style) { this.style = style; }
    add_style_class_name(name) { this.style_class += ' ' + name; }
    remove_style_class_name(name) { this.style_class = this.style_class.replace(name, ''); }
    hide() { this.visible = false; }
    queue_repaint() { this.dirty = true; }
    all() { return [this, ...this.children.flatMap(a => a.all())]; }
}

function shell() {
    const center = new Actor();
    const clock = new Actor();
    center.add_child(clock);
    const {Island} = load('island.js', 'Island', {
        St: {BoxLayout: Actor, Button: Actor, Label: Actor, Widget: Actor, DrawingArea: Actor, Icon: Actor, Side: {}},
        Clutter: {ActorAlign: {}, Orientation: {HORIZONTAL: 0, VERTICAL: 1}, BinLayout: class {}},
        Pango: {EllipsizeMode: {}, WrapMode: {}},
        Cairo: {LinearGradient: class { addColorStopRGBA() {} }},
        Main: {uiGroup: new Actor(), panel: {_centerBox: center, statusArea: {dateMenu: {container: clock}},
            menuManager: {addMenu() {}}}},
        PopupMenu: {PopupBaseMenuItem: Actor, PopupMenu: class extends Actor {
            constructor() { super(); this.actor = new Actor(); }
            addMenuItem(item) { this.actor.add_child(item); }
            toggle() { this.isOpen = !this.isOpen; this['open-state-changed'](this, this.isOpen); }
        }},
    });
    return {Island, center, clock};
}

function capsule(settings, usage) {
    const {Island} = shell();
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

function dashboard(options, gpuAvailable = true) {
    const {Island, clock, center} = shell();
    const {AI_PROVIDERS} = services({});
    const history = Object.fromEntries(['cpu', 'memory', 'gpu', 'down', 'up'].map(key =>
        [key, {values: () => [12, 24, 20]}]));
    const state = {cpu: 99.7, memory: {percent: 39.5, usedBytes: 1, totalBytes: 2}, gpu: null,
        disk: {percent: 94.5, usedBytes: 1, totalBytes: 2}, network: {down: 2048, up: 128}};
    class Source {
        connect() { return () => {}; }
        destroy() {}
    }
    const island = new Island({services: {
        AI_PROVIDERS, HISTORY_SAMPLES: 150, readSettings: () => settings(options),
        SystemSampler: class extends Source {
            constructor() { super(); Object.assign(this, {gpuAvailable, history, state}); }
        },
        UsageService: class extends Source {
            checkedAt = {format: () => '12:00'};
            state = {
                claude: {visible: true, payload: {weekly_percent: 30, session_percent: 69.5}},
                grok: {visible: true, failed: true, payload: {reason: 'usage_unknown'}},
                chatgpt: {visible: true, stale: true, failed: true, payload: {display_percent: 81}},
            };
            refresh(force) { this.forced = force; }
        },
    }});
    island.enable();
    return {island, clock, center};
}

function paint(area) {
    assert.ok(area.dirty);
    const calls = [];
    area.get_surface_size = () => [300, 30];
    area.get_context = () => new Proxy({}, {get: (_obj, name) => (...args) => {
        assert.ok(args.every(arg => typeof arg !== 'number' || Number.isFinite(arg)));
        calls.push(name);
    }});
    area.repaint(area);
    assert.equal(calls.at(-1), '$dispose');
    return calls;
}

const layouts = ['island', 'meters', 'ticker', 'pillars', 'pulse', 'segments'];

test('all bar and sheet pairs keep the native clock and render every available reading', () => {
    for (const layout of layouts) {
        for (const sheet of layouts) {
            const gpu = layout === sheet;
            const {island, clock, center} = dashboard({layout, sheet, ai_plans: true}, gpu);
            assert.equal(island._capsule.children.indexOf(clock), layout === 'ticker' ? 0 : 1);
            assert.ok(island._capsule.style_class.includes('isl-layout-' + layout));
            assert.ok(island._sheet.actor.style_class.includes('isl-layout-' + sheet));
            assert.equal(!!island._capsuleSystem.gpu, gpu);
            assert.equal(!!island._sheetMeters.gpu, gpu);
            assert.equal(island._capsuleSystem.disk, undefined);
            assert.ok(island._sheetMeters.disk);
            assert.ok(island._sparks.every(area => !area.dirty));
            island._left.clicked();
            assert.ok(island._sheet.isOpen);
            for (const area of island._sparks)
                paint(area);
            const refresh = island._sheet.actor.all().find(a => a.accessible_name === 'Refresh usage now');
            assert.ok(refresh.can_focus);
            refresh.clicked();
            assert.ok(island._usage.forced);
            island.disable();
            assert.equal(center.children.length, 1);
            assert.equal(center.children[0], clock);
        }
    }
});

test('explicit clock positions override automatic order, unknown sheets follow the bar', () => {
    for (const [index, clock] of ['left', 'center', 'right'].entries()) {
        const result = dashboard({layout: 'ticker', sheet: 'invalid', clock, ai_plans: true});
        assert.equal(result.island._capsule.children[index], result.clock);
        assert.equal(result.island._sheetId, 'ticker');
    }
});

test('pulse paints the latest waveform even while closed; chart overrides reach the sheet', () => {
    for (const chart of ['auto', 'area', 'line']) {
        const {island} = dashboard({layout: 'pulse', sheet: 'ticker', chart, disk: true});
        const calls = id => paint(island._capsuleSystem[id].actor.children[0]);
        assert.equal(calls('cpu').includes('setSource'), chart !== 'line');
        assert.ok(!calls('disk').includes('setSource'));
        island._left.clicked();
        assert.equal(paint(island._sparks[0]).includes('setSource'), chart === 'area');
    }
});

test('segments paint LED blocks, not numeric labels, and a separate history trace', () => {
    const {island} = dashboard({layout: 'segments'});
    const cpu = island._capsuleSystem.cpu.actor;
    assert.equal(paint(cpu.children[0]).filter(c => c === 'rectangle').length, 8);
    assert.ok(cpu.all().every(a => !a.visible || !a.text));
    island._left.clicked();
    const strip = island._sheet.actor.all().find(a => a.style_class === 'isl-strip');
    assert.equal(paint(strip.children[0]).filter(c => c === 'rectangle').length, 32);
    assert.ok(paint(strip.children[1]).includes('lineTo'));
});

test('rounded global and per-reading alerts survive low-contrast fallback, including secondary limits', () => {
    const options = {layout: 'island', sheet: 'pulse', ai_plans: true, disk: true, network: true,
        colors: {bg: '#f6f7f9', hover: '#e6e8ec', text: '#16181d', warn: '#eeeeee', crit: '#ffffff'},
        alert_rules: {cpu: {enabled: false}, memory: {warn_at: 40, crit_at: 60}, claude: {warn_at: 30, crit_at: 70}}};
    const {island} = dashboard(options);
    assert.match(island._left.accessible_name, /CPU 100 percent, RAM 40 percent, warning/);
    assert.match(island._left.accessible_name, /Disk 95 percent, critical/);
    assert.equal(island._capsuleNetwork.text, '↓2.0K ↑128B');
    assert.match(island._right.accessible_name, /Claude 30 percent, warning/);
    island._left.clicked();
    const visible = root => root.all().filter(a => a.visible && a.text).map(a => a.text);
    assert.ok(visible(island._capsule).includes('!!95'));
    assert.ok(visible(island._sheet.actor).includes('!!95%'));
    assert.ok(visible(island._sheet.actor).includes('!40%'));
    assert.equal(island._plans.claude.lines[1].text, '!!Session 70%');
    assert.equal(island._plans.claude.lines[1].style, 'color: #16181d;');
    const off = dashboard({...options, alerts: false}).island;
    assert.doesNotMatch(off._left.accessible_name + off._right.accessible_name, /warning|critical/);
    assert.equal(off._plans.claude.lines[1].text, 'Session 70%');
});

test('details switch keeps failures and stale states; empty side columns collapse', () => {
    const {island} = dashboard({layout: 'pulse', ai_plans: true, details: false});
    island._right.clicked();
    assert.ok(!island._details.memory.visible && !island._details.disk.visible);
    assert.ok(island._details.gpu.visible);
    assert.match(island._details.gpu.text, /unavailable/);
    assert.ok(island._plans.claude.lines.every(line => !line.visible));
    assert.equal(island._plans.grok.lines[0].text, 'Usage unknown');
    assert.equal(island._plans.chatgpt.state.text, 'Stale');
    assert.equal(island._dashboard.orientation, 0);
    for (const state of Object.values(island._usage.state))
        Object.assign(state, {visible: false, inactive: true});
    island._renderUsage();
    assert.equal(island._dashboard.orientation, 1);
    assert.match(island._usageNote.text, /no active plan/);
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
