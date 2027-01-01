//! Top bar page: the GNOME Shell capsule hakod installs. Off, the page
//! explains it; on, the editor previews the bar and dropdown side by side
//! with the layout, colour, sizing, reading and alert controls.
//! Edits are `AppSettings::topbar` changes sent with `SetConfig`; what
//! GNOME made of them comes back in `HubState::topbar`.

use crate::theme::{self, pal};
use crate::widgets;
use crate::{HakoAppUi, UiCommand};
use egui::ecolor::HsvaGamma;
use egui::{pos2, vec2, Color32, Rect, Sense, Stroke, Ui};
use hako_core::topbar::{TopbarConflict, TopbarSettings, TopbarState, TopbarStatus};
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

mod editor;
mod preview;
use preview::Look;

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
    let (r, resp) = ui.allocate_exact_size(vec2(94.0, 30.0), Sense::click());
    let hot = ui
        .ctx()
        .animate_bool_with_time(resp.id, resp.hovered(), 0.12);
    let p = ui.painter();
    p.rect(
        r,
        7.0,
        pal().bg,
        Stroke::new(1.0_f32, pal().border.lerp_to_gamma(pal().text_muted, hot)),
        egui::StrokeKind::Inside,
    );
    let at = r.left_center() + vec2(15.0, 0.0);
    p.circle(
        at,
        7.5,
        hex(&current),
        Stroke::new(1.0_f32, pal().border_hi),
    );
    if custom {
        p.circle_stroke(at, 10.0, Stroke::new(1.0_f32, pal().text_muted));
    }
    p.text(
        at + vec2(14.0, 0.0),
        egui::Align2::LEFT_CENTER,
        current.to_ascii_uppercase(),
        egui::FontId::monospace(12.0),
        pal().text,
    );
    widgets::feedback(ui, &resp, r, 7.0);
    let resp = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!("{name} color"));
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, format!("{name} color"))
    });
    let popup = ui.id().with(("color", key));
    let draft_id = popup.with("draft");
    let text_id = popup.with("hex");
    if resp.clicked() {
        ui.data_mut(|m| m.remove_temp::<String>(text_id));
    }
    egui::Popup::from_toggle_button_response(&resp)
        .id(popup)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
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
                            ui.data_mut(|m| m.remove_temp::<String>(text_id));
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
                ui.ctx().data_mut(|m| {
                    m.insert_temp(draft_id, hsv);
                    m.remove_temp::<String>(text_id);
                });
            }
            let c = Color32::from(egui::Rgba::from(hsv));
            ui.add_space(theme::SPACE_SM);
            ui.horizontal(|ui| {
                let mut input = ui
                    .data(|m| m.get_temp::<String>(text_id))
                    .unwrap_or_else(|| to_hex(c));
                let field = ui.add(
                    egui::TextEdit::singleline(&mut input)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(85.0)
                        .hint_text("#rrggbb"),
                );
                if field.changed() {
                    ui.data_mut(|m| m.insert_temp(text_id, input.clone()));
                }
                if field.lost_focus() {
                    let digits = input.trim().strip_prefix('#').unwrap_or(input.trim());
                    if !ui.input(|i| i.key_pressed(egui::Key::Escape))
                        && digits.len() == 6
                        && digits.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        set_color(
                            colors,
                            key,
                            format!("#{}", digits.to_ascii_lowercase()),
                            default,
                        );
                    }
                    ui.data_mut(|m| m.remove_temp::<String>(text_id));
                }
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
        });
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

/// Commit once per gesture: every write reloads the extension.
fn slider(
    ui: &mut Ui,
    key: &str,
    value: &mut u8,
    range: std::ops::RangeInclusive<u8>,
    suffix: &str,
) {
    let id = ui.id().with(key);
    let mut v = ui
        .ctx()
        .data(|m| m.get_temp::<f32>(id))
        .unwrap_or(f32::from(*value));
    let (lo, hi) = (f32::from(*range.start()), f32::from(*range.end()));
    v = v.clamp(lo, hi);
    widgets::readout(ui, format!("{}{suffix}", v.round() as u8), 40.0);
    let scale = if suffix == "%" && key != "size" {
        0.0..=100.0
    } else {
        lo..=hi
    };
    let fraction = widgets::fraction(v, *scale.start(), *scale.end(), false);
    let s = egui::Slider::new(&mut v, scale)
        .show_value(false)
        .step_by(1.0)
        .clamping(egui::SliderClamping::Always);
    let resp = widgets::slider(
        ui,
        s,
        (ui.available_width() - 8.0).clamp(
            112.0,
            if matches!(key, "warning" | "critical") {
                170.0
            } else {
                theme::SLIDER_W
            },
        ),
    );
    v = v.clamp(lo, hi);
    if resp.changed() {
        ui.ctx().data_mut(|m| m.insert_temp(id, v));
    }
    if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
        *value = v.round() as u8;
        ui.ctx().data_mut(|m| m.remove_temp::<f32>(id));
    }
    widgets::knob(ui, &resp, fraction);
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TopbarTab {
    Style,
    Tune,
    Readings,
    Alerts,
}

const TABS: [(TopbarTab, &str); 4] = [
    (TopbarTab::Style, "Style"),
    (TopbarTab::Tune, "Fine tune"),
    (TopbarTab::Readings, "Readings"),
    (TopbarTab::Alerts, "Alerts"),
];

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
    /// collapses to one line. Narrow windows keep the bar sample here.
    fn topbar_header(&self, ui: &mut Ui, draft: &mut TopbarSettings, can_toggle: bool) {
        let on = draft.enabled;
        let compact = ui.available_width() < editor::TWO_COLUMNS;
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
                if on && compact {
                    ui.add_space(theme::SPACE_MD);
                    let (r, _) = ui.allocate_exact_size(
                        vec2(ui.available_width().min(310.0), 40.0),
                        Sense::hover(),
                    );
                    let look = Look::of(draft);
                    look.bar(&ui.painter().with_clip_rect(r), r, None, false);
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
                editor::show(ui, tab, &mut draft.topbar);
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
