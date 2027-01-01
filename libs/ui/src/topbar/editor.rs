use super::{color_button, hex, preview, slider, TopbarTab};
use crate::{
    theme::{self, pal},
    widgets,
};
use egui::{
    pos2, vec2, Align, Align2, Color32, FontId, Layout, Rect, Sense, Stroke, StrokeKind, Ui,
};
use hako_core::topbar::{
    self, TopbarSettings, CHARTS, CLOCKS, COLOR_KEYS, FONTS, LAYOUTS, SIZES, SURFACES, THEMES,
};
use std::collections::BTreeMap;

pub(super) const TWO_COLUMNS: f32 = 758.0;

pub(super) fn show(ui: &mut Ui, tab: TopbarTab, s: &mut TopbarSettings) {
    let controls = |ui: &mut Ui, s: &mut TopbarSettings| match tab {
        TopbarTab::Style => style(ui, s),
        TopbarTab::Tune => tune(ui, s),
        TopbarTab::Readings => readings(ui, s),
        TopbarTab::Alerts => alerts(ui, s),
    };
    let available = ui.available_width();
    if available < TWO_COLUMNS {
        controls(ui, s);
        preview_panel(ui, s, tab);
        return;
    }
    let w = (available * 0.54).max(434.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = theme::SPACE_LG;
        for (left, width) in [(true, w), (false, available - w - theme::SPACE_LG)] {
            ui.allocate_ui_with_layout(vec2(width, 0.0), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_SM;
                ui.set_width(width);
                if left {
                    controls(ui, s);
                } else {
                    preview_panel(ui, s, tab);
                }
            });
        }
    });
}

fn preview_panel(ui: &mut Ui, s: &mut TopbarSettings, tab: TopbarTab) {
    let id = ui.id().with("test_level");
    let mut sample = ui.data(|d| d.get_temp::<u8>(id)).unwrap_or(85);
    let testing = tab == TopbarTab::Alerts && s.alerts;
    ui.horizontal(|ui| {
        ui.set_min_height(theme::CONTROL_H);
        ui.label(widgets::section_title("Preview"));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            widgets::hint(ui, "Sample data")
        });
    });
    preview::desktop(ui, s, testing.then_some(sample));
    ui.add_space(theme::SPACE_XS);
    if testing {
        row(ui, "Test level", |ui| {
            widgets::readout(ui, format!("{sample}%"), 40.0);
            let width = (ui.available_width() - 8.0).min(theme::SLIDER_W);
            let response = widgets::slider(
                ui,
                egui::Slider::new(&mut sample, 0..=100).show_value(false),
                width,
            );
            widgets::knob(ui, &response, f32::from(sample) / 100.0);
            if response.changed() {
                ui.data_mut(|d| d.insert_temp(id, sample));
            }
        });
        widgets::hint(
            ui,
            "Slide to test the colors without changing your thresholds.",
        );
    } else if tab == TopbarTab::Style {
        let mut options = vec![("", "Match bar")];
        options.extend(LAYOUTS.iter().map(|l| (l.id, l.label)));
        row(ui, "Dropdown", |ui| {
            choice(ui, "sheet", &mut s.sheet, &options)
        });
        row(ui, "Clock position", |ui| {
            choice(ui, "clock", &mut s.clock, &CLOCKS)
        });
    } else if tab == TopbarTab::Readings {
        widgets::hint(
            ui,
            "Switches only change the bar. The dropdown still shows all available readings.",
        );
        if s.colors
            .keys()
            .any(|k| !matches!(k.as_str(), "warn" | "crit"))
            && widgets::button(ui, "Reset reading colors").clicked()
        {
            s.colors
                .retain(|k, _| matches!(k.as_str(), "warn" | "crit"));
        }
    } else if tab == TopbarTab::Tune {
        widgets::hint(
            ui,
            "Size adjustments carry across layouts. Reset to use each layout’s own proportions.",
        );
    }
}

fn row(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(32.0);
        ui.label(title);
        ui.with_layout(Layout::right_to_left(Align::Center), add);
    });
}

fn choice(ui: &mut Ui, key: &str, value: &mut String, options: &[(&str, &str)]) {
    let current = options
        .iter()
        .find(|(id, _)| *id == value)
        .unwrap_or(&options[0])
        .1;
    widgets::dropdown(key, current, 148.0)
        .show_ui(ui, |ui| {
            for &(id, label) in options {
                if ui.selectable_label(value == id, label).clicked() {
                    *value = id.into();
                }
            }
        })
        .response
        .widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, ui.is_enabled(), current)
        });
}

fn toggle(ui: &mut Ui, on: &mut bool, name: &str) {
    widgets::switch(ui, on).widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *on, name)
    });
}

fn tile(
    ui: &mut Ui,
    size: egui::Vec2,
    label: &str,
    active: bool,
    fill: Color32,
    draw: impl FnOnce(&egui::Painter, Rect),
) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::RadioButton,
            ui.is_enabled(),
            active,
            label,
        )
    });
    let p = ui.painter();
    let edge = if active {
        pal().accent
    } else if resp.hovered() {
        pal().text_muted
    } else {
        pal().border_hi
    };
    p.rect(
        r,
        8.0,
        fill,
        Stroke::new(if active { 2.0_f32 } else { 1.0 }, edge),
        StrokeKind::Inside,
    );
    draw(p, r);
    widgets::feedback(ui, &resp, r, 8.0);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn style(ui: &mut Ui, s: &mut TopbarSettings) {
    let selected = topbar::layout(&s.layout);
    widgets::section(
        ui,
        "Bar layout",
        |_| {},
        |ui| {
            widgets::tile_grid(ui, &LAYOUTS, 118.0, |ui, l, w| {
                let active = selected.id == l.id;
                let resp = tile(ui, vec2(w, 64.0), l.label, active, pal().stage, |p, r| {
                    let sample = TopbarSettings {
                        layout: l.id.into(),
                        theme: s.theme.clone(),
                        custom_base: s.custom_base.clone(),
                        custom_colors: s.custom_colors.clone(),
                        colors: s.colors.clone(),
                        ..Default::default()
                    };
                    let mut bar = r.shrink(7.0);
                    bar.set_height(28.0);
                    preview::Look::of(&sample).bar(p, bar, None, true);
                    let y = r.bottom() - 16.0;
                    p.text(
                        pos2(r.center().x, y),
                        Align2::CENTER_CENTER,
                        l.label,
                        FontId::proportional(13.0),
                        if active { pal().text } else { pal().text_muted },
                    );
                    if active {
                        p.circle_filled(pos2(r.left() + 13.0, y), 3.0, pal().accent);
                    }
                });
                if resp.on_hover_text(l.blurb).clicked() {
                    s.layout = l.id.into();
                }
            });
        },
    );
    let id = ui.id().with("edit_palette");
    let editing = s.theme == "custom" && ui.data(|d| d.get_temp::<bool>(id).unwrap_or(true));
    if editing {
        widgets::section(
            ui,
            "Custom theme",
            |ui| {
                if widgets::button(ui, "All themes").clicked() {
                    ui.data_mut(|d| d.insert_temp(id, false));
                }
            },
            |ui| palette(ui, s),
        );
        return;
    }
    widgets::section(
        ui,
        "Theme",
        |_| {},
        |ui| {
            let mut themes: Vec<_> = THEMES.iter().map(|t| (t.id, t.label)).collect();
            themes.push(("custom", "Custom"));
            let current = if s.theme == "custom" {
                "custom"
            } else {
                topbar::theme(&s.theme).id
            };
            widgets::tile_grid(ui, &themes, 168.0, |ui, &(key, label), w| {
                let base = if s.custom_base.is_empty() {
                    topbar::theme(&s.theme).id
                } else {
                    &s.custom_base
                };
                let sample = TopbarSettings {
                    theme: key.into(),
                    custom_base: base.into(),
                    custom_colors: s.custom_colors.clone(),
                    colors: s.colors.clone(),
                    ..Default::default()
                };
                let c = topbar::colors(&sample);
                let resp = tile(
                    ui,
                    vec2(w, 34.0),
                    label,
                    current == key,
                    hex(&c["bg"]),
                    |p, r| {
                        p.text(
                            r.left_center() + vec2(11.0, 0.0),
                            Align2::LEFT_CENTER,
                            label,
                            FontId::proportional(13.0),
                            hex(&c["text"]),
                        );
                        if key == "custom" {
                            widgets::icon_pencil(
                                p,
                                Rect::from_center_size(
                                    r.left_center() + vec2(75.0, 0.0),
                                    vec2(13.0, 13.0),
                                ),
                                hex(&c["text"]),
                            );
                        }
                        for (i, k) in ["disk", "gpu", "memory", "cpu"].iter().enumerate() {
                            p.circle_filled(
                                r.right_center() - vec2(15.0 + i as f32 * 15.0, 0.0),
                                5.0,
                                hex(&c[*k]),
                            );
                        }
                    },
                );
                if resp.clicked() {
                    if key == "custom" {
                        if s.custom_base.is_empty() {
                            s.custom_base = topbar::theme(&s.theme).id.into();
                        }
                        ui.data_mut(|d| d.insert_temp(id, true));
                    }
                    s.theme = key.into();
                }
            });
        },
    );
}

fn palette(ui: &mut Ui, s: &mut TopbarSettings) {
    let bases: Vec<_> = THEMES.iter().map(|t| (t.id, t.label)).collect();
    row(ui, "Base theme", |ui| {
        choice(ui, "base", &mut s.custom_base, &bases)
    });
    let defaults = topbar::colors(&TopbarSettings {
        theme: s.custom_base.clone(),
        ..Default::default()
    });
    ui.columns(2, |cols| {
        for (i, (key, name)) in SURFACES.iter().enumerate() {
            row(&mut cols[i % 2], name, |ui| {
                color_button(ui, key, name, &mut s.custom_colors, &defaults[key])
            });
        }
    });
    if !s.custom_colors.is_empty() {
        let colors = topbar::colors(s);
        let luminance = |key: &str| {
            let [r, g, b, _] = egui::Rgba::from(hex(&colors[key])).to_array();
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        for (ink, label) in [
            ("text", "Text"),
            ("value", "Values"),
            ("sub", "Details"),
            ("muted", "Captions"),
        ] {
            let fg = luminance(ink);
            let low = ["bg", "raised"].iter().any(|base| {
                let bg = luminance(base);
                (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05) < 4.5
            });
            if low {
                ui.colored_label(
                    pal().warn,
                    format!("Low contrast: {label}. Adjust the color or background."),
                );
                break;
            }
        }
    }
    if ui
        .add_enabled(
            !s.custom_colors.is_empty(),
            egui::Button::new("Reset to base theme"),
        )
        .clicked()
    {
        s.custom_colors.clear();
    }
}

fn tune(ui: &mut Ui, s: &mut TopbarSettings) {
    let mut reset = false;
    let can_reset = !s.sizing.is_empty();
    widgets::section(
        ui,
        "Shape and spacing",
        |ui| {
            reset = ui
                .add_enabled(can_reset, egui::Button::new("Reset sizes"))
                .clicked();
        },
        |ui| {
            for (key, label, lo, hi) in SIZES {
                row(ui, label, |ui| {
                    let mut v = s.size(key);
                    slider(
                        ui,
                        key,
                        &mut v,
                        lo..=hi,
                        if key == "size" { "%" } else { " px" },
                    );
                    if v != s.size(key) {
                        s.sizing.insert(key.into(), v);
                    }
                });
            }
            row(ui, "Number font", |ui| {
                choice(ui, "font", &mut s.font, &FONTS)
            });
        },
    );
    if reset {
        s.sizing.clear();
    }
    widgets::section(
        ui,
        "Dropdown",
        |_| {},
        |ui| {
            row(ui, "History charts", |ui| {
                choice(ui, "chart", &mut s.chart, &CHARTS)
            });
            row(ui, "Extra details", |ui| {
                toggle(ui, &mut s.details, "Show dropdown details")
            });
            widgets::hint(
                ui,
                "Includes memory and disk sizes, GPU model and plan resets.",
            );
        },
    );
}

fn defaults(s: &TopbarSettings) -> BTreeMap<&'static str, String> {
    topbar::colors(&TopbarSettings {
        colors: BTreeMap::new(),
        ..s.clone()
    })
}

fn readings(ui: &mut Ui, s: &mut TopbarSettings) {
    let colors = defaults(s);
    let mut reading = |ui: &mut Ui, key: &str, name: &str, on: &mut bool| {
        row(ui, name, |ui| {
            toggle(ui, on, &format!("Show {name} in the bar"));
            ui.add_space(12.0);
            color_button(ui, key, name, &mut s.colors, &colors[key]);
        });
    };
    widgets::section(
        ui,
        "System",
        |ui| {
            widgets::hint(ui, "In bar");
            ui.add_space(54.0);
            widgets::hint(ui, "Color");
        },
        |ui| {
            reading(ui, "cpu", "CPU", &mut s.cpu);
            reading(ui, "memory", "RAM", &mut s.memory);
            reading(ui, "gpu", "GPU", &mut s.gpu);
            reading(ui, "disk", "Disk", &mut s.disk);
            reading(ui, "network", "Network", &mut s.network);
        },
    );
    let mut plans = s.ai_plans;
    widgets::section(
        ui,
        "AI plans",
        |ui| toggle(ui, &mut plans, "Show AI plan usage"),
        |ui| {
            if s.ai_plans {
                reading(ui, "claude", "Claude", &mut s.claude);
                reading(ui, "grok", "Grok", &mut s.grok);
                reading(ui, "chatgpt", "ChatGPT", &mut s.chatgpt);
                widgets::hint(
                    ui,
                    "Active plans refresh every 5 minutes through their own CLIs.",
                );
            } else {
                widgets::hint(
                    ui,
                    "Show Claude, Grok and ChatGPT usage using the CLI logins on this computer.",
                );
            }
        },
    );
    s.ai_plans = plans;
}

fn alerts(ui: &mut Ui, s: &mut TopbarSettings) {
    let colors = defaults(s);
    let mut enabled = s.alerts;
    widgets::section(
        ui,
        "Alert thresholds",
        |ui| toggle(ui, &mut enabled, "Highlight high readings"),
        |ui| {
            if !s.alerts {
                widgets::hint(
                    ui,
                    "Readings keep their own colors. Your thresholds are saved.",
                );
                return;
            }
            widgets::hint(ui, "Change colors in the bar and dropdown at these levels.");
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 7.0), Sense::hover());
            let c = topbar::colors(s);
            for (lo, hi, color) in [
                (0, s.warn_at, pal().surface_hover),
                (s.warn_at, s.crit_at, hex(&c["warn"])),
                (s.crit_at, 100, hex(&c["crit"])),
            ] {
                let x = |v| r.left() + r.width() * f32::from(v) / 100.0;
                ui.painter().rect_filled(
                    Rect::from_min_max(pos2(x(lo), r.top()), pos2(x(hi), r.bottom())),
                    2.0,
                    color,
                );
            }
            row(ui, "Warning", |ui| {
                color_button(ui, "warn", "Warning", &mut s.colors, &colors["warn"]);
                slider(
                    ui,
                    "warning",
                    &mut s.warn_at,
                    1..=s.crit_at.saturating_sub(1).max(1),
                    "%",
                );
            });
            row(ui, "Critical", |ui| {
                color_button(ui, "crit", "Critical", &mut s.colors, &colors["crit"]);
                slider(
                    ui,
                    "critical",
                    &mut s.crit_at,
                    s.warn_at.saturating_add(1).min(100)..=100,
                    "%",
                );
            });
        },
    );
    s.alerts = enabled;
    if !enabled {
        return;
    }
    widgets::section(
        ui,
        "Rules by reading",
        |_| {},
        |ui| {
            for (key, label) in COLOR_KEYS {
                if matches!(key, "network" | "warn" | "crit")
                    || (!s.ai_plans && matches!(key, "claude" | "grok" | "chatgpt"))
                {
                    continue;
                }
                ui.push_id(key, |ui| {
                    let mut rule = s.rule(key);
                    let mode = match s.alert_rules.get(key) {
                        None => "shared",
                        Some(r) if r.enabled => "custom",
                        _ => "off",
                    };
                    let mut next = mode.to_string();
                    row(ui, label, |ui| {
                        choice(
                            ui,
                            key,
                            &mut next,
                            &[
                                ("shared", "Use defaults"),
                                ("custom", "Custom"),
                                ("off", "Off"),
                            ],
                        );
                        if rule.enabled {
                            widgets::hint(ui, &format!("{}%  /  {}%", rule.warn_at, rule.crit_at));
                        }
                    });
                    if next == "shared" {
                        s.alert_rules.remove(key);
                        return;
                    }
                    rule.enabled = next == "custom";
                    if rule.enabled {
                        row(ui, "Warning", |ui| {
                            slider(
                                ui,
                                "warn",
                                &mut rule.warn_at,
                                1..=rule.crit_at.saturating_sub(1).max(1),
                                "%",
                            )
                        });
                        row(ui, "Critical", |ui| {
                            slider(
                                ui,
                                "crit",
                                &mut rule.crit_at,
                                rule.warn_at.saturating_add(1).min(100)..=100,
                                "%",
                            )
                        });
                    }
                    s.alert_rules.insert(key.into(), rule);
                });
            }
        },
    );
}
