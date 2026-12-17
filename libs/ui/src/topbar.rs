//! Top bar page: the GNOME Shell capsule hakod installs (on / off, theme,
//! which rings it shows). Edits are `AppSettings::topbar` changes sent with
//! `SetConfig`; what GNOME made of them comes back in `HubState::topbar`.

use crate::theme::{self, pal};
use crate::widgets;
use crate::{HakoAppUi, UiCommand};
use egui::{pos2, vec2, Color32, Rect, Stroke, Ui};
use hako_core::topbar::{TopbarPalette, TopbarState, TopbarStatus, THEMES};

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

/// The capsule in miniature: a pill in the theme's colours with its rings.
fn preview(p: &egui::Painter, rect: Rect, c: &TopbarPalette) {
    let pill = Rect::from_center_size(rect.center(), vec2(rect.width() - 24.0, 26.0));
    p.rect_filled(pill, 13.0, hex(c.bg));
    p.rect_stroke(
        pill,
        13.0,
        Stroke::new(1.0_f32, hex(c.border)),
        egui::StrokeKind::Inside,
    );
    let track = hex(c.track).gamma_multiply(0.13);
    for (i, (color, share)) in [(c.cpu, 0.3), (c.memory, 0.55), (c.gpu, 0.8)]
        .into_iter()
        .enumerate()
    {
        let center = pos2(pill.left() + 18.0 + i as f32 * 22.0, pill.center().y);
        p.circle_stroke(center, 6.0, Stroke::new(2.0_f32, track));
        let arc: Vec<_> = (0..=16)
            .map(|k| {
                let a =
                    -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * share * k as f32 / 16.0;
                center + 6.0 * vec2(a.cos(), a.sin())
            })
            .collect();
        p.add(egui::Shape::line(arc, Stroke::new(2.0_f32, hex(color))));
    }
    let clock = Rect::from_min_size(
        pos2(pill.right() - 44.0, pill.center().y - 2.5),
        vec2(30.0, 5.0),
    );
    p.rect_filled(clock, 2.5, hex(c.value));
}

fn theme_grid(ui: &mut Ui, selected: &mut String) {
    let gap = theme::SPACE_MD;
    let n = THEMES.len();
    let cols = (((ui.available_width() + gap) / (168.0 + gap)).floor() as usize).clamp(2, n);
    let w = (ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32;
    let current = hako_core::topbar::theme(selected).id;
    for row in THEMES.chunks(cols) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for t in row {
                let active = t.id == current;
                let (rect, resp) = ui.allocate_exact_size(vec2(w, 84.0), egui::Sense::click());
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::RadioButton,
                        ui.is_enabled(),
                        active,
                        t.label,
                    )
                });
                let hot = ui
                    .ctx()
                    .animate_bool_with_time(resp.id, resp.hovered(), 0.12);
                let p = ui.painter();
                let shot = Rect::from_min_size(rect.min, vec2(w, 52.0));
                p.rect_filled(shot, 10.0, pal().stage);
                preview(p, shot, &t.palette);
                let ring = if active {
                    pal().accent
                } else {
                    pal().border.lerp_to_gamma(pal().border_hi, hot)
                };
                p.rect_stroke(
                    shot,
                    10.0,
                    Stroke::new(if active { 2.0_f32 } else { 1.0 }, ring),
                    egui::StrokeKind::Inside,
                );
                p.text(
                    pos2(rect.left() + 2.0, shot.bottom() + 16.0),
                    egui::Align2::LEFT_CENTER,
                    t.label,
                    egui::FontId::proportional(13.5),
                    if active { pal().text } else { pal().text_muted },
                );
                if resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    *selected = t.id.into();
                }
            }
        });
        ui.add_space(theme::SPACE_SM);
    }
}

impl HakoAppUi {
    fn topbar_status(&self) -> Option<&TopbarStatus> {
        self.state.as_ref()?.topbar.as_ref()
    }

    /// Status line under "Top bar" in the rail, and its dot colour.
    pub(crate) fn topbar_rail_status(&self) -> (String, Color32) {
        let on = self.settings.as_ref().is_some_and(|s| s.topbar.enabled);
        match self.topbar_status() {
            None => ("Not available".into(), pal().text_faint),
            Some(s) if s.unsupported.is_some() => ("Not supported".into(), pal().text_faint),
            Some(s) => match &s.state {
                TopbarState::Active => ("On".into(), pal().ok),
                TopbarState::NeedsLogin => ("Log in again".into(), pal().warn),
                TopbarState::Problem(_) => ("Problem".into(), pal().warn),
                TopbarState::Off if on => ("Turning on…".into(), pal().text_faint),
                TopbarState::Off => ("Off".into(), pal().text_faint),
            },
        }
    }

    pub(crate) fn topbar_page(&mut self, ui: &mut Ui, out: &mut Vec<UiCommand>) {
        let status = self.topbar_status().cloned();
        let usable =
            self.settings.is_some() && status.as_ref().is_some_and(|s| s.unsupported.is_none());
        let mut draft = self.settings.clone().unwrap_or_default();
        let before = draft.clone();
        ui.horizontal(|ui| {
            ui.set_min_height(theme::CONTROL_H);
            ui.label(egui::RichText::new("Top bar").heading().color(pal().text));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(usable, |ui| {
                    let resp = widgets::switch(ui, &mut draft.topbar.enabled);
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Checkbox,
                            usable,
                            draft.topbar.enabled,
                            "Show the top bar",
                        )
                    });
                });
            });
        });
        ui.label(
            egui::RichText::new(
                "CPU, RAM and GPU rings around the GNOME clock. Click them for the last 5 minutes, network and disk.",
            )
            .color(pal().text_muted),
        );
        ui.add_space(theme::SPACE_LG);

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

        ui.add_enabled_ui(usable, |ui| {
            widgets::section(
                ui,
                "Theme",
                |_| {},
                |ui| theme_grid(ui, &mut draft.topbar.theme),
            );
            widgets::section(
                ui,
                "Show",
                |_| {},
                |ui| {
                    let t = &mut draft.topbar;
                    widgets::row(ui, "CPU", None, |ui| {
                        widgets::switch(ui, &mut t.cpu);
                    });
                    widgets::divider(ui);
                    widgets::row(ui, "RAM", None, |ui| {
                        widgets::switch(ui, &mut t.memory);
                    });
                    widgets::divider(ui);
                    widgets::row(ui, "GPU", Some("NVIDIA, AMD or Intel"), |ui| {
                        widgets::switch(ui, &mut t.gpu);
                    });
                    widgets::divider(ui);
                    widgets::row(
                        ui,
                        "AI plan usage",
                        Some("Claude, Grok, ChatGPT and OpenRouter, read with the logins already on this computer every 5 minutes"),
                        |ui| {
                            widgets::switch(ui, &mut t.ai_plans);
                        },
                    );
                },
            );
        });

        if usable && draft != before {
            self.settings = Some(draft.clone());
            out.push(UiCommand::SetConfig {
                before: Box::new(before),
                after: Box::new(draft),
            });
        }
    }
}
