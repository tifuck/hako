import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

// Cairo colours: `enable()` fills them from settings.json (the theme hakod
// picked); stylesheet.css is written by hakod with the same palette.
let COLORS = {};
const COLOR_DEFAULTS = {
    cpu: '#6ed8ff',
    memory: '#b8a0ff',
    gpu: '#ff8b6a',
    network: '#72e2ae',
    disk: '#f4c96b',
    claude: '#df8a68',
    grok: '#63d7fa',
    chatgpt: '#6fdaa9',
    openrouter: '#a78bfa',
    warn: '#f6c85f',
    crit: '#ff756b',
    track: '#ffffff',
};
const LINE_CAP_ROUND = 1;
const DISK_BAR_WIDTH = 220;
const SPARK_WIDTH = 220;
const OPENROUTER_REASONS = {
    auth_required: 'Key rejected. Replace ~/.config/openrouter/api-key',
    credentials_invalid: 'Key rejected. Replace ~/.config/openrouter/api-key',
    not_configured: 'No key. Save one in ~/.config/openrouter/api-key',
    network_error: "Can't reach OpenRouter",
    rate_limited: 'Rate limited, retrying',
};

function hexToRgb(hex) {
    const value = parseInt(String(hex).slice(1), 16);
    return [(value >> 16 & 255) / 255, (value >> 8 & 255) / 255, (value & 255) / 255];
}

function severityColor(percent, base) {
    if (percent >= 95)
        return COLORS.crit;
    if (percent >= 80)
        return COLORS.warn;
    return base;
}


function formatPercent(value) {
    return Number.isFinite(value) ? String(Math.round(value)) : '–';
}

function formatRate(bytes) {
    if (!Number.isFinite(bytes))
        return '–';
    const units = [['G', 1024 ** 3], ['M', 1024 ** 2], ['K', 1024]];
    for (const [unit, size] of units) {
        if (bytes >= size)
            return (bytes / size).toFixed(bytes < size * 10 ? 1 : 0) + unit;
    }
    return Math.round(bytes) + 'B';
}

function formatGiB(bytes) {
    return (bytes / 1024 ** 3).toFixed(1);
}

function formatStorage(bytes) {
    const gib = bytes / 1024 ** 3;
    if (gib >= 1024)
        return (gib / 1024).toFixed(1) + ' TB';
    return (gib >= 100 ? Math.round(gib) : gib.toFixed(1)) + ' GB';
}

function localDate(iso) {
    return iso ? GLib.DateTime.new_from_iso8601(String(iso), null)?.to_local() ?? null : null;
}

function formatReset(iso) {
    const date = localDate(iso);
    if (!date)
        return null;
    const days = date.difference(GLib.DateTime.new_now_local()) / 864e8;
    return 'resets ' + date.format(days > 6 ? '%b %d' : '%a %H:%M');
}

function formatResetIn(iso) {
    const ms = Date.parse(iso ?? '') - Date.now();
    if (!Number.isFinite(ms))
        return null;
    const hours = Math.max(0, Math.ceil(ms / 36e5));
    if (hours === 0)
        return 'resets in <1h';
    return hours < 48 ? 'resets in ' + hours + 'h' : 'resets in ' + Math.floor(hours / 24) + 'd ' + hours % 24 + 'h';
}

function formatWindow(minutes) {
    if (!Number.isFinite(minutes))
        return 'Usage';
    if (minutes === 10080)
        return 'Weekly';
    if (minutes === 1440)
        return 'Daily';
    if (minutes >= 40320 && minutes <= 44640)
        return 'Monthly';
    return minutes % 60 === 0 ? (minutes / 60) + '-hour' : minutes + '-minute';
}

function formatUsd(value) {
    if (typeof value !== 'number' || !Number.isFinite(value))
        return null;
    const digits = Math.abs(value) >= 100 ? 0 : Math.abs(value) >= 10 ? 1 : 2;
    return '$' + (value === 0 ? '0' : value.toFixed(digits));
}


function joinParts(...parts) {
    return parts.filter(Boolean).join(' · ');
}

function label(text, styleClass, props = {}) {
    return new St.Label({text, style_class: styleClass, y_align: Clutter.ActorAlign.CENTER, ...props});
}

function ellipsized(text, styleClass, props = {}) {
    const actor = label(text, styleClass, props);
    actor.clutter_text.ellipsize = Pango.EllipsizeMode.END;
    return actor;
}

function vbox(styleClass, props = {}) {
    return new St.BoxLayout({style_class: styleClass, orientation: Clutter.Orientation.VERTICAL, ...props});
}

function hbox(styleClass, props = {}) {
    return new St.BoxLayout({style_class: styleClass, ...props});
}


function iconButton(iconName, styleClass, accessibleName, onClick) {
    const actor = new St.Button({
        style_class: styleClass,
        accessible_name: accessibleName,
        can_focus: true,
        track_hover: true,
        y_align: Clutter.ActorAlign.CENTER,
        child: new St.Icon({icon_name: iconName, icon_size: 14}),
    });
    actor.connect('clicked', () => {
        onClick();
        return Clutter.EVENT_STOP;
    });
    return actor;
}

// ---------------------------------------------------------------- drawing

function paintRing(area, percent, color, lineWidth) {
    const cr = area.get_context();
    const [width, height] = area.get_surface_size();
    const radius = Math.min(width, height) / 2 - lineWidth / 2 - 0.5;
    cr.setLineWidth(lineWidth);
    cr.setLineCap(LINE_CAP_ROUND);
    const [tr, tg, tb] = hexToRgb(COLORS.track);
    cr.setSourceRGBA(tr, tg, tb, 0.13);
    cr.arc(width / 2, height / 2, radius, 0, 2 * Math.PI);
    cr.stroke();
    if (percent > 0) {
        const [r, g, b] = hexToRgb(color);
        const start = -Math.PI / 2;
        cr.setSourceRGBA(r, g, b, 1);
        cr.arc(width / 2, height / 2, radius, start, start + 2 * Math.PI * Math.min(percent, 100) / 100);
        cr.stroke();
    }
    cr.$dispose();
}

class Ring {
    constructor(size, lineWidth, {withValue = false} = {}) {
        this._percent = null;
        this._color = '#ffffff';
        this._area = new St.DrawingArea({y_align: Clutter.ActorAlign.CENTER, x_align: Clutter.ActorAlign.CENTER});
        this._area.set_size(size, size);
        this._area.connect('repaint', area => paintRing(area, this._percent, this._color, lineWidth));
        this.actor = this._area;
        this.value = null;
        if (withValue) {
            this.actor = new St.Widget({layout_manager: new Clutter.BinLayout(), y_align: Clutter.ActorAlign.CENTER});
            this.actor.add_child(this._area);
            this.value = label('–', 'isl-ring-value', {x_align: Clutter.ActorAlign.CENTER});
            this.actor.add_child(this.value);
        }
    }

    set(percent, color, text = null) {
        this._percent = percent;
        this._color = color;
        this._area.queue_repaint();
        if (this.value && text !== null)
            this.value.text = text;
    }
}

// Right-aligned on a fixed 5-minute domain so the chart fills from the right
// as history accumulates.
function paintSeries(area, seriesList, domain) {
    const cr = area.get_context();
    const [width, height] = area.get_surface_size();
    const pad = 2;
    const [tr, tg, tb] = hexToRgb(COLORS.track);
    cr.setSourceRGBA(tr, tg, tb, 0.07);
    cr.setLineWidth(1);
    cr.moveTo(0, height - 0.5);
    cr.lineTo(width, height - 0.5);
    cr.stroke();
    const step = (width - pad * 2) / Math.max(1, domain - 1);
    for (const series of seriesList) {
        const values = series.values;
        if (values.length < 2)
            continue;
        const max = series.max > 0 ? series.max : 1;
        const x0 = width - pad - (values.length - 1) * step;
        const points = values.map((value, i) =>
            [x0 + i * step, height - pad - Math.min(1, value / max) * (height - pad * 2)]);
        const [r, g, b] = hexToRgb(series.color);
        if (series.fill) {
            cr.setSourceRGBA(r, g, b, 0.15);
            cr.moveTo(points[0][0], height);
            for (const [x, y] of points)
                cr.lineTo(x, y);
            cr.lineTo(points[points.length - 1][0], height);
            cr.closePath();
            cr.fill();
        }
        cr.setSourceRGBA(r, g, b, series.alpha ?? 1);
        cr.setLineWidth(series.lineWidth ?? 1.5);
        cr.setDash(series.dashed ? [3, 2] : [], 0);
        cr.moveTo(points[0][0], points[0][1]);
        for (const [x, y] of points.slice(1))
            cr.lineTo(x, y);
        cr.stroke();
        cr.setDash([], 0);
    }
    cr.$dispose();
}

function sparkline(height, getSeries, domain) {
    const area = new St.DrawingArea({style_class: 'isl-spark'});
    area.set_size(SPARK_WIDTH, height);
    area.connect('repaint', a => paintSeries(a, getSeries(), domain));
    return area;
}


// ---------------------------------------------------------------- island

export class Island {
    constructor({services}) {
        this._services = services;
        this._unsubscribe = [];
    }

    enable() {
        const {SystemSampler, UsageService, readSettings} = this._services;
        this._settings = readSettings();
        COLORS = {...COLOR_DEFAULTS, ...this._settings.colors};
        this._system = new SystemSampler();
        this._usage = this._settings.ai_plans ? new UsageService() : null;

        this._buildCapsule();
        this._buildSheet();

        this._unsubscribe.push(this._system.connect(() => this._renderSystem()));
        if (this._usage)
            this._unsubscribe.push(this._usage.connect(() => this._renderUsage()));
        this._renderSystem();
        this._renderUsage();
    }

    disable() {
        for (const unsubscribe of this._unsubscribe)
            unsubscribe();
        this._unsubscribe = [];
        this._sheet?.destroy();
        this._system?.destroy();
        this._usage?.destroy();
        this._restoreClock();
        this._capsule?.destroy();
        this._sheet = this._system = this._usage = this._capsule = null;
    }

    // ---- capsule

    _buildCapsule() {
        this._capsule = hbox('isl-capsule', {y_align: Clutter.ActorAlign.CENTER});

        const left = hbox('isl-part-box');
        this._capsuleSystem = {};
        for (const key of ['cpu', 'memory', 'gpu']) {
            const ring = new Ring(16, 2.5);
            const value = label('–', 'isl-metric-value');
            const box = hbox('isl-metric');
            box.add_child(ring.actor);
            box.add_child(value);
            left.add_child(box);
            this._capsuleSystem[key] = {box, ring, value};
        }
        this._capsuleSystem.cpu.box.visible = this._settings.cpu;
        this._capsuleSystem.memory.box.visible = this._settings.memory;
        this._capsuleSystem.gpu.box.visible = this._settings.gpu && this._system.gpuAvailable;
        this._left = new St.Button({
            style_class: 'isl-part isl-part-left',
            child: left,
            can_focus: true,
            track_hover: true,
            accessible_name: 'System status',
        });

        const right = hbox('isl-part-box');
        this._capsuleUsage = {};
        for (const provider of this._usage ? this._services.AI_PROVIDERS : []) {
            const box = hbox('isl-metric');
            const ring = provider.subscription ? new Ring(16, 2.5) : null;
            if (ring)
                box.add_child(ring.actor);
            const value = label('–', 'isl-metric-value' + (ring ? '' : ' isl-metric-' + provider.id));
            box.add_child(value);
            right.add_child(box);
            this._capsuleUsage[provider.id] = {box, ring, value};
        }
        this._right = new St.Button({
            style_class: 'isl-part isl-part-right',
            child: right,
            can_focus: true,
            track_hover: true,
            accessible_name: 'AI usage',
            visible: false,
        });

        for (const part of [this._left, this._right])
            part.connect('clicked', () => this._sheet.toggle());

        const centerBox = Main.panel._centerBox;
        this._dateContainer = Main.panel.statusArea.dateMenu?.container ?? null;
        let index = 0;
        this._capsule.add_child(this._left);
        if (this._dateContainer?.get_parent() === centerBox) {
            index = centerBox.get_children().indexOf(this._dateContainer);
            centerBox.remove_child(this._dateContainer);
            this._capsule.add_child(this._dateContainer);
        }
        this._capsule.add_child(this._right);
        centerBox.insert_child_at_index(this._capsule, index);
    }

    _restoreClock() {
        const container = this._dateContainer;
        if (!container || !this._capsule)
            return;
        // The panel may already have reclaimed it on a session-mode change.
        if (container.get_parent() === this._capsule) {
            const centerBox = Main.panel._centerBox;
            const index = centerBox.get_children().indexOf(this._capsule);
            this._capsule.remove_child(container);
            centerBox.insert_child_at_index(container, Math.max(0, index));
        }
        this._dateContainer = null;
    }

    // ---- sheet

    _buildSheet() {
        this._sheet = new PopupMenu.PopupMenu(this._capsule, 0.5, St.Side.TOP);
        this._sheet.actor.add_style_class_name('panel-menu');
        this._sheet.actor.add_style_class_name('isl-sheet');
        Main.uiGroup.add_child(this._sheet.actor);
        this._sheet.actor.hide();
        Main.panel.menuManager.addMenu(this._sheet);

        const item = new PopupMenu.PopupBaseMenuItem({reactive: false, can_focus: false});
        item.add_style_class_name('isl-sheet-item');
        const grid = hbox('isl-sheet-grid', {x_expand: true});
        grid.add_child(this._buildSystemColumn());
        if (this._usage)
            grid.add_child(this._buildUsageColumn());
        item.add_child(grid);
        this._sheet.addMenuItem(item);

        this._sheet.connect('open-state-changed', (_menu, open) => {
            if (open) {
                this._capsule.add_style_class_name('isl-open');
                this._renderSystem();
            } else {
                this._capsule.remove_style_class_name('isl-open');
            }
        });
    }

    _columnTitle(text, ...extras) {
        const row = hbox('isl-col-head');
        row.add_child(label(text, 'isl-col-title', {x_expand: true}));
        for (const extra of extras)
            row.add_child(extra);
        return row;
    }

    _buildSystemColumn() {
        const column = vbox('isl-col isl-col-system');
        column.add_child(this._columnTitle('System'));
        const rings = hbox('isl-big-rings');
        this._sheetSystem = {};
        for (const [key, name] of [['cpu', 'CPU'], ['memory', 'RAM'], ['gpu', 'GPU']]) {
            const ring = new Ring(52, 4, {withValue: true});
            const box = vbox('isl-big-ring');
            box.add_child(ring.actor);
            box.add_child(label(name, 'isl-caption', {x_align: Clutter.ActorAlign.CENTER}));
            rings.add_child(box);
            this._sheetSystem[key] = {box, ring};
        }
        this._sheetSystem.gpu.box.visible = this._system.gpuAvailable;
        column.add_child(rings);

        this._memoryLine = ellipsized('', 'isl-line');
        this._gpuLine = ellipsized('', 'isl-line', {visible: this._system.gpuAvailable});
        column.add_child(this._memoryLine);
        column.add_child(this._gpuLine);

        const {history, HISTORY_SAMPLES} = {history: this._system.history, HISTORY_SAMPLES: this._services.HISTORY_SAMPLES};
        column.add_child(this._row('Last 5 minutes', null));
        this._loadSpark = sparkline(40, () => [
            {values: history.cpu.values(), color: COLORS.cpu, max: 100},
            {values: history.memory.values(), color: COLORS.memory, max: 100, alpha: 0.8},
            {values: this._system.gpuAvailable ? history.gpu.values() : [], color: COLORS.gpu, max: 100, alpha: 0.8},
        ], HISTORY_SAMPLES);
        column.add_child(this._loadSpark);

        this._networkValue = label('', 'isl-row-value');
        column.add_child(this._row('Network', this._networkValue));
        this._networkSpark = sparkline(32, () => {
            const down = history.down.values();
            const up = history.up.values();
            const max = Math.max(1, ...down, ...up);
            return [
                {values: down, color: COLORS.network, max, fill: true},
                {values: up, color: COLORS.network, max, alpha: 0.6, dashed: true, lineWidth: 1.2},
            ];
        }, HISTORY_SAMPLES);
        column.add_child(this._networkSpark);

        this._diskValue = label('', 'isl-row-value');
        column.add_child(this._row('Disk', this._diskValue));
        const track = new St.Widget({style_class: 'isl-track', clip_to_allocation: true});
        track.set_width(DISK_BAR_WIDTH);
        this._diskFill = new St.Widget({style_class: 'isl-fill isl-fill-disk'});
        this._diskFill.set_width(0);
        track.add_child(this._diskFill);
        column.add_child(track);
        return column;
    }

    _row(name, valueActor) {
        const row = hbox('isl-row');
        row.add_child(label(name, 'isl-row-name', {x_expand: true}));
        if (valueActor)
            row.add_child(valueActor);
        return row;
    }

    _buildUsageColumn() {
        const column = vbox('isl-col isl-col-usage');
        const refresh = iconButton('view-refresh-symbolic', 'isl-icon-btn', 'Refresh usage now',
            () => this._usage.refresh(true));
        column.add_child(this._columnTitle('AI plans', refresh));
        this._plans = {};
        for (const provider of this._services.AI_PROVIDERS) {
            const row = hbox('isl-plan', {visible: false});
            const ring = new Ring(46, 4, {withValue: true});
            row.add_child(ring.actor);
            const text = vbox('isl-plan-text', {x_expand: true, y_align: Clutter.ActorAlign.CENTER});
            const head = hbox('isl-plan-head');
            head.add_child(label(provider.label, 'isl-plan-name'));
            const state = label('', 'isl-chip', {visible: false});
            head.add_child(state);
            text.add_child(head);
            const lines = [0, 1, 2, 3].map(() => {
                const line = new St.Label({style_class: 'isl-plan-line', visible: false});
                line.clutter_text.line_wrap = true;
                line.set_width(170);
                text.add_child(line);
                return line;
            });
            row.add_child(text);
            column.add_child(row);
            this._plans[provider.id] = {row, ring, state, lines};
        }
        this._usageNote = new St.Label({style_class: 'isl-note'});
        this._usageNote.clutter_text.line_wrap = true;
        this._usageNote.set_width(230);
        column.add_child(this._usageNote);
        return column;
    }

    // ---- rendering

    _renderSystem() {
        if (!this._capsule)
            return;
        const {cpu, memory, gpu, network, disk} = this._system.state;
        const values = {cpu, memory: memory?.percent ?? null, gpu: gpu?.percent ?? null};
        for (const key of ['cpu', 'memory', 'gpu']) {
            const percent = values[key];
            const color = severityColor(percent, COLORS[key]);
            const capsule = this._capsuleSystem[key];
            capsule.ring.set(percent, color);
            capsule.value.text = formatPercent(percent);
            capsule.value.set_style(percent >= 80 ? 'color: ' + color + ';' : null);
            if (this._sheet?.isOpen)
                this._sheetSystem[key].ring.set(percent, color, formatPercent(percent));
        }
        this._left.accessible_name = 'System status, CPU ' + formatPercent(cpu) +
            ' percent, RAM ' + formatPercent(values.memory) + ' percent' +
            (this._system.gpuAvailable ? ', GPU ' + formatPercent(values.gpu) + ' percent' : '');
        if (!this._sheet?.isOpen)
            return;

        if (memory)
            this._memoryLine.text = 'RAM ' + formatGiB(memory.usedBytes) + ' of ' + formatGiB(memory.totalBytes) + ' GiB';
        if (gpu) {
            const vram = gpu.memoryUsedBytes !== null && gpu.memoryTotalBytes !== null
                ? formatGiB(gpu.memoryUsedBytes) + ' of ' + formatGiB(gpu.memoryTotalBytes) + ' GiB'
                : null;
            this._gpuLine.text = joinParts(gpu.name, vram);
        } else if (this._system.gpuAvailable) {
            this._gpuLine.text = 'GPU reading unavailable';
        }
        this._networkValue.text = network ? '↓' + formatRate(network.down) + '  ↑' + formatRate(network.up) + ' /s' : '–';
        if (disk) {
            this._diskValue.text = formatStorage(disk.usedBytes) + ' of ' + formatStorage(disk.totalBytes);
            this._diskFill.ease({
                width: Math.round(DISK_BAR_WIDTH * Math.min(100, disk.percent) / 100),
                duration: 250,
                mode: Clutter.AnimationMode.EASE_OUT_QUAD,
            });
            this._diskFill.set_style(disk.percent >= 80 ? 'background-color: ' + severityColor(disk.percent, COLORS.disk) + ';' : null);
        }
        this._loadSpark.queue_repaint();
        this._networkSpark.queue_repaint();
    }

    _planDetails(id, payload) {
        const windowLine = (name, percent, resetText) =>
            Number.isFinite(percent) ? joinParts(name + ' ' + formatPercent(percent) + '%', resetText) : null;
        switch (id) {
        case 'claude':
            return [
                joinParts('Weekly', formatReset(payload.weekly_reset_at)),
                windowLine('Session', payload.session_percent, formatResetIn(payload.session_reset_at)),
                windowLine(typeof payload.scoped_name === 'string' ? payload.scoped_name : 'Model limit',
                    payload.scoped_percent, formatReset(payload.scoped_reset_at)),
                windowLine('Extra usage', payload.monthly_percent, null),
            ];
        case 'grok':
            return [
                joinParts(payload.period_name === 'monthly' ? 'Monthly' : 'Weekly', formatReset(payload.weekly_reset_at)),
                payload.usage_reported === false ? 'New cycle, no usage reported yet' : null,
            ];
        case 'chatgpt': {
            const extra = payload.additional?.[0];
            return [
                joinParts(formatWindow(payload.display_window_minutes), formatReset(payload.display_reset_at)),
                windowLine('5-hour', payload.session?.percent, formatResetIn(payload.session?.reset_at)),
                extra ? windowLine(String(extra.name ?? 'Model limit').slice(0, 22), extra.percent, formatReset(extra.reset_at)) : null,
            ];
        }
        case 'openrouter': {
            const remaining = formatUsd(payload.remaining_usd);
            const total = formatUsd(payload.total_credits);
            return [remaining && total ? remaining + ' left of ' + total : 'Prepaid balance'];
        }
        }
        return [];
    }

    _renderUsage() {
        if (!this._capsule || !this._usage)
            return;
        const hidden = [];
        let anyCapsule = false;
        for (const provider of this._services.AI_PROVIDERS) {
            const state = this._usage.state[provider.id];
            const payload = state.payload ?? {};
            const ok = !state.failed || state.stale;
            const capsule = this._capsuleUsage[provider.id];
            const plan = this._plans[provider.id];
            plan.row.visible = state.visible;
            if (!state.visible) {
                capsule.box.visible = false;
                if (provider.subscription && !this._usage.loading)
                    hidden.push(provider.label);
                continue;
            }

            if (provider.subscription) {
                const percent = ok ? Number(payload[provider.percentKey]) : null;
                const color = severityColor(percent, COLORS[provider.id]);
                capsule.ring.set(percent, color);
                capsule.value.text = formatPercent(percent);
                plan.ring.set(percent, color, ok ? formatPercent(percent) + '%' : '–');
            } else {
                const balance = ok ? formatUsd(payload.remaining_usd) : null;
                capsule.value.text = balance ?? '';
                plan.ring.set(null, COLORS[provider.id], balance ?? '–');
                plan.ring.value.style_class = 'isl-ring-value isl-ring-value-small';
            }
            capsule.box.visible = ok;
            capsule.box.opacity = state.stale ? 160 : 255;
            anyCapsule ||= ok;

            const lines = ok
                ? this._planDetails(provider.id, payload)
                : [provider.id === 'openrouter'
                    ? OPENROUTER_REASONS[payload.reason] ?? 'Unavailable (' + (payload.reason ?? 'unknown') + ')'
                    : 'Unavailable (' + (payload.reason ?? 'unknown') + ')'];
            const shown = lines.filter(Boolean);
            plan.lines.forEach((line, index) => {
                line.text = shown[index] ?? '';
                line.visible = index < shown.length;
                line.style_class = ok ? 'isl-plan-line' : 'isl-plan-line isl-plan-line-warn';
            });
            plan.state.text = state.stale ? 'Stale' : '';
            plan.state.visible = state.stale;
        }

        const notes = [];
        if (hidden.length > 0)
            notes.push(hidden.join(', ') + ': no active plan or login. Rechecked hourly.');
        notes.push(this._usage.loading
            ? 'Checking usage…'
            : 'Checked ' + this._usage.checkedAt.format('%H:%M') + ', every 5 minutes.');
        this._usageNote.text = notes.join('\n');
        this._right.visible = anyCapsule;
        this._right.accessible_name = 'AI usage, ' + this._services.AI_PROVIDERS
            .filter(provider => this._capsuleUsage[provider.id].box.visible)
            .map(provider => provider.label + ' ' + this._capsuleUsage[provider.id].value.text +
                (provider.subscription ? ' percent' : ''))
            .join(', ');
    }
}
