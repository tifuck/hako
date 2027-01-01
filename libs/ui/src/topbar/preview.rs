//! Sample data only: the client never samples the machine or reads plan usage.
use super::hex;
use crate::theme::pal;
use egui::{
    pos2, vec2, Align2, Color32, FontId, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Ui,
};
use hako_core::topbar::{self, TopbarSettings};
use std::collections::BTreeMap;

const SYSTEM: [(&str, &str); 4] = [
    ("cpu", "CPU"),
    ("memory", "RAM"),
    ("gpu", "GPU"),
    ("disk", "Disk"),
];
const PLANS: [(&str, &str); 3] = [
    ("claude", "Claude"),
    ("grok", "Grok"),
    ("chatgpt", "ChatGPT"),
];

pub(super) struct Look<'a> {
    s: &'a TopbarSettings,
    colors: BTreeMap<&'static str, Color32>,
    pub(super) readings: Vec<Color32>,
    pub(super) system_count: usize,
    keys: Vec<&'static str>,
}

impl<'a> Look<'a> {
    pub(super) fn of(s: &'a TopbarSettings) -> Self {
        let colors: BTreeMap<_, _> = topbar::colors(s)
            .into_iter()
            .map(|(k, v)| (k, hex(&v)))
            .collect();
        let mut keys: Vec<_> = [
            (s.cpu, "cpu"),
            (s.memory, "memory"),
            (s.gpu, "gpu"),
            (s.disk, "disk"),
            (s.network, "network"),
        ]
        .into_iter()
        .filter_map(|(on, k)| on.then_some(k))
        .collect();
        let system_count = keys.len();
        if s.ai_plans {
            keys.extend(
                [
                    (s.claude, "claude"),
                    (s.grok, "grok"),
                    (s.chatgpt, "chatgpt"),
                ]
                .into_iter()
                .filter_map(|(on, k)| on.then_some(k)),
            );
        }
        let readings = keys.iter().map(|k| colors[k]).collect();
        Self {
            s,
            colors,
            readings,
            system_count,
            keys,
        }
    }

    fn sample(&self, key: &str, test: Option<u8>) -> u8 {
        test.unwrap_or(match key {
            "cpu" => 32,
            "memory" => 54,
            "gpu" => 72,
            "disk" => 46,
            "claude" => 14,
            "grok" => 27,
            _ => 62,
        })
    }

    fn tint(&self, key: &str, level: u8, base: Color32) -> Color32 {
        let rule = self.s.rule(key);
        if !self.s.alerts || !rule.enabled || key == "network" {
            return base;
        }
        if level >= rule.crit_at {
            self.colors["crit"]
        } else if level >= rule.warn_at {
            self.colors["warn"]
        } else {
            base
        }
    }

    fn track(&self) -> Color32 {
        self.colors["track"].gamma_multiply(0.14)
    }

    /// The same drawing for layout choices, the header and the open preview.
    pub(super) fn bar(&self, p: &Painter, rect: Rect, test: Option<u8>, miniature: bool) {
        let s = self.s;
        let layout = topbar::layout(&s.layout).id;
        let clock = match s.clock.as_str() {
            "left" => 0,
            "right" => self.keys.len().max(1),
            "auto" if layout == "ticker" => 0,
            _ if self.keys.is_empty() => 1,
            _ => self.system_count,
        };
        let gap = f32::from(s.size("gap"));
        let name = |k: &str| {
            SYSTEM
                .iter()
                .chain(&PLANS)
                .find(|(id, _)| *id == k)
                .map_or("", |(_, n)| *n)
        };
        let width = |k: &str| match (k, layout) {
            ("network", _) => 78.0,
            ("", _) => 34.0,
            (_, "meters") => 20.0,
            (_, "pillars") => 6.0,
            (_, "segments") => 32.0,
            (_, "ticker") => name(k).len() as f32 * 7.0 + 20.0,
            (_, "pulse") => 54.0,
            _ => 36.0,
        };
        let clock_w = if miniature { 38.0 } else { 88.0 };
        let mut keys = self.keys.clone();
        if keys.is_empty() {
            keys.push("");
        }
        let w = clock_w + 18.0 + keys.iter().map(|k| width(k) + gap).sum::<f32>();
        let scale = (rect.width() / w).min(1.0);
        let bar = Rect::from_center_size(rect.center(), vec2(w, 26.0) * scale);
        let c = &self.colors;
        p.rect(
            bar,
            f32::from(s.size("bar_radius")) * scale,
            c["bg"],
            Stroke::new(
                f32::from(s.size("border_width")) * scale,
                c[if miniature { "border" } else { "border_open" }],
            ),
            StrokeKind::Inside,
        );
        let y = bar.center().y;
        let mut x = bar.left() + 9.0 * scale;
        let clock_start = x + keys[..clock].iter().map(|k| width(k) + gap).sum::<f32>() * scale;
        let clock_end = clock_start + clock_w * scale;
        let band = |start, end| {
            let r = Rect::from_min_max(pos2(start, bar.top()), pos2(end, bar.bottom()))
                .shrink(2.0 * scale);
            if r.is_positive() {
                p.rect_filled(r, f32::from(s.size("bar_radius")) * scale, c["raised"]);
            }
        };
        match layout {
            "meters" => {
                band(bar.left(), clock_start);
                band(clock_end, bar.right());
            }
            "pillars" | "segments" => band(clock_start, clock_end),
            _ => {}
        }
        let font_size = f32::from(s.size("size")) * 0.14 * scale;
        for i in 0..=keys.len() {
            if i == clock {
                p.text(
                    pos2(x + clock_w * scale / 2.0, y),
                    Align2::CENTER_CENTER,
                    if miniature { "9:41" } else { "Dec 31   9:41" },
                    FontId::proportional(12.5 * scale),
                    c["text"],
                );
                x += clock_w * scale;
            }
            let Some(&key) = keys.get(i) else { break };
            let w = width(key);
            let mid = pos2(x + (w + gap) * scale / 2.0, y);
            x += (w + gap) * scale;
            if key.is_empty() || key == "network" {
                let (text, color) = if key.is_empty() {
                    ("hako", c["value"])
                } else {
                    ("1.2M / 24K", c["network"])
                };
                p.text(
                    mid,
                    Align2::CENTER_CENTER,
                    text,
                    FontId::monospace(11.0 * scale),
                    color,
                );
                continue;
            }
            let level = self.sample(key, test);
            let share = f32::from(level) / 100.0;
            let color = self.tint(key, level, self.readings[i]);
            let value = |at: Pos2| {
                let font = if s.font == "mono" {
                    FontId::monospace(font_size)
                } else {
                    FontId::proportional(font_size)
                };
                p.text(
                    at,
                    Align2::CENTER_CENTER,
                    level.to_string(),
                    font,
                    self.tint(key, level, c["value"]),
                );
            };
            let at = |x, y| mid + vec2(x, y) * scale;
            match layout {
                "meters" => {
                    value(at(0.0, -3.0));
                    meter(
                        p,
                        Rect::from_center_size(at(0.0, 6.0), vec2(w, 3.0) * scale),
                        share,
                        color,
                        self.track(),
                        false,
                    );
                }
                "ticker" => {
                    p.rect_filled(
                        Rect::from_center_size(at(-10.0, 0.0), vec2(w - 18.0, 17.0) * scale),
                        3.0,
                        c["raised"],
                    );
                    p.text(
                        at(-w / 2.0 + 1.0, 0.0),
                        Align2::LEFT_CENTER,
                        name(key),
                        FontId::proportional(10.5 * scale),
                        color,
                    );
                    value(at(w / 2.0 - 8.0, 0.0));
                }
                "pillars" => {
                    let mut r = Rect::from_center_size(mid, vec2(w, 18.0) * scale);
                    p.rect_filled(r, 3.0, self.track());
                    r.set_top(r.bottom() - r.height() * share);
                    p.rect_filled(r, 3.0, color);
                }
                "segments" => meter(
                    p,
                    Rect::from_center_size(mid, vec2(w, 11.0) * scale),
                    share,
                    color,
                    self.track(),
                    true,
                ),
                "pulse" => {
                    p.rect_filled(
                        Rect::from_center_size(mid, vec2(w + 2.0, 18.0) * scale),
                        5.0,
                        c["raised"],
                    );
                    let r = Rect::from_center_size(at(-10.0, 0.0), vec2(26.0, 14.0) * scale);
                    if i < self.system_count && key != "disk" {
                        trace(p, r, i, color, s.chart != "line");
                    } else {
                        meter(
                            p,
                            Rect::from_center_size(r.center(), vec2(r.width(), 3.0)),
                            share,
                            color,
                            self.track(),
                            false,
                        );
                    }
                    value(at(15.0, 0.0));
                }
                _ => {
                    ring(p, at(-10.0, 0.0), 6.5 * scale, share, color, self.track());
                    value(at(10.0, 0.0));
                }
            }
        }
    }

    fn sheet(&self, p: &Painter, stage: Rect, test: Option<u8>) {
        let c = &self.colors;
        let layout = self.s.dropdown().id;
        let pad = f32::from(self.s.size("padding")) * 0.7;
        let side =
            self.s.ai_plans && matches!(layout, "island" | "pulse") && stage.width() >= 350.0;
        let w = (stage.width() - 24.0).min(if side {
            364.0
        } else if matches!(layout, "ticker" | "pillars" | "segments") {
            310.0
        } else {
            238.0
        });
        let body = match layout {
            "island" | "pulse" => 216.0,
            "pillars" => 124.0,
            "ticker" => 145.0,
            _ => 200.0,
        };
        let h = body + pad * 2.0 + if self.s.ai_plans && !side { 74.0 } else { 0.0 };
        let r = Rect::from_center_size(pos2(stage.center().x, stage.top() + h / 2.0), vec2(w, h));
        let radius = f32::from(self.s.size("sheet_radius")) * 0.8;
        p.rect_filled(
            r.translate(vec2(0.0, 5.0)).expand(2.0),
            radius + 2.0,
            Color32::from_black_alpha(38),
        );
        p.rect(
            r,
            radius,
            c["bg"],
            Stroke::new(f32::from(self.s.size("border_width")), c["border"]),
            StrokeKind::Inside,
        );
        let inner = r.shrink(pad);
        let (x, y) = (inner.left(), inner.top());
        let w = inner.width() * if side { 0.55 } else { 1.0 };
        let text = |x, y, align, t: &str, size, color| {
            p.text(pos2(x, y), align, t, FontId::proportional(size), color);
        };
        let left = Align2::LEFT_CENTER;
        let right = Align2::RIGHT_CENTER;
        let center = Align2::CENTER_CENTER;
        let row = |top, h| Rect::from_min_size(pos2(x, y + top), vec2(w, h));
        if layout == "ticker" {
            p.rect_filled(row(-2.0, 20.0), 4.0, c["raised"]);
        }
        text(x + 4.0, y + 7.0, left, "System", 13.0, c["text"]);
        text(x + w - 4.0, y + 7.0, right, "Last 5 min", 10.0, c["muted"]);
        let area = self.s.chart == "area"
            || (self.s.chart == "auto" && matches!(layout, "pulse" | "meters" | "pillars"));
        if layout == "island" {
            p.rect_filled(row(20.0, 110.0), 9.0, c["raised"]);
            if self.s.details {
                text(x, y + 141.0, left, "RAM   8.6 of 16 GiB", 10.0, c["sub"]);
                text(x, y + 155.0, left, "GPU   4.2 of 8 GiB", 10.0, c["sub"]);
            }
        } else if layout == "meters" {
            p.rect_filled(row(20.0, 44.0), 6.0, c["raised"]);
        }
        for (i, &(key, name)) in SYSTEM.iter().enumerate() {
            let level = self.sample(key, test);
            let color = self.tint(key, level, c[key]);
            let share = f32::from(level) / 100.0;
            let value = format!("{level}%");
            let n = i as f32;
            match layout {
                "island" if i < 3 => {
                    let mid = pos2(x + w * (n + 0.5) / 3.0, y + 49.0);
                    ring(p, mid, 20.0, share, color, self.track());
                    text(
                        mid.x,
                        mid.y,
                        center,
                        &value,
                        11.0,
                        self.tint(key, level, c["text"]),
                    );
                    text(mid.x, y + 81.0, center, name, 10.0, c["sub"]);
                    trace(p, row(90.0, 34.0).shrink2(vec2(7.0, 0.0)), i, c[key], area);
                }
                "pillars" => {
                    let cell = Rect::from_min_size(
                        pos2(x + n * (w + 5.0) / 4.0, y + 23.0),
                        vec2((w - 15.0) / 4.0, 74.0),
                    );
                    p.rect_filled(cell, 7.0, c["raised"]);
                    let mid = cell.center();
                    text(mid.x, mid.y - 24.0, center, name, 10.0, c["muted"]);
                    text(mid.x, mid.y - 4.0, center, &value, 18.0, color);
                    let chart = Rect::from_center_size(
                        mid + vec2(0.0, 20.0),
                        vec2(cell.width() - 10.0, 17.0),
                    );
                    if i == 3 {
                        meter(
                            p,
                            chart.shrink2(vec2(0.0, 6.5)),
                            share,
                            color,
                            self.track(),
                            false,
                        )
                    } else {
                        trace(p, chart, i, c[key], area)
                    }
                }
                "pulse" if i < 3 => {
                    let strip = row(20.0 + n * 48.0, 44.0);
                    p.rect_filled(strip, 6.0, c["raised"]);
                    let cy = strip.top() + 11.0;
                    text(x + 6.0, cy, left, name, 11.0, c["text"]);
                    text(x + w - 6.0, cy, right, &value, 13.0, color);
                    if self.s.details && i > 0 {
                        text(
                            x + 38.0,
                            cy,
                            left,
                            if i == 1 {
                                "8.6 / 16 GiB"
                            } else {
                                "4.2 / 8 GiB"
                            },
                            9.5,
                            c["sub"],
                        );
                    }
                    trace(
                        p,
                        row(40.0 + n * 48.0, 20.0).shrink2(vec2(6.0, 0.0)),
                        i,
                        c[key],
                        area,
                    );
                }
                "segments" => {
                    let strip = row(22.0 + n * 40.0, 36.0);
                    p.rect_filled(strip, 4.0, c["raised"]);
                    text(x + 6.0, strip.top() + 9.0, left, name, 10.0, c["text"]);
                    text(
                        x + w - 6.0,
                        strip.top() + 9.0,
                        right,
                        &value,
                        11.0,
                        self.tint(key, level, c["value"]),
                    );
                    let mut leds = strip.shrink2(vec2(6.0, 0.0));
                    leds.set_top(strip.bottom() - 16.0);
                    leds.set_height(9.0);
                    if i < 3 {
                        leds.set_width(w * 0.62);
                        trace(
                            p,
                            Rect::from_min_max(
                                leds.right_top() + vec2(8.0, -4.0),
                                strip.max - vec2(6.0, 4.0),
                            ),
                            i,
                            c[key],
                            area,
                        );
                    }
                    meter(p, leds, share, color, self.track(), true);
                }
                "ticker" => {
                    let step = 24.0;
                    let cy = y + 34.0 + n * step;
                    text(x, cy, left, name, 11.0, c["text"]);
                    text(
                        x + w,
                        cy,
                        right,
                        &value,
                        12.0,
                        self.tint(key, level, c["value"]),
                    );
                    let r = Rect::from_min_size(
                        pos2(x + 38.0, cy - step * 0.31),
                        vec2(w - 80.0, step * 0.62),
                    );
                    if i == 3 {
                        meter(
                            p,
                            Rect::from_center_size(r.center(), vec2(r.width(), 4.0)),
                            share,
                            color,
                            self.track(),
                            false,
                        );
                    } else {
                        trace(p, r, i, c[key], area)
                    }
                }
                _ => {
                    let top = if layout == "meters" {
                        76.0 + n * 27.0
                    } else {
                        174.0
                    };
                    text(x, y + top, left, name, 11.0, c["text"]);
                    if self.s.details {
                        text(
                            x + 32.0,
                            y + top,
                            left,
                            ["", "8.6 of 16 GiB", "4.2 of 8 GiB", "460 of 1000 GB"][i],
                            10.0,
                            c["sub"],
                        );
                    }
                    text(
                        x + w,
                        y + top,
                        right,
                        &value,
                        11.0,
                        self.tint(key, level, c["value"]),
                    );
                    meter(p, row(top + 9.0, 4.0), share, color, self.track(), false);
                    if layout == "meters" && i < 3 {
                        trace(p, row(24.0, 36.0).shrink2(vec2(6.0, 0.0)), i, c[key], area);
                    }
                }
            }
        }
        let net = y + body - 12.0;
        text(x, net, left, "Network", 10.5, c["sub"]);
        trace(
            p,
            Rect::from_min_size(pos2(x + 50.0, net - 8.0), vec2(w - 130.0, 16.0)),
            4,
            c["network"],
            area,
        );
        text(x + w, net, right, "1.2M / 24K", 10.0, c["value"]);
        if self.s.ai_plans {
            let (x, top, w) = if side {
                p.vline(
                    x + w + 8.0,
                    inner.y_range(),
                    Stroke::new(1.0_f32, c["border"]),
                );
                (x + w + 16.0, y + 7.0, inner.width() - w - 16.0)
            } else {
                (x, net + 26.0, w)
            };
            text(x, top, left, "AI plans", 12.0, c["text"]);
            for (i, (k, name)) in PLANS.iter().enumerate() {
                let v = self.sample(k, test);
                let cy = if side {
                    top + 36.0 + i as f32 * 55.0
                } else {
                    top + 17.0 + 16.0 * i as f32
                };
                if side && layout == "island" {
                    p.rect_filled(
                        Rect::from_min_size(pos2(x, cy - 22.0), vec2(w, 46.0)),
                        7.0,
                        c["raised"],
                    );
                    let mid = pos2(x + 23.0, cy);
                    ring(
                        p,
                        mid,
                        16.0,
                        f32::from(v) / 100.0,
                        self.tint(k, v, c[k]),
                        self.track(),
                    );
                    text(mid.x, mid.y, center, &format!("{v}%"), 9.0, c["text"]);
                    text(x + 46.0, cy, left, name, 11.0, c["text"]);
                    continue;
                }
                if side {
                    text(x, cy - 12.0, left, name, 11.0, c["text"]);
                    text(
                        x + w,
                        cy - 12.0,
                        right,
                        &format!("{v}%"),
                        11.0,
                        self.tint(k, v, c["value"]),
                    );
                    meter(
                        p,
                        Rect::from_min_size(pos2(x, cy), vec2(w, 4.0)),
                        f32::from(v) / 100.0,
                        self.tint(k, v, c[k]),
                        self.track(),
                        false,
                    );
                    if self.s.details {
                        text(x, cy + 16.0, left, "Weekly", 10.0, c["sub"]);
                    }
                    continue;
                }
                text(x, cy, left, name, 10.0, c["sub"]);
                meter(
                    p,
                    Rect::from_min_size(pos2(x + 54.0, cy - 2.0), vec2(w - 94.0, 4.0)),
                    f32::from(v) / 100.0,
                    self.tint(k, v, c[k]),
                    self.track(),
                    layout == "segments",
                );
                text(x + w, cy, right, &format!("{v}%"), 10.0, c["value"]);
            }
        }
    }
}

fn meter(p: &Painter, r: Rect, share: f32, color: Color32, track: Color32, segments: bool) {
    if segments {
        let count = (r.width() / 5.0).max(8.0).floor();
        let step = r.width() / count;
        for i in 0..count as usize {
            let block = Rect::from_min_size(
                r.min + vec2(i as f32 * step, 0.0),
                vec2(step - 1.0, r.height()),
            );
            p.rect_filled(
                block,
                1.0,
                if (i as f32) < (count * share).round() {
                    color
                } else {
                    color.gamma_multiply(0.21)
                },
            );
        }
    } else {
        p.rect_filled(r, 2.0, track);
        p.rect_filled(
            Rect::from_min_size(r.min, vec2(r.width() * share, r.height())),
            2.0,
            color,
        );
    }
}

fn ring(p: &Painter, center: Pos2, radius: f32, share: f32, color: Color32, track: Color32) {
    let stroke = (radius * 0.35).min(3.5);
    p.circle_stroke(center, radius, Stroke::new(stroke, track));
    let points = (0..=40)
        .map(|i| {
            let a = std::f32::consts::TAU * (share * i as f32 / 40.0 - 0.25);
            center + vec2(a.cos(), a.sin()) * radius
        })
        .collect();
    p.add(egui::Shape::line(points, Stroke::new(stroke, color)));
}

fn trace(p: &Painter, r: Rect, index: usize, color: Color32, area: bool) {
    let n = (r.width() / 3.0).max(10.0) as usize;
    let points: Vec<_> = (0..=n)
        .map(|i| {
            let k = i as f32 + index as f32 * 23.0;
            let amp = if index == 1 { 0.07 } else { 0.40 };
            let sample = 0.35
                + amp
                    * ((k * 1.27).sin() * 0.35
                        + (k * 0.41).cos() * 0.25
                        + (k * 0.29).sin().powi(10));
            pos2(
                r.left() + r.width() * i as f32 / n as f32,
                r.bottom() - r.height() * sample,
            )
        })
        .collect();
    if area {
        let mut mesh = egui::Mesh::default();
        for (i, &at) in points.iter().enumerate() {
            mesh.colored_vertex(at, color.gamma_multiply(0.46));
            mesh.colored_vertex(pos2(at.x, r.bottom()), color.gamma_multiply(0.03));
            if i > 0 {
                let j = i as u32 * 2;
                mesh.add_triangle(j - 2, j - 1, j);
                mesh.add_triangle(j, j - 1, j + 1);
            }
        }
        p.add(mesh);
    }
    p.add(egui::Shape::line(points, Stroke::new(1.35_f32, color)));
}

/// A small desktop scene keeps light and dark dropdowns legible against the
/// same background, independent of the app's own theme.
pub(super) fn desktop(ui: &mut Ui, s: &TopbarSettings, test: Option<u8>) {
    let h = if s.ai_plans
        && (!matches!(s.dropdown().id, "island" | "pulse") || ui.available_width() < 350.0)
    {
        386.0
    } else {
        326.0
    };
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    let p = ui.painter_at(r);
    let sky = hex("#19223d");
    p.rect_filled(r, 10.0, sky);
    let mut mesh = egui::Mesh::default();
    for (layer, color) in [
        sky,
        hex("#65609a"),
        hex("#eeaf98"),
        hex("#7275aa"),
        hex("#434578"),
        hex("#252a4d"),
    ]
    .into_iter()
    .enumerate()
    {
        for i in 0..=40 {
            let x = i as f32 / 40.0;
            let y = match layer {
                0 => 0.0,
                1 => 0.5,
                2 => 0.83,
                _ => {
                    let k = x * 7.0 + layer as f32 * 4.4;
                    0.57 + layer as f32 * 0.06
                        + 0.075 * k.sin()
                        + 0.022 * (k * 2.3).cos()
                        + 0.008 * (k * 9.5).sin()
                }
            };
            let at = r.left() + x * r.width();
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(pos2(at, r.top() + y * h), color);
            let (bottom, fill) = match layer {
                0 => (0.5, hex("#65609a")),
                1 => (0.83, hex("#eeaf98")),
                _ => (1.0, color),
            };
            mesh.colored_vertex(pos2(at, r.top() + bottom * h), fill);
            if i > 0 {
                mesh.add_triangle(base - 2, base - 1, base);
                mesh.add_triangle(base, base - 1, base + 1);
            }
        }
    }
    p.add(mesh);
    for i in 1..45 {
        let at = r.min
            + vec2(
                (i * 71 % 101) as f32 / 101.0 * r.width(),
                (i * i * 3 % 97) as f32 / 190.0 * h,
            );
        p.circle_filled(
            at,
            if i % 4 == 0 { 1.1 } else { 0.65 },
            Color32::from_white_alpha(115),
        );
    }
    let bar = Rect::from_min_size(r.min, vec2(r.width(), 36.0));
    p.rect_filled(bar, 0.0, Color32::BLACK);
    let look = Look::of(s);
    look.bar(&p, bar.shrink2(vec2(8.0, 0.0)), test, false);
    look.sheet(&p, Rect::from_min_max(r.min + vec2(0.0, 41.0), r.max), test);
    p.rect_stroke(
        r,
        0.0,
        Stroke::new(1.0_f32, pal().border),
        StrokeKind::Inside,
    );
}
