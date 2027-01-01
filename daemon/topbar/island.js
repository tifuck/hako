import Cairo from 'cairo';
import Clutter from 'gi://Clutter';
import GLib from 'gi://GLib';
import Pango from 'gi://Pango';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';

// Cairo colours: `enable()` fills them from settings.json (the theme hakod
// picked, with the user's colours on top); stylesheet.css uses the same colours.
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
let COLORS = COLOR_DEFAULTS;
let ALERTS = null;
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
    for (const background of [colors.bg, colors.hover, colors.raised ?? colors.bg]) {
        const bg = luminance(background);
        if ((Math.max(fg, bg) + 0.05) / (Math.min(fg, bg) + 0.05) < 4.5)
            return colors.text;
    }
    return accent;
}

// Test the displayed number, not the fractional sample. Keep the latter for
// the dial and level geometry, including tiny but non-zero readings.
function reading(key, percent) {
    const rule = ALERTS?.alert_rules?.[key] ?? ALERTS;
    const rounded = Math.round(percent);
    let level = null;
    if (rule && rule.enabled !== false && Number.isFinite(percent)) {
        if (rounded >= rule.crit_at)
            level = 'crit';
        else if (rounded >= rule.warn_at)
            level = 'warn';
    }
    return {percent, level, color: COLORS[level ?? key]};
}

function spokenReading(name, {percent, level}) {
    if (!Number.isFinite(percent))
        return name + ' unavailable';
    const alert = level === 'crit' ? ', critical' : level ? ', warning' : '';
    return name + ' ' + formatPercent(percent) + ' percent' + alert;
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
    const actor = new St.Label({text, style_class: styleClass, y_align: Clutter.ActorAlign.CENTER, ...props});
    actor.clutter_text.ellipsize = Pango.EllipsizeMode.NONE;
    return actor;
}

function wrapped(styleClass) {
    const actor = label('', styleClass, {x_expand: true});
    actor.clutter_text.line_wrap = true;
    actor.clutter_text.line_wrap_mode = Pango.WrapMode.WORD_CHAR;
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
        child: new St.Icon({icon_name: iconName, icon_size: 16}),
    });
    actor.connect('clicked', () => {
        onClick();
        return Clutter.EVENT_STOP;
    });
    return actor;
}

// ---------------------------------------------------------------- drawing

// Size through St so drawings scale with the panel. Width zero follows the
// available space in a sheet row, rather than assuming a particular font.
function drawing(width, height, paint) {
    const area = new St.DrawingArea({
        style: (width ? 'width: ' + width + 'px; ' : '') + 'height: ' + height + 'px;',
        x_expand: !width,
        x_align: width ? Clutter.ActorAlign.CENTER : Clutter.ActorAlign.FILL,
        y_align: Clutter.ActorAlign.CENTER,
    });
    area.connect('repaint', actor => {
        const cr = actor.get_context();
        const [w, h] = actor.get_surface_size();
        try {
            if (w > 0 && h > 0)
                paint(cr, w, h, h / height);
        } finally {
            cr.$dispose();
        }
    });
    return area;
}

function ring(size, thickness) {
    let sample = {};
    const actor = drawing(size, size, (cr, width, height, scale) => {
        const radius = (Math.min(width, height) - thickness * scale - 1) / 2;
        if (radius <= 0)
            return;
        cr.setLineWidth(thickness * scale);
        cr.setLineCap(LINE_CAP_ROUND);
        cr.setSourceRGBA(...hexToRgb(COLORS.track), 0.13);
        cr.arc(width / 2, height / 2, radius, 0, 2 * Math.PI);
        cr.stroke();
        if (sample.percent > 0) {
            const start = -Math.PI / 2;
            cr.setSourceRGBA(...hexToRgb(sample.color), 1);
            cr.arc(width / 2, height / 2, radius, start, start + 2 * Math.PI * Math.min(sample.percent, 100) / 100);
            cr.stroke();
        }
    });
    return {actor, set(next) { sample = next; actor.queue_repaint(); }};
}

// Sheet traces share a fixed 5-minute domain. The little panel waveform
// shows the most recent samples only; both end at the current reading.
function sparkline(width, height, getSeries, domain, fill) {
    return drawing(width, height, (cr, w, h, scale) => {
        const pad = 2.5 * scale;
        const step = (w - pad * 2) / Math.max(1, domain - 1);
        cr.setLineWidth(scale);
        cr.setSourceRGBA(...hexToRgb(COLORS.track), 0.09);
        for (const y of height >= 36 ? [pad, h / 2, h - pad] : [h - pad]) {
            cr.moveTo(0, y);
            cr.lineTo(w, y);
        }
        cr.stroke();
        cr.setLineCap(LINE_CAP_ROUND);
        cr.setLineJoin(1);
        for (const series of getSeries()) {
            const values = series.values;
            if (!values.length)
                continue;
            const x0 = w - pad - (values.length - 1) * step;
            const rgb = hexToRgb(series.color);
            let y;
            values.forEach((value, i) => {
                y = h - pad - Math.min(1, value / series.max) * (h - pad * 2);
                if (i === 0)
                    cr.moveTo(x0, y);
                else
                    cr.lineTo(x0 + i * step, y);
            });
            cr.setSourceRGBA(...rgb, series.dashed ? 0.7 : 1);
            cr.setLineWidth((height >= 36 ? 1.8 : 1.4) * scale);
            cr.setDash(series.dashed ? [3 * scale, 3 * scale] : [], 0);
            cr.strokePreserve();
            if (fill) {
                const gradient = new Cairo.LinearGradient(0, 0, 0, h);
                gradient.addColorStopRGBA(0, ...rgb, series.dashed ? 0.12 : 0.36);
                gradient.addColorStopRGBA(1, ...rgb, 0.04);
                cr.setSource(gradient);
                cr.lineTo(w - pad, h);
                cr.lineTo(x0, h);
                cr.closePath();
                cr.fill();
            } else {
                cr.newPath();
            }
            cr.setSourceRGBA(...rgb, 1);
            cr.arc(w - pad, y, (height >= 36 ? 2.4 : 1.7) * scale, 0, Math.PI * 2);
            cr.fill();
        }
    });
}

// The unlit LEDs retain a hint of the channel colour even at zero load.
function bar(width, height, {vertical = false, segments = 0} = {}) {
    let sample = {};
    const actor = drawing(width, height, (cr, w, h, scale) => {
        const share = Math.min(sample.percent, 100) / 100;
        if (segments) {
            const gap = Math.min(2 * scale, w / segments / 3);
            const step = (w + gap) / segments;
            const lit = share > 0 ? Math.max(1, Math.round(segments * share)) : 0;
            const rgb = hexToRgb(sample.color ?? COLORS.track);
            for (let i = 0; i < segments; i++) {
                cr.setSourceRGBA(...rgb, i < lit ? 1 : 0.21);
                cr.rectangle(i * step, 0, step - gap, h);
                cr.fill();
            }
            return;
        }
        const thickness = Math.min(w, h);
        const radius = thickness / 2;
        const stroke = fraction => {
            if (vertical) {
                cr.moveTo(w / 2, h - radius);
                cr.lineTo(w / 2, h - radius - (h - thickness) * fraction);
            } else {
                cr.moveTo(radius, h / 2);
                cr.lineTo(radius + (w - thickness) * fraction, h / 2);
            }
            cr.stroke();
        };
        cr.setLineWidth(thickness);
        cr.setLineCap(LINE_CAP_ROUND);
        cr.setSourceRGBA(...hexToRgb(COLORS.track), 0.13);
        stroke(1);
        if (share > 0) {
            cr.setSourceRGBA(...hexToRgb(sample.color), 1);
            stroke(share);
        }
    });
    return {actor, set(next) { sample = next; actor.queue_repaint(); }};
}

// When an alert colour can't carry text, a non-colour cue survives the
// contrast fallback. This also applies to secondary limits in a plan.
function alertMark(sample) {
    if (!sample?.level || textColor(sample.color) === sample.color)
        return '';
    return sample.level === 'crit' ? '!!' : '!';
}

function setText(actor, text, sample, tint = false) {
    actor.text = alertMark(sample) + text;
    actor.style = sample?.level || tint ? 'color: ' + textColor(sample.color) + ';' : null;
}

function valueMeter(value, graphic, suffix = '%', tint = false) {
    return {set(sample) {
        graphic?.set(sample);
        const text = Number.isFinite(sample.percent) ? formatPercent(sample.percent) + suffix : '–';
        setText(value, text, sample, tint);
    }};
}

// ---------------------------------------------------------------- layouts

function numberMetric(graphic, stacked = false) {
    const actor = stacked ? vbox('isl-metric isl-metric-stacked', {y_align: Clutter.ActorAlign.CENTER}) : hbox('isl-metric');
    const value = label('–', 'isl-metric-value', {x_align: Clutter.ActorAlign.CENTER});
    for (const child of stacked ? [value, graphic.actor] : [graphic.actor, value])
        actor.add_child(child);
    return {actor, ...valueMeter(value, graphic, '')};
}

function accentStyle(color) {
    const text = textColor(color);
    const marker = text === color ? '' : ' border-left: 3px solid ' + color + '; padding-left: 4px;';
    return 'color: ' + text + ';' + marker;
}

function textMetric(name, key) {
    const actor = hbox('isl-metric');
    actor.add_child(label(name, 'isl-metric-name', {style: accentStyle(COLORS[key])}));
    const value = label('–', 'isl-metric-value');
    actor.add_child(value);
    return {actor, ...valueMeter(value, null, '')};
}

function levelMetric(graphic) {
    const actor = hbox('isl-metric');
    const mark = label('', 'isl-metric-value', {visible: false});
    actor.add_child(graphic.actor);
    actor.add_child(mark);
    return {actor, set(sample) {
        graphic.set(sample);
        mark.text = alertMark(sample);
        mark.visible = !!mark.text;
    }};
}

function pulseMetric(_name, _key, history, chart) {
    if (!history)
        return numberMetric(bar(19, 4));
    const samples = 18;
    let color;
    const actor = sparkline(34, 16, () => [{values: history.values().slice(-samples), color, max: 100}],
        samples, chart !== 'line');
    return numberMetric({actor, set(sample) { color = sample.color; actor.queue_repaint(); }});
}

// Bar and sheet can be selected independently. Ids match hako_core::topbar::LAYOUTS.
const LAYOUTS = {
    island: {metric: () => numberMetric(ring(16, 2.5)), sheet: '_sheetColumns', area: false},
    meters: {metric: () => numberMetric(bar(22, 3), true), sheet: '_sheetList', area: true},
    ticker: {metric: textMetric, sheet: '_sheetTable', area: false},
    pillars: {metric: () => levelMetric(bar(6, 17, {vertical: true})), sheet: '_sheetBoard', area: true},
    pulse: {metric: pulseMetric, sheet: '_sheetPulse', area: true},
    segments: {metric: () => levelMetric(bar(35, 11, {segments: 8})), sheet: '_sheetConsole', area: false},
};

const SYSTEM_METRICS = [['cpu', 'CPU'], ['memory', 'RAM'], ['gpu', 'GPU']];
const LEVELS = [...SYSTEM_METRICS, ['disk', 'Disk']];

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
        ALERTS = this._settings.alerts ? this._settings : null;
        const {layout, sheet} = this._settings;
        this._layoutId = Object.hasOwn(LAYOUTS, layout) ? layout : 'island';
        this._layout = LAYOUTS[this._layoutId];
        this._sheetId = Object.hasOwn(LAYOUTS, sheet) ? sheet : this._layoutId;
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
        for (const [key, name] of LEVELS) {
            if (!this._settings[key] || (key === 'gpu' && !this._system.gpuAvailable))
                continue;
            const m = metric(name, key, this._system.history[key], this._settings.chart);
            left.add_child(m.actor);
            this._capsuleSystem[key] = m;
        }
        if (this._settings.network) {
            this._capsuleNetwork = label('', 'isl-metric-value', {style: accentStyle(COLORS.network)});
            left.add_child(this._capsuleNetwork);
        }
        this._hasSystem = Object.keys(this._capsuleSystem).length > 0 || !!this._settings.network;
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
        const position = this._settings.clock === 'auto'
            ? (this._layoutId === 'ticker' ? 'left' : 'center') : this._settings.clock;
        const order = [this._left, this._right];
        if (clock)
            order.splice(position === 'left' ? 0 : position === 'right' ? 2 : 1, 0, clock);
        for (const actor of order)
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
    // Each builder supplies the same meter, detail and plan handles. Only
    // build GPU rows when there is a device; the rest can use all the space.

    _buildSheet() {
        this._sheet = new PopupMenu.PopupMenu(this._capsule, 0.5, St.Side.TOP);
        this._sheet.actor.add_style_class_name('panel-menu');
        this._sheet.actor.add_style_class_name('isl-sheet');
        this._sheet.actor.add_style_class_name('isl-layout-' + this._sheetId);
        Main.uiGroup.add_child(this._sheet.actor);
        this._sheet.actor.hide();
        Main.panel.menuManager.addMenu(this._sheet);

        this._sheetMeters = {};
        this._sparks = [];
        this._plans = {};
        this._details = {memory: wrapped('isl-detail'), gpu: wrapped('isl-detail'), disk: wrapped('isl-detail')};
        this._networkDetail = label('', 'isl-row-value');
        this._levels = LEVELS.filter(([key]) => key !== 'gpu' || this._system.gpuAvailable);
        const layout = LAYOUTS[this._sheetId];
        this._fill = this._settings.chart === 'auto' ? layout.area : this._settings.chart === 'area';
        const item = new PopupMenu.PopupBaseMenuItem({reactive: false, can_focus: false});
        item.add_style_class_name('isl-sheet-item');
        item.add_child(this[layout.sheet]());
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

    _columnTitle(text, extra) {
        const row = hbox('isl-col-head');
        row.add_child(label(text, 'isl-col-title', {x_expand: true}));
        row.add_child(extra);
        return row;
    }

    _systemColumn(width) {
        const column = vbox('isl-col', {style: 'width: ' + width + 'px;'});
        column.add_child(this._columnTitle('System', label('Last 5 min', 'isl-chip')));
        return column;
    }

    _name(key, name) {
        const row = hbox('isl-key', {y_align: Clutter.ActorAlign.CENTER});
        const dot = new St.Widget({style_class: 'isl-dot', y_align: Clutter.ActorAlign.CENTER});
        if (key !== 'disk')
            dot.style = 'background-color: ' + COLORS[key] + ';';
        row.add_child(dot);
        row.add_child(label(name, 'isl-name'));
        return row;
    }

    _row(key, name, value, detail = null) {
        const row = hbox('isl-row');
        const title = this._name(key, name);
        title.x_expand = !detail || (!this._settings.details && key !== 'network');
        row.add_child(title);
        if (detail)
            row.add_child(detail);
        row.add_child(value);
        return row;
    }

    _spark(height, key = null, width = 0) {
        const history = this._system.history;
        const series = () => {
            if (key === 'network') {
                const down = history.down.values();
                const up = history.up.values();
                const max = Math.max(1, ...down, ...up);
                return [{values: down, color: COLORS.network, max},
                    {values: up, color: COLORS.network, max, dashed: true}];
            }
            const keys = key ? [key] : SYSTEM_METRICS.map(([id]) => id).filter(id => this._sheetMeters[id]);
            return keys.map(id => ({values: history[id].values(), color: COLORS[id], max: 100}));
        };
        const area = sparkline(width, height, series, this._services.HISTORY_SAMPLES, this._fill);
        this._sparks.push(area);
        return area;
    }

    _network(column, inline = false) {
        const row = this._row('network', 'Network', this._networkDetail, inline ? this._spark(24, 'network') : null);
        column.add_child(row);
        if (!inline)
            column.add_child(this._spark(38, 'network'));
    }

    _meterRow(column, key, name) {
        const row = vbox('isl-meter');
        const value = label('–', 'isl-meter-value');
        row.add_child(this._row(key, name, value, this._details[key]));
        const graphic = bar(0, 6);
        row.add_child(graphic.actor);
        this._sheetMeters[key] = valueMeter(value, graphic);
        column.add_child(row);
    }

    _dial(size) {
        const actor = new St.Widget({layout_manager: new Clutter.BinLayout(), y_align: Clutter.ActorAlign.CENTER});
        const graphic = ring(size, 5);
        actor.add_child(graphic.actor);
        const value = label('–', 'isl-ring-value', {x_align: Clutter.ActorAlign.CENTER});
        actor.add_child(value);
        return {actor, ...valueMeter(value, graphic)};
    }

    // Island: dial bank, shared load trace and a second bank for plan dials.
    _sheetColumns() {
        const column = this._systemColumn(306);
        const bank = vbox('isl-bank');
        const rings = hbox('isl-big-rings');
        for (const [key, name] of this._levels) {
            if (key === 'disk')
                continue;
            const box = vbox('isl-big-ring', {x_expand: true, x_align: Clutter.ActorAlign.CENTER});
            const dial = this._dial(70);
            box.add_child(dial.actor);
            const caption = this._name(key, name);
            caption.x_align = Clutter.ActorAlign.CENTER;
            box.add_child(caption);
            rings.add_child(box);
            this._sheetMeters[key] = dial;
        }
        bank.add_child(rings);
        bank.add_child(this._spark(58));
        column.add_child(bank);
        column.add_child(this._details.memory);
        if (this._system.gpuAvailable)
            column.add_child(this._details.gpu);
        this._network(column);
        this._meterRow(column, 'disk', 'Disk');
        return this._withUsage(column, true);
    }

    // Meters: one load chart above a continuous stack of slim levels.
    _sheetList() {
        const column = this._systemColumn(366);
        const plot = vbox('isl-bank');
        plot.add_child(this._spark(56));
        column.add_child(plot);
        for (const [key, name] of this._levels)
            this._meterRow(column, key, name);
        this._network(column, true);
        return this._withUsage(column);
    }

    // Ticker: aligned name, trace, detail and current-value columns.
    _ledgerRow(key, name, graphic, detail, value) {
        const row = hbox('isl-trow');
        const title = this._name(key, name);
        title.add_style_class_name('isl-tname');
        row.add_child(title);
        row.add_child(graphic);
        if (detail)
            row.add_child(detail);
        value.x_expand = true;
        value.x_align = Clutter.ActorAlign.END;
        row.add_child(value);
        return row;
    }

    _sheetTable() {
        const table = this._systemColumn(530);
        for (const [key, name] of this._levels) {
            const disk = key === 'disk' ? bar(126, 5) : null;
            const value = label('–', 'isl-meter-value');
            table.add_child(this._ledgerRow(key, name, disk?.actor ?? this._spark(24, key, 126), this._details[key], value));
            this._sheetMeters[key] = valueMeter(value, disk);
        }
        table.add_child(this._ledgerRow('network', 'Network', this._spark(24, 'network', 126), null, this._networkDetail));
        return this._withUsage(table);
    }

    // Pillars: large figures, individual traces and matching plan tiles.
    _sheetBoard() {
        const board = this._systemColumn(this._levels.length * 142 - 8);
        const system = hbox('isl-board-row');
        for (const [key, name] of this._levels) {
            const box = vbox('isl-cell', {style: 'width: 112px;', x_expand: true});
            box.add_child(this._name(key, name));
            const value = label('–', 'isl-big');
            box.add_child(value);
            const disk = key === 'disk' ? bar(0, 7) : null;
            box.add_child(disk?.actor ?? this._spark(30, key));
            if (this._details[key])
                box.add_child(this._details[key]);
            this._sheetMeters[key] = valueMeter(value, disk, '%', true);
            system.add_child(box);
        }
        board.add_child(system);
        this._network(board, true);
        return this._withUsage(board);
    }

    // Pulse: wide oscilloscope strips with their own live readouts.
    _sheetPulse() {
        const column = this._systemColumn(356);
        for (const [key, name] of this._levels) {
            if (key === 'disk')
                continue;
            const card = vbox('isl-wave');
            const value = label('–', 'isl-wave-value');
            card.add_child(this._row(key, name, value, this._details[key]));
            card.add_child(this._spark(50, key));
            this._sheetMeters[key] = valueMeter(value, null, '%', true);
            column.add_child(card);
        }
        this._network(column);
        this._meterRow(column, 'disk', 'Disk');
        return this._withUsage(column, true);
    }

    // Segments: each channel has an LED strip and a separate history scope.
    _sheetConsole() {
        const column = this._systemColumn(442);
        for (const [key, name] of this._levels) {
            const channel = vbox('isl-channel');
            const value = label('–', 'isl-meter-value');
            channel.add_child(this._row(key, name, value, this._details[key]));
            const strip = hbox('isl-strip');
            const leds = bar(0, 11, {segments: key === 'disk' ? 48 : 32});
            strip.add_child(leds.actor);
            if (key !== 'disk')
                strip.add_child(this._spark(20, key, 128));
            channel.add_child(strip);
            this._sheetMeters[key] = valueMeter(value, leds);
            column.add_child(channel);
        }
        this._network(column, true);
        return this._withUsage(column);
    }

    // Keep plan details in one place across all six arrangements. A side
    // column collapses below the system when there are no plans to show.
    _withUsage(column, side = false) {
        if (!this._usage)
            return column;
        const usage = vbox('isl-usage');
        usage.add_child(this._columnTitle('AI plans', iconButton('view-refresh-symbolic', 'isl-icon-btn',
            'Refresh usage now', () => this._usage.refresh(true))));
        const tiles = this._sheetId === 'pillars';
        const plans = tiles ? hbox('isl-board-row') : vbox('isl-plans');
        for (const provider of this._services.AI_PROVIDERS)
            plans.add_child(this._planRow(provider));
        usage.add_child(plans);
        this._usageNote = wrapped('isl-note');
        usage.add_child(this._usageNote);
        if (side) {
            this._dashboard = hbox('isl-dashboard');
            this._dashboard.add_child(column);
            this._dashboard.add_child(usage);
            this._sideUsage = usage;
            this._columnStyle = column.style;
            return this._dashboard;
        }
        column.add_child(usage);
        return column;
    }

    _planRow({id, label: name}) {
        const state = label('', 'isl-chip', {visible: false, x_align: Clutter.ActorAlign.START});
        const value = label('–', 'isl-meter-value');
        const linesBox = vbox('isl-plan-text', {x_expand: true, y_align: Clutter.ActorAlign.CENTER});
        let row, meter;
        if (this._sheetId === 'ticker') {
            const graphic = bar(126, 5);
            row = this._ledgerRow(id, name, graphic.actor, linesBox, value);
            linesBox.add_child(state);
            meter = valueMeter(value, graphic);
        } else {
            const head = this._row(id, name, state);
            if (this._sheetId === 'island') {
                row = hbox('isl-plan');
                meter = this._dial(60);
                row.add_child(meter.actor);
                linesBox.add_child(head);
            } else {
                const tile = this._sheetId === 'pillars';
                const segmented = this._sheetId === 'segments';
                row = vbox(tile ? 'isl-cell' : 'isl-meter', {x_expand: true});
                row.add_child(head);
                if (tile) {
                    value.add_style_class_name('isl-big');
                    row.add_child(value);
                } else {
                    head.add_child(value);
                }
                const graphic = segmented ? bar(0, 9, {segments: 48}) : bar(0, 5);
                row.add_child(graphic.actor);
                meter = valueMeter(value, graphic, '%', tile);
            }
            row.add_child(linesBox);
        }
        const lines = Array.from({length: 4}, () => {
            const line = wrapped('isl-plan-line');
            linesBox.add_child(line);
            return line;
        });
        this._plans[id] = {row, meter, state, lines};
        return row;
    }

    // ---- rendering

    _renderSystem() {
        if (!this._capsule)
            return;
        const {cpu, memory, gpu, network, disk} = this._system.state;
        const values = {cpu, memory: memory?.percent, gpu: gpu?.percent, disk: disk?.percent};
        const open = this._sheet?.isOpen;
        const spoken = ['System status'];
        for (const [key, name] of this._levels) {
            const sample = reading(key, values[key]);
            if (this._capsuleSystem[key]) {
                this._capsuleSystem[key].set(sample);
                spoken.push(spokenReading(name, sample));
            }
            if (open)
                this._sheetMeters[key].set(sample);
        }
        const down = formatRate(network?.down);
        const up = formatRate(network?.up);
        if (this._capsuleNetwork) {
            this._capsuleNetwork.text = '↓' + down + ' ↑' + up;
            spoken.push(network ? 'Network, down ' + down + ', up ' + up + ' per second' : 'Network unavailable');
        }
        this._left.accessible_name = spoken.join(', ');
        if (!open)
            return;

        const detail = (key, text, unavailable) => {
            this._details[key].visible = !text || this._settings.details;
            this._details[key].text = text || unavailable;
        };
        const ram = memory ? formatGiB(memory.usedBytes) + ' of ' + formatGiB(memory.totalBytes) + ' GiB' : null;
        detail('memory', ram && this._sheetId === 'island' ? 'RAM · ' + ram : ram, 'RAM reading unavailable');
        const vram = Number.isFinite(gpu?.memoryUsedBytes) && Number.isFinite(gpu?.memoryTotalBytes)
            ? formatGiB(gpu.memoryUsedBytes) + ' of ' + formatGiB(gpu.memoryTotalBytes) + ' GiB' : null;
        detail('gpu', joinParts(gpu?.name, vram), 'GPU reading unavailable');
        detail('disk', disk ? formatStorage(disk.usedBytes) + ' of ' + formatStorage(disk.totalBytes) : null,
            'Disk reading unavailable');
        this._networkDetail.text = network ? '↓' + down + '  ↑' + up + ' /s' : '–';
        for (const spark of this._sparks)
            spark.queue_repaint();
    }

    _planDetails(id, payload) {
        const windowLine = (name, percent, resetText) => Number.isFinite(percent)
            ? {text: joinParts(name + ' ' + formatPercent(percent) + '%', resetText), sample: reading(id, percent)} : null;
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

            const sample = reading(provider.id, ok ? payload[provider.percentKey] : null);
            capsule.set(sample);
            plan.meter.set(sample);
            capsule.actor.visible = ok && this._settings[provider.id];
            if (this._layoutId === 'pillars' || this._layoutId === 'segments')
                capsule.actor.opacity = state.stale && !sample.level ? 160 : 255;
            else
                capsule.actor.set_style(state.stale ? 'font-style: italic;' : null);
            if (capsule.actor.visible)
                spoken.push(spokenReading(provider.label, sample) + (state.stale ? ', stale' : ''));

            let lines = this._settings.details ? this._planDetails(provider.id, payload) : [];
            if (!ok && payload.reason !== 'usage_unknown')
                lines = ['Unavailable (' + (payload.reason ?? 'unknown') + ')'];
            else if (!ok && !this._settings.details)
                lines = ['Usage unknown'];
            const shown = lines.filter(Boolean);
            plan.lines.forEach((line, index) => {
                const part = shown[index];
                setText(line, part?.text ?? part ?? '', part?.sample);
                line.visible = !!part;
                line.style_class = ok ? 'isl-plan-line' : 'isl-plan-line isl-plan-line-warn';
            });
            plan.state.text = state.stale ? 'Stale' : '';
            plan.state.visible = state.stale;
        }

        if (this._dashboard) {
            const side = Object.values(this._plans).some(plan => plan.row.visible);
            this._dashboard.orientation = side ? Clutter.Orientation.HORIZONTAL : Clutter.Orientation.VERTICAL;
            this._sideUsage.style_class = side ? 'isl-usage isl-side-usage' : 'isl-usage';
            this._sideUsage.style = side ? null : this._columnStyle;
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
