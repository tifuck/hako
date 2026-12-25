//! Top bar page: the GNOME Shell capsule hakod installs. Off, the page
//! explains it; on, tabs customise it: Style (layout, theme), Readings (what
//! the bar shows, each reading's colour) and Alerts (when readings tint).
//! Edits are `AppSettings::topbar` changes sent with `SetConfig`; what
//! GNOME made of them comes back in `HubState::topbar`.

use crate::theme::{self, pal};
use crate::widgets;
use crate::{HakoAppUi, UiCommand};
use egui::ecolor::HsvaGamma;
use egui::{pos2, vec2, Color32, Rect, Sense, Stroke, Ui};
use hako_core::topbar::{
    TopbarConflict, TopbarSettings, TopbarState, TopbarStatus, COLOR_KEYS, LAYOUTS, THEMES,
};
use std::collections::BTreeMap;

fn hex(s: &str) -> Color32 {
    Color32::from_hex(s).unwrap_or(Color32::GRAY)
}

/// A pill with three rings, for the rail.
pub fn icon_topbar(p: &egui::Painter, r: Rect, c: Color32) {
    let pill = Rect::from_center_size(r.center(), vec2(r.width(), r.height() * 0.6));
    p.rect_stroke(
        pill,
        pill.height() / 2.0,
        Stroke::new(1.5_f32, c),
        egui::StrokeKind::Inside,
    );
    for i in [-1.0, 0.0, 1.0] {
        p.circle_filled(pill.center() + vec2(i * pill.width() * 0.25, 0.0), 2.2, c);
    }
}

/// The colours a capsule preview needs: the theme with the user's colours.
struct Look {
    bg: Color32,
    border: Color32,
    value: Color32,
    track: Color32,
    readings: Vec<Color32>,
    system_count: usize,
}

impl Look {
    fn of(s: &TopbarSettings) -> Self {
        let c = hako_core::topbar::colors(s);
        let get = |k: &str| hex(&c[k]);
        let mut readings = Vec::new();
        for (on, key) in [(s.cpu, "cpu"), (s.memory, "memory"), (s.gpu, "gpu")] {
            if on {
                readings.push(get(key));
            }
        }
        let system_count = readings.len();
        if s.ai_plans {
            for (on, key) in [
                (s.claude, "claude"),
                (s.grok, "grok"),
                (s.chatgpt, "chatgpt"),
            ] {
                if on {
                    readings.push(get(key));
                }
            }
        }
        Look {
            bg: get("bg"),
            border: get("border"),
            value: get("value"),
            track: get("track").gamma_multiply(0.13),
            readings,
            system_count,
        }
    }
}

/// The capsule in miniature: a pill in the look's colours, its readings
/// drawn the way the layout draws them.
fn preview(p: &egui::Painter, rect: Rect, look: &Look, layout: &str) {
    let pill = Rect::from_center_size(rect.center(), vec2(rect.width() - 24.0, 26.0));
    p.rect_filled(pill, 13.0, look.bg);
    p.rect_stroke(
        pill,
        13.0,
        Stroke::new(1.0_f32, look.border),
        egui::StrokeKind::Inside,
    );
    let y = pill.center().y;
    let layout = hako_core::topbar::layout(layout).id;
    let empty = look.readings.is_empty();
    let clock_at = if layout == "ticker" {
        0
    } else if empty {
        1
    } else {
        look.system_count
    };
    let count = look.readings.len().max(1) as f32;
    let step = if empty {
        36.0
    } else {
        ((pill.width() - 44.0) / count).min(24.0)
    };
    let start = pill.center().x - (step * count + 34.0) / 2.0;
    let reading_x =
        |i: usize| start + (i as f32 + 0.5) * step + if i < clock_at { 0.0 } else { 34.0 };
    let block = |x: f32, y: f32, w: f32, h: f32, color: Color32| {
        p.rect_filled(
            Rect::from_min_size(pos2(x, y), vec2(w, h)),
            h.min(w) / 2.0,
            color,
        );
    };
    block(
        start + clock_at as f32 * step + 4.0,
        y - 2.5,
        26.0,
        5.0,
        look.value,
    );
    if empty {
        p.text(
            pos2(reading_x(0), y),
            egui::Align2::CENTER_CENTER,
            "hako",
            egui::FontId::proportional(11.0),
            look.value,
        );
    }
    for (i, &color) in look.readings.iter().enumerate() {
        let x = reading_x(i);
        let share = [0.3, 0.55, 0.8][i % 3];
        match layout {
            "meters" => {
                let x = x - 6.0;
                block(x + 1.0, y - 6.0, 10.0, 4.0, look.value);
                block(x, y + 3.0, 12.0, 2.0, look.track);
                block(x, y + 3.0, 12.0 * share, 2.0, color);
            }
            "ticker" => {
                let x = x - 9.0;
                block(x, y - 2.0, 9.0, 4.0, color);
                block(x + 11.0, y - 2.0, 7.0, 4.0, look.value);
            }
            "pillars" => {
                let x = x - 1.5;
                block(x, y - 6.0, 3.0, 12.0, look.track);
                block(x, y + 6.0 - 12.0 * share, 3.0, 12.0 * share, color);
            }
            _ => {
                let center = pos2(x, y);
                p.circle_stroke(center, 6.0, Stroke::new(2.0_f32, look.track));
                let arc: Vec<_> = (0..=16)
                    .map(|k| {
                        let a = -std::f32::consts::FRAC_PI_2
                            + std::f32::consts::TAU * share * k as f32 / 16.0;
                        center + 6.0 * vec2(a.cos(), a.sin())
                    })
                    .collect();
                p.add(egui::Shape::line(arc, Stroke::new(2.0_f32, color)));
            }
        }
    }
}

/// Cards with a capsule preview and a label; a click selects `id`.
fn picker_grid(
    ui: &mut Ui,
    items: &[(&'static str, &'static str)],
    current: &str,
    selected: &mut String,
    draw: impl Fn(&egui::Painter, Rect, &str),
) {
    widgets::tile_grid(ui, items, 168.0, |ui, &(id, name), w| {
        let active = id == current;
        let (rect, resp) = ui.allocate_exact_size(vec2(w, 84.0), egui::Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::RadioButton, ui.is_enabled(), active, name)
        });
        let hot = ui
            .ctx()
            .animate_bool_with_time(resp.id, resp.hovered(), 0.12);
        let p = ui.painter();
        let shot = Rect::from_min_size(rect.min, vec2(w, 52.0));
        p.rect_filled(shot, theme::INSET_RADIUS, pal().stage);
        draw(p, shot, id);
        let ring = if active {
            pal().accent
        } else {
            pal().border.lerp_to_gamma(pal().border_hi, hot)
        };
        p.rect_stroke(
            shot,
            theme::INSET_RADIUS,
            Stroke::new(if active { 2.0_f32 } else { 1.0 }, ring),
            egui::StrokeKind::Inside,
        );
        p.text(
            pos2(rect.left() + 2.0, shot.bottom() + 16.0),
            egui::Align2::LEFT_CENTER,
            name,
            egui::TextStyle::Button.resolve(ui.style()),
            if active { pal().text } else { pal().text_muted },
        );
        widgets::feedback(ui, &resp, rect, theme::INSET_RADIUS.into());
        if resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            *selected = id.into();
        }
    });
}

/// Swatches offered for every reading: bright enough for a dark bar, with
/// distinct hues.
const PRESETS: [&str; 12] = [
    "#6ed8ff", "#7aa2f7", "#b8a0ff", "#f472b6", "#ff756b", "#ff8b6a", "#f4c96b", "#facc15",
    "#a3e635", "#72e2ae", "#2dd4bf", "#e5e7eb",
];

fn to_hex(c: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b())
}

/// Stores `hex` as the colour of `key`, or drops the override when it is
/// the theme's own.
fn set_color(colors: &mut BTreeMap<String, String>, key: &str, hex: String, default: &str) {
    if hex.eq_ignore_ascii_case(default) {
        colors.remove(key);
    } else {
        colors.insert(key.into(), hex);
    }
}

/// A dot in the reading's colour; a click opens presets, a custom picker
/// (applied on release) and a way back to the theme's colour. A ring marks
/// a colour that is not the theme's.
fn color_button(
    ui: &mut Ui,
    key: &str,
    name: &str,
    colors: &mut BTreeMap<String, String>,
    default: &str,
) {
    let current = colors.get(key).cloned().unwrap_or_else(|| default.into());
    let custom = colors.contains_key(key);
    let (r, resp) = ui.allocate_exact_size(vec2(26.0, 26.0), Sense::click());
    let hot = ui
        .ctx()
        .animate_bool_with_time(resp.id, resp.hovered(), 0.12);
    let p = ui.painter();
    p.circle_filled(r.center(), 8.0 + hot, hex(&current));
    if !pal().dark {
        p.circle_stroke(r.center(), 8.0 + hot, Stroke::new(1.0_f32, pal().border_hi));
    }
    if custom {
        p.circle_stroke(r.center(), 12.0, Stroke::new(1.5_f32, pal().text_muted));
    }
    widgets::feedback(ui, &resp, r, 13.0);
    let resp = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("{name} color"));
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, format!("{name} color"))
    });
    let popup = ui.id().with(("color", key));
    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup));
    }
    let draft_id = popup.with("draft");
    egui::popup::popup_below_widget(
        ui,
        popup,
        &resp,
        egui::PopupCloseBehavior::CloseOnClickOutside,
        |ui| {
            ui.set_width(228.0);
            ui.label(
                egui::RichText::new(format!("{name} color"))
                    .strong()
                    .color(pal().text),
            );
            ui.add_space(theme::SPACE_SM);
            for row in PRESETS.chunks(6) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for sw in row {
                        let (r, resp) = ui.allocate_exact_size(vec2(32.0, 28.0), Sense::click());
                        let active = sw.eq_ignore_ascii_case(&current);
                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::RadioButton,
                                ui.is_enabled(),
                                active,
                                *sw,
                            )
                        });
                        widgets::feedback(ui, &resp, r.shrink(2.0), 12.0);
                        let grow = ui.ctx().animate_bool_with_time(
                            resp.id,
                            resp.hovered() || active,
                            0.12,
                        );
                        ui.painter()
                            .circle_filled(r.center(), 9.0 + grow * 1.5, hex(sw));
                        if active {
                            ui.painter().circle_stroke(
                                r.center(),
                                13.0,
                                Stroke::new(1.5_f32, pal().text),
                            );
                        }
                        if resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            set_color(colors, key, (*sw).into(), default);
                        }
                    }
                });
            }
            ui.add_space(theme::SPACE_SM);
            let mut hsv = ui
                .ctx()
                .data(|m| m.get_temp::<HsvaGamma>(draft_id))
                .unwrap_or_else(|| HsvaGamma::from(egui::Rgba::from(hex(&current))));
            if hsv_picker(ui, &mut hsv) {
                ui.ctx().data_mut(|m| m.insert_temp(draft_id, hsv));
            }
            let c = Color32::from(egui::Rgba::from(hsv));
            ui.add_space(theme::SPACE_SM);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(to_hex(c))
                        .monospace()
                        .color(pal().text_muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(custom, egui::Button::new("Theme color"))
                        .clicked()
                    {
                        colors.remove(key);
                        ui.ctx().data_mut(|m| m.remove_temp::<HsvaGamma>(draft_id));
                    }
                });
            });
        },
    );
    // The custom picker applies once the pointer is up, so a drag does not
    // rewrite the extension on every frame.
    if let Some(hsv) = ui.ctx().data(|m| m.get_temp::<HsvaGamma>(draft_id)) {
        if ui.input(|i| !i.pointer.any_down()) {
            let c = Color32::from(egui::Rgba::from(hsv));
            ui.ctx().data_mut(|m| m.remove_temp::<HsvaGamma>(draft_id));
            if !to_hex(c).eq_ignore_ascii_case(&current) {
                set_color(colors, key, to_hex(c), default);
            }
        }
    }
}

/// Saturation / brightness square over a hue strip. True when changed.
fn hsv_picker(ui: &mut Ui, hsv: &mut HsvaGamma) -> bool {
    const N: usize = 16;
    let w = ui.available_width();
    let mut changed = false;

    let (r, resp) = ui.allocate_exact_size(vec2(w, 128.0), Sense::click_and_drag());
    let mut mesh = egui::Mesh::default();
    for row in 0..=N {
        for col in 0..=N {
            let (s, v) = (col as f32 / N as f32, 1.0 - row as f32 / N as f32);
            let at = pos2(
                egui::lerp(r.left()..=r.right(), s),
                egui::lerp(r.top()..=r.bottom(), 1.0 - v),
            );
            let color = HsvaGamma {
                s,
                v,
                a: 1.0,
                ..*hsv
            };
            mesh.colored_vertex(at, Color32::from(egui::Rgba::from(color)));
            if row < N && col < N {
                let i = (row * (N + 1) + col) as u32;
                let below = i + N as u32 + 1;
                mesh.add_triangle(i, i + 1, below);
                mesh.add_triangle(i + 1, below + 1, below);
            }
        }
    }
    ui.painter().add(mesh);
    widgets::feedback(ui, &resp, r, 2.0);
    if let Some(p) = resp.interact_pointer_pos() {
        hsv.s = ((p.x - r.left()) / r.width()).clamp(0.0, 1.0);
        hsv.v = 1.0 - ((p.y - r.top()) / r.height()).clamp(0.0, 1.0);
        changed = true;
    }
    let dot = pos2(
        egui::lerp(r.left()..=r.right(), hsv.s),
        egui::lerp(r.top()..=r.bottom(), 1.0 - hsv.v),
    );
    ui.painter()
        .circle_stroke(dot, 6.0, Stroke::new(2.0_f32, Color32::WHITE));
    ui.painter().circle_stroke(
        dot,
        7.5,
        Stroke::new(1.0_f32, Color32::BLACK.gamma_multiply(0.5)),
    );

    ui.add_space(theme::SPACE_SM);
    let (r, resp) = ui.allocate_exact_size(vec2(w, 12.0), Sense::click_and_drag());
    let mut mesh = egui::Mesh::default();
    for k in 0..=36u32 {
        let h = k as f32 / 36.0;
        let x = egui::lerp(r.left()..=r.right(), h);
        let color = Color32::from(egui::Rgba::from(HsvaGamma {
            h,
            s: 1.0,
            v: 1.0,
            a: 1.0,
        }));
        mesh.colored_vertex(pos2(x, r.top()), color);
        mesh.colored_vertex(pos2(x, r.bottom()), color);
        if k < 36 {
            let i = k * 2;
            mesh.add_triangle(i, i + 1, i + 2);
            mesh.add_triangle(i + 1, i + 3, i + 2);
        }
    }
    ui.painter().add(mesh);
    widgets::feedback(ui, &resp, r, 2.0);
    if let Some(p) = resp.interact_pointer_pos() {
        hsv.h = ((p.x - r.left()) / r.width()).clamp(0.0, 1.0);
        changed = true;
    }
    let x = egui::lerp(r.left()..=r.right(), hsv.h);
    let knob = Rect::from_center_size(pos2(x, r.center().y), vec2(6.0, r.height() + 6.0));
    ui.painter().rect_filled(knob, 3.0, Color32::WHITE);
    ui.painter().rect_stroke(
        knob,
        3.0,
        Stroke::new(1.0_f32, Color32::BLACK.gamma_multiply(0.5)),
        egui::StrokeKind::Outside,
    );
    changed
}

/// A percent slider that only writes `value` on release.
fn percent_slider(ui: &mut Ui, id: egui::Id, value: &mut u8, range: std::ops::RangeInclusive<u8>) {
    let mut v = ui
        .ctx()
        .data(|m| m.get_temp::<f32>(id))
        .unwrap_or(f32::from(*value));
    let (lo, hi) = (f32::from(*range.start()), f32::from(*range.end()));
    v = v.clamp(lo, hi);
    widgets::readout(ui, format!("{}%", v.round() as u8), theme::VALUE_W);
    let s = egui::Slider::new(&mut v, lo..=hi)
        .show_value(false)
        .step_by(1.0)
        .clamping(egui::SliderClamping::Always);
    let resp = widgets::slider(ui, s, theme::SLIDER_W);
    if resp.changed() {
        ui.ctx().data_mut(|m| m.insert_temp(id, v));
    }
    if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
        *value = v.round() as u8;
        ui.ctx().data_mut(|m| m.remove_temp::<f32>(id));
    }
    widgets::knob(ui, &resp, widgets::fraction(v, lo, hi, false));
}

/// What a reading row offers: its colour, and (for capsule readings) the
/// switch that puts it in the bar.
fn reading_row(
    ui: &mut Ui,
    key: &str,
    hint: Option<&str>,
    in_bar: Option<&mut bool>,
    t: &mut BTreeMap<String, String>,
    defaults: &BTreeMap<&'static str, String>,
) {
    let name = COLOR_KEYS
        .iter()
        .find(|(k, _)| *k == key)
        .map_or(key, |(_, n)| n);
    widgets::row(ui, name, hint, |ui| {
        match in_bar {
            Some(on) => {
                let resp = widgets::switch(ui, on);
                let on = *on;
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Checkbox,
                        true,
                        on,
                        format!("Show {name} in the bar"),
                    )
                });
            }
            // Keeps the colour dots in one column.
            None => {
                ui.allocate_exact_size(vec2(40.0, 22.0), Sense::hover());
            }
        }
        ui.add_space(theme::SPACE_SM);
        color_button(ui, key, name, t, &defaults[key]);
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TopbarTab {
    Style,
    Readings,
    Alerts,
}

const TABS: [(TopbarTab, &str); 3] = [
    (TopbarTab::Style, "Style"),
    (TopbarTab::Readings, "Readings"),
    (TopbarTab::Alerts, "Alerts"),
];

fn style_tab(ui: &mut Ui, t: &mut TopbarSettings) {
    let layout = hako_core::topbar::layout(&t.layout);
    // The style cards illustrate the layout even with all readings hidden.
    let base = TopbarSettings {
        theme: t.theme.clone(),
        colors: t.colors.clone(),
        ..Default::default()
    };
    let look = Look::of(&base);
    widgets::section(
        ui,
        "Layout",
        |_| {},
        |ui| {
            let items: Vec<_> = LAYOUTS.iter().map(|l| (l.id, l.label)).collect();
            picker_grid(ui, &items, layout.id, &mut t.layout, |p, r, id| {
                preview(p, r, &look, id)
            });
            ui.label(egui::RichText::new(layout.blurb).color(pal().text_muted));
        },
    );
    let layout = hako_core::topbar::layout(&t.layout).id;
    widgets::section(
        ui,
        "Theme",
        |_| {},
        |ui| {
            let items: Vec<_> = THEMES.iter().map(|t| (t.id, t.label)).collect();
            let current = hako_core::topbar::theme(&t.theme).id;
            picker_grid(ui, &items, current, &mut t.theme, |p, r, id| {
                let s = TopbarSettings {
                    theme: id.into(),
                    ..base.clone()
                };
                preview(p, r, &Look::of(&s), layout)
            });
            if !t.colors.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Your reading colors stay on every theme.")
                            .color(pal().text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if widgets::button(ui, "Use theme colors").clicked() {
                            t.colors.clear();
                        }
                    });
                });
            }
        },
    );
}

fn readings_tab(ui: &mut Ui, t: &mut TopbarSettings) {
    let defaults = hako_core::topbar::colors(&TopbarSettings {
        colors: BTreeMap::new(),
        ..t.clone()
    });
    widgets::section(
        ui,
        "System",
        |_| {},
        |ui| {
            widgets::hint(
                ui,
                "Switches choose what the bar shows. The dropdown shows everything.",
            );
            reading_row(ui, "cpu", None, Some(&mut t.cpu), &mut t.colors, &defaults);
            widgets::divider(ui);
            reading_row(
                ui,
                "memory",
                None,
                Some(&mut t.memory),
                &mut t.colors,
                &defaults,
            );
            widgets::divider(ui);
            reading_row(
                ui,
                "gpu",
                Some("NVIDIA, AMD or Intel"),
                Some(&mut t.gpu),
                &mut t.colors,
                &defaults,
            );
            widgets::divider(ui);
            reading_row(
                ui,
                "network",
                Some("Dropdown only"),
                None,
                &mut t.colors,
                &defaults,
            );
            widgets::divider(ui);
            reading_row(
                ui,
                "disk",
                Some("Dropdown only"),
                None,
                &mut t.colors,
                &defaults,
            );
        },
    );
    let mut plans = t.ai_plans;
    widgets::section(
        ui,
        "AI plans",
        |ui| {
            let resp = widgets::switch(ui, &mut plans);
            resp.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::Checkbox,
                    true,
                    plans,
                    "Show AI plan usage",
                )
            });
        },
        |ui| {
            if !t.ai_plans {
                widgets::hint(
                    ui,
                    "Claude, Grok and ChatGPT usage, read through their own CLIs with the logins already on this computer.",
                );
                return;
            }
            widgets::hint(
                ui,
                "Read through the claude, grok and codex CLIs every 5 minutes.",
            );
            reading_row(
                ui,
                "claude",
                None,
                Some(&mut t.claude),
                &mut t.colors,
                &defaults,
            );
            widgets::divider(ui);
            reading_row(
                ui,
                "grok",
                None,
                Some(&mut t.grok),
                &mut t.colors,
                &defaults,
            );
            widgets::divider(ui);
            reading_row(
                ui,
                "chatgpt",
                None,
                Some(&mut t.chatgpt),
                &mut t.colors,
                &defaults,
            );
        },
    );
    t.ai_plans = plans;
}

fn alerts_tab(ui: &mut Ui, t: &mut TopbarSettings) {
    let defaults = hako_core::topbar::colors(&TopbarSettings {
        colors: BTreeMap::new(),
        ..t.clone()
    });
    let mut on = t.alerts;
    widgets::section(
        ui,
        "High readings",
        |ui| {
            let resp = widgets::switch(ui, &mut on);
            resp.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::WidgetType::Checkbox,
                    true,
                    on,
                    "Highlight high readings",
                )
            });
        },
        |ui| {
            if !t.alerts {
                widgets::hint(
                    ui,
                    "Off: every reading keeps its own color, however high it gets.",
                );
                return;
            }
            widgets::hint(
                ui,
                "From these levels a reading takes the alert color, in the bar and the dropdown.",
            );
            let warn_max = t.crit_at.saturating_sub(1).max(1);
            widgets::row(ui, "Warning", None, |ui| {
                percent_slider(ui, ui.id().with("warn_at"), &mut t.warn_at, 1..=warn_max);
                ui.add_space(theme::SPACE_MD);
                color_button(ui, "warn", "Warning", &mut t.colors, &defaults["warn"]);
            });
            widgets::divider(ui);
            let crit_min = t.warn_at + 1;
            widgets::row(ui, "Critical", None, |ui| {
                percent_slider(ui, ui.id().with("crit_at"), &mut t.crit_at, crit_min..=100);
                ui.add_space(theme::SPACE_MD);
                color_button(ui, "crit", "Critical", &mut t.colors, &defaults["crit"]);
            });
        },
    );
    t.alerts = on;
}

fn conflict_row(ui: &mut Ui, conflict: &TopbarConflict, out: &mut Vec<UiCommand>) {
    let id = ui.id().with((&conflict.uuid, &conflict.name));
    widgets::row(ui, &conflict.name, Some(&conflict.uuid), |ui| {
        if widgets::button(ui, "Disable…").clicked() {
            ui.data_mut(|m| m.insert_temp(id, true));
        }
    });
    if !ui.data(|m| m.get_temp::<bool>(id).unwrap_or(false)) {
        return;
    }
    let answer = widgets::confirm(
        ui.ctx(),
        id.with("disable"),
        &format!("Disable {}?", conflict.name),
        &format!(
            "GNOME will turn off {}. It stays installed and you can turn it back on in Extensions.",
            conflict.uuid
        ),
        "Disable extension",
    );
    if answer == Some(true) && ui.is_enabled() {
        out.push(UiCommand::DisableTopbarConflict(conflict.uuid.clone()));
    }
    if answer.is_some() {
        ui.data_mut(|m| m.remove_temp::<bool>(id));
    }
}

impl HakoAppUi {
    fn topbar_status(&self) -> Option<&TopbarStatus> {
        self.state.as_ref()?.topbar.as_ref()
    }

    /// Status line under "Top bar" in the rail, and its dot color.
    pub(crate) fn topbar_rail_status(&self) -> (String, Color32) {
        let on = self.settings.as_ref().is_some_and(|s| s.topbar.enabled);
        match self.topbar_status() {
            None => ("Not available".into(), pal().text_faint),
            Some(s) if s.unsupported.is_some() => ("Not supported".into(), pal().text_faint),
            Some(s) if s.check_error.is_some() => ("Check failed".into(), pal().warn),
            Some(s) if !s.conflicts.is_empty() => ("Clock conflict".into(), pal().warn),
            Some(s) => match &s.state {
                TopbarState::Active => ("On".into(), pal().ok),
                TopbarState::NeedsLogin => ("Log in again".into(), pal().warn),
                TopbarState::Problem(_) => ("Problem".into(), pal().warn),
                TopbarState::Off if on => ("Turning on…".into(), pal().text_faint),
                TopbarState::Off => ("Off".into(), pal().text_faint),
            },
        }
    }

    /// Title, status and switch. Off, it explains the feature; on, it
    /// collapses to one line with a live preview of the bar.
    fn topbar_header(&self, ui: &mut Ui, draft: &mut TopbarSettings, can_toggle: bool) {
        let on = draft.enabled;
        let t = ui
            .ctx()
            .animate_bool_with_time(egui::Id::new("topbar_header"), on, theme::ANIM);
        ui.horizontal(|ui| {
            ui.set_min_height(theme::CONTROL_H + 8.0 * t);
            ui.label(egui::RichText::new("Top bar").heading().color(pal().text));
            if on {
                ui.add_space(theme::SPACE_SM);
                let (status, color) = self.topbar_rail_status();
                widgets::pill(ui, &status, color);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(can_toggle, |ui| {
                    let resp = widgets::switch(ui, &mut draft.enabled);
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Checkbox,
                            can_toggle,
                            draft.enabled,
                            "Show the top bar",
                        )
                    });
                });
                if on {
                    ui.add_space(theme::SPACE_MD);
                    let (r, _) = ui.allocate_exact_size(vec2(190.0, 40.0), Sense::hover());
                    let look = Look::of(draft);
                    preview(&ui.painter().with_clip_rect(r), r, &look, &draft.layout);
                }
            });
        });
        // The description folds away as the switch turns on.
        if t < 1.0 {
            let w = ui.available_width();
            let galley = egui::WidgetText::from(
                egui::RichText::new(
                    "CPU, RAM and GPU around the GNOME clock. Click them for the last 5 minutes, network and disk.",
                )
                .color(pal().text_muted),
            )
            .into_galley(ui, Some(egui::TextWrapMode::Wrap), w, egui::TextStyle::Body);
            let h = (galley.size().y + theme::SPACE_SM) * (1.0 - t);
            let (r, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
            ui.painter().with_clip_rect(r).galley(
                r.min,
                galley,
                pal().text_muted.gamma_multiply(1.0 - t),
            );
        }
        ui.add_space(theme::SPACE_LG - 8.0 * t);
    }

    pub(crate) fn topbar_page(&mut self, ui: &mut Ui, out: &mut Vec<UiCommand>) {
        let status = self.topbar_status().cloned();
        let usable =
            self.settings.is_some() && status.as_ref().is_some_and(|s| s.unsupported.is_none());
        let mut draft = self.settings.clone().unwrap_or_default();
        let before = draft.clone();
        let blocked = status
            .as_ref()
            .is_some_and(|s| !s.conflicts.is_empty() || s.check_error.is_some());
        let can_toggle = usable && (draft.topbar.enabled || (!blocked && !self.pending));
        self.topbar_header(ui, &mut draft.topbar, can_toggle);

        let Some(status) = status else {
            widgets::section(
                ui,
                "Not available",
                |_| {},
                |ui| {
                    ui.label(
                        egui::RichText::new("This hakod has no top bar yet; update it.")
                            .color(pal().text_muted),
                    );
                },
            );
            return;
        };
        if let Some(why) = &status.unsupported {
            widgets::section(
                ui,
                "Not supported on this desktop",
                |_| {},
                |ui| {
                    ui.label(egui::RichText::new(why).color(pal().text_muted));
                },
            );
            return;
        }
        if blocked {
            let mut retry = false;
            widgets::section_with(
                ui,
                |ui| {
                    let title = if status.check_error.is_some() {
                        "Can't check GNOME extensions"
                    } else {
                        "Possible clock conflict"
                    };
                    ui.label(widgets::section_title(title).color(pal().warn));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        retry = widgets::button(ui, "Check again").clicked();
                    });
                },
                |ui| {
                    if let Some(error) = &status.check_error {
                        ui.label(error);
                        return;
                    }
                    let action = if before.topbar.enabled {
                        "Turn off hako above or disable the extension below."
                    } else {
                        "Disable the extension below before turning on hako."
                    };
                    ui.label(format!(
                        "Two extensions moving the clock can cause duplicate indicators. {action}"
                    ));
                    ui.add_space(theme::SPACE_SM);
                    for conflict in &status.conflicts {
                        widgets::divider(ui);
                        ui.push_id(&conflict.uuid, |ui| conflict_row(ui, conflict, out));
                    }
                },
            );
            if retry {
                out.push(UiCommand::CheckTopbar);
            }
        } else {
            match &status.state {
                TopbarState::NeedsLogin => {
                    ui.colored_label(
                        pal().warn,
                        "Installed. Log out and back in once to finish: GNOME only finds new extensions at login.",
                    );
                    ui.add_space(theme::SPACE_MD);
                }
                TopbarState::Problem(p) => {
                    ui.colored_label(pal().danger, p);
                    ui.add_space(theme::SPACE_MD);
                }
                TopbarState::Active | TopbarState::Off => {}
            }
        }

        // Customising starts once it is on: before that there is nothing
        // on the desktop to change.
        if draft.topbar.enabled && !blocked {
            let tab_id = egui::Id::new("topbar_tab");
            let tab = ui
                .ctx()
                .data(|m| m.get_temp::<TopbarTab>(tab_id))
                .unwrap_or(TopbarTab::Style);
            let labels: Vec<&str> = TABS.iter().map(|(_, l)| *l).collect();
            let active = TABS.iter().position(|(t, _)| *t == tab).unwrap_or(0);
            let tab = match crate::tab_bar(ui, tab_id, &labels, active) {
                Some(i) => {
                    ui.ctx().data_mut(|m| m.insert_temp(tab_id, TABS[i].0));
                    TABS[i].0
                }
                None => tab,
            };
            ui.add_space(theme::SPACE_LG);
            widgets::transition_in(ui, "topbar_tab", tab);
            ui.add_enabled_ui(usable, |ui| {
                let t = &mut draft.topbar;
                match tab {
                    TopbarTab::Style => style_tab(ui, t),
                    TopbarTab::Readings => readings_tab(ui, t),
                    TopbarTab::Alerts => alerts_tab(ui, t),
                }
            });
        }

        if usable && draft != before {
            self.settings = Some(draft.clone());
            out.push(UiCommand::SetConfig {
                before: Box::new(before),
                after: Box::new(draft),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_follows_system_and_plan_switches() {
        let mut s = TopbarSettings {
            cpu: false,
            memory: false,
            gpu: false,
            grok: false,
            ..Default::default()
        };
        assert!(Look::of(&s).readings.is_empty());
        s.memory = true;
        s.ai_plans = true;
        s.colors.insert("claude".into(), "#123456".into());
        let colors = hako_core::topbar::colors(&s);
        let look = Look::of(&s);
        assert_eq!(look.system_count, 1);
        assert_eq!(
            look.readings,
            [
                hex(&colors["memory"]),
                hex("#123456"),
                hex(&colors["chatgpt"])
            ]
        );
    }

    #[test]
    fn a_theme_colour_is_no_override() {
        let mut colors = BTreeMap::new();
        set_color(&mut colors, "cpu", "#123456".into(), "#6ed8ff");
        assert_eq!(colors["cpu"], "#123456");
        set_color(&mut colors, "cpu", "#6ED8FF".into(), "#6ed8ff");
        assert!(colors.is_empty());
    }
}
