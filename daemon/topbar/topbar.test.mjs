// node --test daemon/topbar/topbar.test.mjs (no GNOME session or hardware)
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import test from 'node:test';
import {runInNewContext} from 'node:vm';

// Supply the GJS globals in memory instead of loading the GI and Shell imports.
function load(filename, names, globals) {
    const source = readFileSync(new URL(filename, import.meta.url), 'utf8')
        .replace(/^import .*$/gm, '')
        .replace(/^export /gm, '')
        .replace('import.meta.url', JSON.stringify(import.meta.url));
    return runInNewContext(`${source}\n({${names}})`, {TextDecoder, ...globals}, {filename});
}

const {Island, formatResetIn} = load('island.js', 'Island, formatResetIn', {
    Date: {parse: Date.parse, now: () => 0},
});

function services(GLib, Gio = {}) {
    const dir = {
        get_parent: () => dir, get_child: () => dir, get_path: () => '',
        query_filesystem_info: () => ({get_attribute_uint64: () => 1}),
    };
    return load('services.js', 'UsageService, SystemSampler', {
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
