import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

// Cairo colours: `enable()` fills them from settings.json (the theme hakod
// picked, with the user's colours on top); stylesheet.css is written by hakod
// with the same colours. ALERTS: the tint thresholds, null when off.
let COLORS = {};
let ALERTS = null;
const COLOR_DEFAULTS = {
    bg: '#111318',
    hover: '#22252c',
    text: '#f2f3f5',
    cpu: '#6ed8ff',
    memory: '#b8a0ff',
    gpu: '#ff8b6a',
    network: '#72e2ae',
    disk: '#f4c96b',
    claude: '#df8a68',
    grok: '#63d7fa',
    chatgpt: '#6fdaa9',
    warn: '#f6c85f',
    crit: '#ff756b',
    track: '#ffffff',
};
const LINE_CAP_ROUND = 1;

function hexToRgb(hex) {
    const value = parseInt(String(hex).slice(1), 16);
    return [(value >> 16 & 255) / 255, (value >> 8 & 255) / 255, (value & 255) / 255];
}

// Accents are unrestricted for graphics. Text must also work on hover/focus.
function textColor(accent, colors = COLORS) {
    const luminance = hex => {
        const [r, g, b] = hexToRgb(hex).map(c =>
            c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
        return 0.2126 * r + 0.7152 * g + 0.0722 * b;
    };
    const fg = luminance(accent);
    for (const background of [colors.bg, colors.hover]) {
        const bg = luminance(background);
        if ((Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05) < 4.5)
            return colors.text;
    }
    return accent;
}

function severityColor(percent, base) {
    if (ALERTS && percent >= ALERTS.crit)
        return COLORS.crit;
    if (ALERTS && percent >= ALERTS.warn)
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
    if (!Number.isFinite(ms) || ms <= 0)
        return null;
    if (ms < 36e5)
        return 'resets in <1h';
    const hours = Math.ceil(ms / 36e5);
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

function sparkline(width, height, getSeries, domain) {
    const area = new St.DrawingArea({style_class: 'isl-spark'});
    area.set_size(width, height);
    area.connect('repaint', a => paintSeries(a, getSeries(), domain));
    return area;
}

function roundedRect(cr, x, y, width, height, radius) {
    const r = Math.min(radius, width / 2, height / 2);
    cr.newSubPath();
    cr.arc(x + width - r, y + r, r, -Math.PI / 2, 0);
    cr.arc(x + width - r, y + height - r, r, 0, Math.PI / 2);
    cr.arc(x + r, y + height - r, r, Math.PI / 2, Math.PI);
    cr.arc(x + r, y + r, r, Math.PI, 1.5 * Math.PI);
    cr.closePath();
}

// A level bar. Any reading above zero fills at least one bar-thickness, so
// a low value still shows.
function paintBar(area, percent, color, vertical) {
    const cr = area.get_context();
    const [width, height] = area.get_surface_size();
    const radius = Math.min(width, height) / 2;
    const [tr, tg, tb] = hexToRgb(COLORS.track);
    cr.setSourceRGBA(tr, tg, tb, 0.13);
    roundedRect(cr, 0, 0, width, height, radius);
    cr.fill();
    if (percent > 0) {
        const share = Math.min(percent, 100) / 100;
        const [r, g, b] = hexToRgb(color);
        cr.setSourceRGBA(r, g, b, 1);
        if (vertical) {
            const fill = Math.max(width, height * share);
            roundedRect(cr, 0, height - fill, width, fill, radius);
        } else {
            roundedRect(cr, 0, 0, Math.max(height, width * share), height, radius);
        }
        cr.fill();
    }
    cr.$dispose();
}

class Bar {
    constructor(width, height, {vertical = false} = {}) {
        this._percent = null;
        this._color = '#ffffff';
        this.actor = new St.DrawingArea({y_align: Clutter.ActorAlign.CENTER, x_align: Clutter.ActorAlign.CENTER});
        this.actor.set_size(width, height);
        this.actor.connect('repaint', area => paintBar(area, this._percent, this._color, vertical));
    }

    set(percent, color) {
        this._percent = percent;
        this._color = color;
        this.actor.queue_repaint();
    }
}

// A percent label, tinted once the reading needs attention.
function setValue(actor, percent, color, suffix = '') {
    actor.text = formatPercent(percent) + (Number.isFinite(percent) ? suffix : '');
    actor.set_style(ALERTS && percent >= ALERTS.warn ? 'color: ' + textColor(color) + ';' : null);
}

// ---------------------------------------------------------------- layouts

// Capsule metrics: {actor, set(percent, color)}, built after COLORS is set.
// `name` and `key` (the COLORS entry) are for layouts that print a name.

function ringMetric() {
    const ring = new Ring(16, 2.5);
    const value = label('–', 'isl-metric-value');
    const actor = hbox('isl-metric');
    actor.add_child(ring.actor);
    actor.add_child(value);
    return {actor, set: (percent, color) => {
        ring.set(percent, color);
        setValue(value, percent, color);
    }};
}

function underlineMetric() {
    const bar = new Bar(20, 3);
    const value = label('–', 'isl-metric-value', {x_align: Clutter.ActorAlign.CENTER});
    const actor = vbox('isl-metric isl-metric-stacked', {y_align: Clutter.ActorAlign.CENTER});
    actor.add_child(value);
    actor.add_child(bar.actor);
    return {actor, set: (percent, color) => {
        bar.set(percent, color);
        setValue(value, percent, color);
    }};
}

function textMetric(name, key) {
    const actor = hbox('isl-metric');
    actor.add_child(label(name, 'isl-metric-name', {style: 'color: ' + textColor(COLORS[key]) + ';'}));
    const value = label('–', 'isl-metric-value');
    actor.add_child(value);
    return {actor, set: (percent, color) => setValue(value, percent, color)};
}

function pillarMetric() {
    const bar = new Bar(6, 18, {vertical: true});
    const actor = hbox('isl-metric', {y_align: Clutter.ActorAlign.CENTER});
    actor.add_child(bar.actor);
    return {actor, set: (percent, color) => bar.set(percent, color)};
}

// The same readings, arranged differently: the capsule's metric and whether
// the clock leads, and the sheet's builder (an Island method). Ids match
// hako_core::topbar::LAYOUTS; an unknown id falls back to the first.
const LAYOUTS = {
    island: {metric: ringMetric, clockFirst: false, sheet: '_sheetColumns'},
    meters: {metric: underlineMetric, clockFirst: false, sheet: '_sheetList'},
    ticker: {metric: textMetric, clockFirst: true, sheet: '_sheetTable'},
    pillars: {metric: pillarMetric, clockFirst: false, sheet: '_sheetBoard'},
};

const SYSTEM_METRICS = [['cpu', 'CPU'], ['memory', 'RAM'], ['gpu', 'GPU']];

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
        ALERTS = this._settings.alerts
            ? {warn: this._settings.warn_at, crit: this._settings.crit_at}
            : null;
        this._layoutId = Object.hasOwn(LAYOUTS, this._settings.layout) ? this._settings.layout : 'island';
        this._layout = LAYOUTS[this._layoutId];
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
        this._capsule = hbox('isl-capsule isl-layout-' + this._layoutId, {y_align: Clutter.ActorAlign.CENTER});
        const metric = this._layout.metric;

        const left = hbox('isl-part-box');
        this._capsuleSystem = {};
        for (const [key, name] of SYSTEM_METRICS) {
            const m = metric(name, key);
            left.add_child(m.actor);
            this._capsuleSystem[key] = m;
        }
        this._capsuleSystem.cpu.actor.visible = this._settings.cpu;
        this._capsuleSystem.memory.actor.visible = this._settings.memory;
        this._capsuleSystem.gpu.actor.visible = this._settings.gpu && this._system.gpuAvailable;
        this._hasSystem = Object.values(this._capsuleSystem).some(m => m.actor.visible);
        if (!this._hasSystem)
            left.add_child(label('hako', 'isl-metric-value'));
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
            const m = metric(provider.label, provider.id);
            right.add_child(m.actor);
            this._capsuleUsage[provider.id] = m;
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
        let clock = null;
        if (this._dateContainer?.get_parent() === centerBox) {
            index = centerBox.get_children().indexOf(this._dateContainer);
            centerBox.remove_child(this._dateContainer);
            clock = this._dateContainer;
        }
        const order = this._layout.clockFirst
            ? [clock, this._left, this._right]
            : [this._left, clock, this._right];
        for (const actor of order.filter(Boolean))
            this._capsule.add_child(actor);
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
    //
    // Each layout's builder returns the sheet's content and fills the same
    // handles, so rendering does not depend on the layout:
    //   _sheetMeters: cpu / memory / gpu / disk, {set(percent, color)}
    //   _memoryDetail, _gpuDetail, _networkDetail, _diskDetail: labels
    //   _gpuParts: actors hidden without a GPU; _sparks: charts to repaint
    //   _plans[id]: {row, meter, state, lines}; _usageNote

    _buildSheet() {
        this._sheet = new PopupMenu.PopupMenu(this._capsule, 0.5, St.Side.TOP);
        this._sheet.actor.add_style_class_name('panel-menu');
        this._sheet.actor.add_style_class_name('isl-sheet');
        this._sheet.actor.add_style_class_name('isl-layout-' + this._layoutId);
        Main.uiGroup.add_child(this._sheet.actor);
        this._sheet.actor.hide();
        Main.panel.menuManager.addMenu(this._sheet);

        this._sheetMeters = {};
        this._gpuParts = [];
        this._sparks = [];
        this._plans = {};
        this._memoryDetail = ellipsized('', 'isl-detail');
        this._gpuDetail = ellipsized('', 'isl-detail');
        this._networkDetail = label('', 'isl-row-value');
        this._diskDetail = ellipsized('', 'isl-detail');

        const item = new PopupMenu.PopupBaseMenuItem({reactive: false, can_focus: false});
        item.add_style_class_name('isl-sheet-item');
        item.add_child(this[this._layout.sheet]());
        for (const actor of this._gpuParts)
            actor.visible = this._system.gpuAvailable;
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

    _usageTitle() {
        return this._columnTitle('AI plans', iconButton('view-refresh-symbolic', 'isl-icon-btn',
            'Refresh usage now', () => this._usage.refresh(true)));
    }

    _usageNoteLabel(width) {
        this._usageNote = new St.Label({style_class: 'isl-note'});
        this._usageNote.clutter_text.line_wrap = true;
        this._usageNote.set_width(width);
        return this._usageNote;
    }

    _row(name, valueActor) {
        const row = hbox('isl-row');
        row.add_child(label(name, 'isl-row-name', {x_expand: true}));
        if (valueActor)
            row.add_child(valueActor);
        return row;
    }

    _spark(width, height, getSeries) {
        const area = sparkline(width, height, getSeries, this._services.HISTORY_SAMPLES);
        this._sparks.push(area);
        return area;
    }

    _loadSeries() {
        const history = this._system.history;
        return () => [
            {values: history.cpu.values(), color: COLORS.cpu, max: 100},
            {values: history.memory.values(), color: COLORS.memory, max: 100, alpha: 0.8},
            {values: this._system.gpuAvailable ? history.gpu.values() : [], color: COLORS.gpu, max: 100, alpha: 0.8},
        ];
    }

    _traceSeries(key) {
        const history = this._system.history;
        return () => [{values: history[key].values(), color: COLORS[key], max: 100, fill: true}];
    }

    _networkSeries() {
        const history = this._system.history;
        return () => {
            const down = history.down.values();
            const up = history.up.values();
            const max = Math.max(1, ...down, ...up);
            return [
                {values: down, color: COLORS.network, max, fill: true},
                {values: up, color: COLORS.network, max, alpha: 0.6, dashed: true, lineWidth: 1.2},
            ];
        };
    }

    // Name, Stale chip and up to four detail lines of one plan.
    _planLines(text, count, width, wrap) {
        return Array.from({length: count}, () => {
            const line = new St.Label({style_class: 'isl-plan-line', visible: false});
            if (wrap)
                line.clutter_text.line_wrap = true;
            else
                line.clutter_text.ellipsize = Pango.EllipsizeMode.END;
            line.set_width(width);
            text.add_child(line);
            return line;
        });
    }

    _planHead(provider, ...extras) {
        const head = hbox('isl-plan-head');
        head.add_child(label(provider.label, 'isl-plan-name', {x_expand: extras.length > 0}));
        const state = label('', 'isl-chip', {visible: false});
        head.add_child(state);
        for (const extra of extras)
            head.add_child(extra);
        return {head, state};
    }

    // Island: two columns, big rings, a combined load chart.
    _sheetColumns() {
        const grid = hbox('isl-sheet-grid', {x_expand: true});
        const column = vbox('isl-col isl-col-system');
        column.add_child(this._columnTitle('System'));
        const rings = hbox('isl-big-rings');
        for (const [key, name] of SYSTEM_METRICS) {
            const ring = new Ring(52, 4, {withValue: true});
            const box = vbox('isl-big-ring');
            box.add_child(ring.actor);
            box.add_child(label(name, 'isl-caption', {x_align: Clutter.ActorAlign.CENTER}));
            rings.add_child(box);
            this._sheetMeters[key] = {set: (percent, color) => ring.set(percent, color, formatPercent(percent))};
            if (key === 'gpu')
                this._gpuParts.push(box);
        }
        column.add_child(rings);

        const memory = hbox('isl-line');
        memory.add_child(label('RAM', 'isl-detail'));
        memory.add_child(this._memoryDetail);
        column.add_child(memory);
        column.add_child(this._gpuDetail);
        this._gpuParts.push(this._gpuDetail);

        column.add_child(this._row('Last 5 minutes', null));
        column.add_child(this._spark(220, 40, this._loadSeries()));
        column.add_child(this._row('Network', this._networkDetail));
        column.add_child(this._spark(220, 32, this._networkSeries()));
        this._diskDetail.add_style_class_name('isl-mono');
        column.add_child(this._row('Disk', this._diskDetail));
        const disk = new Bar(220, 4);
        column.add_child(disk.actor);
        this._sheetMeters.disk = disk;
        grid.add_child(column);

        if (this._usage) {
            const usage = vbox('isl-col isl-col-usage');
            usage.add_child(this._usageTitle());
            for (const provider of this._services.AI_PROVIDERS) {
                const row = hbox('isl-plan', {visible: false});
                const ring = new Ring(46, 4, {withValue: true});
                row.add_child(ring.actor);
                const text = vbox('isl-plan-text', {x_expand: true, y_align: Clutter.ActorAlign.CENTER});
                const {head, state} = this._planHead(provider);
                text.add_child(head);
                const lines = this._planLines(text, 4, 170, true);
                row.add_child(text);
                usage.add_child(row);
                const meter = {set: (percent, color) =>
                    ring.set(percent, color, Number.isFinite(percent) ? formatPercent(percent) + '%' : '–')};
                this._plans[provider.id] = {row, meter, state, lines};
            }
            usage.add_child(this._usageNoteLabel(230));
            grid.add_child(usage);
        }
        return grid;
    }

    // Meters: one column of labelled level bars, top to bottom.
    _sheetList() {
        const width = 300;
        const column = vbox('isl-col isl-col-list');
        column.add_child(this._columnTitle('System'));
        const meterRow = (name, detail) => {
            const box = vbox('isl-meter');
            const head = hbox('isl-meter-head');
            head.add_child(label(name, 'isl-meter-name'));
            const filler = detail ?? new St.Widget();
            filler.x_expand = true;
            head.add_child(filler);
            const value = label('–', 'isl-meter-value');
            head.add_child(value);
            box.add_child(head);
            const bar = new Bar(width, 5);
            box.add_child(bar.actor);
            column.add_child(box);
            return {box, set: (percent, color) => {
                bar.set(percent, color);
                setValue(value, percent, color, '%');
            }};
        };
        this._sheetMeters.cpu = meterRow('CPU', null);
        this._sheetMeters.memory = meterRow('RAM', this._memoryDetail);
        this._sheetMeters.gpu = meterRow('GPU', this._gpuDetail);
        this._gpuParts.push(this._sheetMeters.gpu.box);
        this._sheetMeters.disk = meterRow('Disk', this._diskDetail);

        column.add_child(this._row('Last 5 minutes', null));
        column.add_child(this._spark(width, 44, this._loadSeries()));
        column.add_child(this._row('Network', this._networkDetail));
        column.add_child(this._spark(width, 30, this._networkSeries()));

        if (this._usage) {
            const usage = vbox('isl-col isl-list-usage');
            usage.add_child(this._usageTitle());
            for (const provider of this._services.AI_PROVIDERS) {
                const row = vbox('isl-meter', {visible: false});
                const value = label('–', 'isl-meter-value');
                const {head, state} = this._planHead(provider, value);
                row.add_child(head);
                const bar = new Bar(width, 5);
                row.add_child(bar.actor);
                const lines = this._planLines(row, 4, width, true);
                usage.add_child(row);
                const meter = {set: (percent, color) => {
                    bar.set(percent, color);
                    setValue(value, percent, color, '%');
                }};
                this._plans[provider.id] = {row, meter, state, lines};
            }
            usage.add_child(this._usageNoteLabel(width));
            column.add_child(usage);
        }
        return column;
    }

    // Ticker: a dense table, one line per reading with its own 5-minute trace.
    _sheetTable() {
        const table = vbox('isl-table');
        const tableRow = (name, key, graphic, detail) => {
            const row = hbox('isl-trow');
            row.add_child(label(name, 'isl-tname', {style: 'color: ' + textColor(COLORS[key]) + ';'}));
            const value = label('', 'isl-tvalue');
            row.add_child(value);
            row.add_child(graphic);
            const cell = vbox('isl-tdetail', {x_expand: true, y_align: Clutter.ActorAlign.CENTER});
            if (detail)
                cell.add_child(detail);
            row.add_child(cell);
            table.add_child(row);
            return {row, value, cell};
        };
        for (const [key, name] of SYSTEM_METRICS) {
            const detail = {memory: this._memoryDetail, gpu: this._gpuDetail}[key] ?? null;
            const {row, value} = tableRow(name, key, this._spark(120, 20, this._traceSeries(key)), detail);
            this._sheetMeters[key] = {set: (percent, color) => setValue(value, percent, color, '%')};
            if (key === 'gpu')
                this._gpuParts.push(row);
        }
        tableRow('Net', 'network', this._spark(120, 20, this._networkSeries()), this._networkDetail);
        const disk = new Bar(120, 4);
        const diskRow = tableRow('Disk', 'disk', disk.actor, this._diskDetail);
        this._sheetMeters.disk = {set: (percent, color) => {
            disk.set(percent, color);
            setValue(diskRow.value, percent, color, '%');
        }};

        if (this._usage) {
            const head = this._usageTitle();
            head.add_style_class_name('isl-table-head');
            table.add_child(head);
            for (const provider of this._services.AI_PROVIDERS) {
                const bar = new Bar(120, 4);
                const {row, value, cell} = tableRow(provider.label, provider.id, bar.actor, null);
                row.visible = false;
                const state = label('', 'isl-chip', {visible: false});
                row.add_child(state);
                const lines = this._planLines(cell, 3, 200, false);
                const meter = {set: (percent, color) => {
                    bar.set(percent, color);
                    setValue(value, percent, color, '%');
                }};
                this._plans[provider.id] = {row, meter, state, lines};
            }
            table.add_child(this._usageNoteLabel(450));
        }
        return table;
    }

    // Pillars: a board of large numbers, one cell per reading.
    _sheetBoard() {
        const board = vbox('isl-board');
        const cell = (name, key, width) => {
            const box = vbox('isl-cell');
            box.set_width(width);
            const head = hbox('isl-cell-head');
            head.add_child(label(name, 'isl-cell-name', {x_expand: true}));
            box.add_child(head);
            const value = label('–', 'isl-big', {x_align: Clutter.ActorAlign.START});
            box.add_child(value);
            const set = (percent, color) => {
                value.text = Number.isFinite(percent) ? formatPercent(percent) + '%' : '–';
                value.set_style('color: ' + textColor(Number.isFinite(percent) ? color : COLORS[key]) + ';');
            };
            return {box, head, set};
        };

        board.add_child(this._columnTitle('System'));
        const system = hbox('isl-board-row');
        for (const [key, name] of [...SYSTEM_METRICS, ['disk', 'Disk']]) {
            const c = cell(name, key, 96);
            if (key === 'disk') {
                const bar = new Bar(96, 4);
                c.box.add_child(bar.actor);
                c.box.add_child(this._diskDetail);
                this._sheetMeters.disk = {set: (percent, color) => {
                    c.set(percent, color);
                    bar.set(percent, color);
                }};
            } else {
                c.box.add_child(this._spark(96, 22, this._traceSeries(key)));
                this._sheetMeters[key] = c;
            }
            const detail = {memory: this._memoryDetail, gpu: this._gpuDetail}[key];
            if (detail) {
                // Narrow cells: let the GPU name wrap instead of cutting it.
                detail.clutter_text.ellipsize = Pango.EllipsizeMode.NONE;
                detail.clutter_text.line_wrap = true;
                c.box.add_child(detail);
            }
            if (key === 'gpu')
                this._gpuParts.push(c.box);
            system.add_child(c.box);
        }
        board.add_child(system);
        board.add_child(this._row('Network', this._networkDetail));
        board.add_child(this._spark(432, 30, this._networkSeries()));

        if (this._usage) {
            board.add_child(this._usageTitle());
            const plans = hbox('isl-board-row');
            for (const provider of this._services.AI_PROVIDERS) {
                const c = cell(provider.label, provider.id, 132);
                c.box.visible = false;
                const state = label('', 'isl-chip', {visible: false});
                c.head.add_child(state);
                const lines = this._planLines(c.box, 3, 132, true);
                plans.add_child(c.box);
                this._plans[provider.id] = {row: c.box, meter: c, state, lines};
            }
            board.add_child(plans);
            board.add_child(this._usageNoteLabel(432));
        }
        return board;
    }

    // ---- rendering

    _renderSystem() {
        if (!this._capsule)
            return;
        const {cpu, memory, gpu, network, disk} = this._system.state;
        const values = {cpu, memory: memory?.percent ?? null, gpu: gpu?.percent ?? null};
        const open = this._sheet?.isOpen;
        for (const [key] of SYSTEM_METRICS) {
            const percent = values[key];
            const color = severityColor(percent, COLORS[key]);
            this._capsuleSystem[key].set(percent, color);
            if (open)
                this._sheetMeters[key].set(percent, color);
        }
        this._left.accessible_name = 'System status, CPU ' + formatPercent(cpu) +
            ' percent, RAM ' + formatPercent(values.memory) + ' percent' +
            (this._system.gpuAvailable ? ', GPU ' + formatPercent(values.gpu) + ' percent' : '');
        if (!open)
            return;

        if (memory)
            this._memoryDetail.text = formatGiB(memory.usedBytes) + ' of ' + formatGiB(memory.totalBytes) + ' GiB';
        if (gpu) {
            const vram = gpu.memoryUsedBytes !== null && gpu.memoryTotalBytes !== null
                ? formatGiB(gpu.memoryUsedBytes) + ' of ' + formatGiB(gpu.memoryTotalBytes) + ' GiB'
                : null;
            this._gpuDetail.text = joinParts(gpu.name, vram);
        } else if (this._system.gpuAvailable) {
            this._gpuDetail.text = 'GPU reading unavailable';
        }
        this._networkDetail.text = network ? '↓' + formatRate(network.down) + '  ↑' + formatRate(network.up) + ' /s' : '–';
        if (disk) {
            this._diskDetail.text = formatStorage(disk.usedBytes) + ' of ' + formatStorage(disk.totalBytes);
            this._sheetMeters.disk.set(disk.percent, severityColor(disk.percent, COLORS.disk));
        }
        for (const spark of this._sparks)
            spark.queue_repaint();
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
                payload.usage_reported === false ? 'Calculated from credits' : null,
                payload.reason === 'usage_unknown' ? 'Usage unknown' : null,
            ];
        case 'chatgpt': {
            const extra = payload.additional?.[0];
            return [
                joinParts(formatWindow(payload.display_window_minutes), formatReset(payload.display_reset_at)),
                windowLine('5-hour', payload.session?.percent, formatResetIn(payload.session?.reset_at)),
                extra ? windowLine(String(extra.name ?? 'Model limit').slice(0, 22), extra.percent, formatReset(extra.reset_at)) : null,
            ];
        }
        }
        return [];
    }

    _renderUsage() {
        if (!this._capsule || !this._usage)
            return;
        const inactive = [];
        const failed = [];
        const spoken = [];
        for (const provider of this._services.AI_PROVIDERS) {
            const state = this._usage.state[provider.id];
            const payload = state.payload ?? {};
            const ok = !state.failed || state.stale;
            const capsule = this._capsuleUsage[provider.id];
            const plan = this._plans[provider.id];
            if (state.inactive)
                inactive.push(provider.label);
            else if (state.failed && payload.reason !== 'usage_unknown')
                failed.push(provider.label);
            plan.row.visible = state.visible;
            if (!state.visible) {
                capsule.actor.visible = false;
                continue;
            }

            const percent = ok ? Number(payload[provider.percentKey]) : null;
            const color = severityColor(percent, COLORS[provider.id]);
            capsule.set(percent, color);
            plan.meter.set(percent, color);
            capsule.actor.visible = ok && this._settings[provider.id];
            if (this._layoutId === 'pillars')
                capsule.actor.opacity = state.stale ? 160 : 255;
            else
                capsule.actor.set_style(state.stale ? 'font-style: italic;' : null);
            if (capsule.actor.visible)
                spoken.push(provider.label + ' ' + formatPercent(percent) + ' percent' + (state.stale ? ', stale' : ''));

            const lines = ok || payload.reason === 'usage_unknown'
                ? this._planDetails(provider.id, payload)
                : ['Unavailable (' + (payload.reason ?? 'unknown') + ')'];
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
        if (inactive.length > 0)
            notes.push(inactive.join(', ') + ': no active plan or login. Checked again on login, daily or with Refresh.');
        if (this._usage.loading)
            notes.push('Checking usage…');
        else if (failed.length > 0)
            notes.push(failed.join(', ') + ': usage check failed. Retrying in 5 minutes, or use Refresh now.');
        else if (inactive.length < this._services.AI_PROVIDERS.length)
            notes.push('Active plans checked ' + this._usage.checkedAt.format('%H:%M') + ', every 5 minutes.');
        this._usageNote.text = notes.join('\n');
        this._right.visible = spoken.length > 0;
        this._left.visible = this._hasSystem || !this._right.visible;
        this._right.accessible_name = 'AI usage, ' + spoken.join(', ');
    }
}
