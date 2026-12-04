//! The command card: the ffmpeg command line, in a resizable card under the
//! table, toggled by the terminal button in the sources card.
//!
//! It mirrors `Project::to_args()` live *until the user edits it* — then it
//! becomes an escape hatch: `InterlaceApp::command_edit` holds the edited text,
//! an amber "Edited" marker appears (and the box outline turns amber), and Run
//! executes that text verbatim (see `run::run_raw`). Reset drops back to the
//! live view. The validation hints under the table hide while it's edited,
//! since they describe the table, not the edited text.
//!
//! Copy confirms itself: for `COPIED_FOR` seconds after a click it turns green
//! and reads "Copied", because the clipboard gives no feedback of its own.

use super::widgets::{self, section_label};
use super::{InterlaceApp, theme};
use egui::{Margin, RichText, Stroke, vec2};
use egui_phosphor::regular as icon;

/// How long, in seconds, the Copy button reads "Copied" after a click.
const COPIED_FOR: f64 = 1.5;

/// The command card, filling the resizable bottom panel it's drawn into.
pub(super) fn show_command(ui: &mut egui::Ui, app: &mut InterlaceApp) {
    let edited = app.command_edit.is_some();
    // The edited buffer if the user has taken the escape hatch, otherwise the
    // live model command — recomputed each frame so it tracks edits made
    // elsewhere. When edited we don't build the model command at all: it isn't
    // shown, and `to_args()` allocates the whole arg vector every frame.
    let mut text = match &app.command_edit {
        Some(edited) => edited.clone(),
        None => match &app.project {
            // Quoted so an edit round-trips through `run::tokenize`.
            Some(p) => format!("ffmpeg {}", crate::run::join_args(&p.to_args())),
            None => String::new(),
        },
    };
    let mut reset = false;
    let mut copy = false;
    let height = ui.available_height();
    let now = ui.input(|i| i.time);
    let copied = app.command_copied_at.is_some_and(|t| now - t < COPIED_FOR);

    widgets::card_fill(ui, height, Margin::symmetric(10, 8), |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            ui.set_min_height(24.0);
            section_label(ui, "COMMAND");
            if edited {
                ui.add_space(4.0);
                let (dot, _) = ui.allocate_exact_size(vec2(7.0, 7.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 3.5, theme::WARNING);
                widgets::line(ui, RichText::new("Edited. No longer matches the table.").size(12.0).color(theme::WARNING));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().button_padding = vec2(8.0, 2.0);
                let small = |glyph, label| widgets::button(RichText::new(widgets::with_icon(glyph, label)).size(12.0));
                copy = if copied {
                    ui.add(copied_button()).on_hover_text("Copied to the clipboard").clicked()
                } else {
                    ui.add(small(icon::COPY, "Copy")).on_hover_text("Copy the command").clicked()
                };
                if edited {
                    reset = ui
                        .add(small(icon::ARROW_COUNTER_CLOCKWISE, "Reset"))
                        .on_hover_text("Go back to the command the table builds")
                        .clicked();
                }
            });
        });

        let stroke = if edited { theme::WARNING } else { theme::STROKE };
        egui::Frame::NONE
            .fill(theme::FIELD)
            .stroke(Stroke::new(1.0, stroke))
            .corner_radius(6)
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                let size = ui.available_size();
                egui::ScrollArea::vertical()
                    .id_salt("command_scroll")
                    .auto_shrink([false, false])
                    .max_height(size.y)
                    .show(ui, |ui| {
                        let response = ui.add_sized(
                            vec2(size.x, (size.y - 2.0).max(20.0)),
                            egui::TextEdit::multiline(&mut text)
                                .frame(egui::Frame::NONE)
                                .font(egui::FontId::monospace(12.5))
                                .text_color(theme::CODE)
                                .margin(Margin::ZERO),
                        );
                        if response.changed() {
                            // First keystroke takes the escape hatch; further edits update it.
                            app.command_edit = Some(text.clone());
                        }
                    });
            });
    });

    if copy {
        ui.ctx().copy_text(text);
        app.command_copied_at = Some(now);
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(COPIED_FOR));
    } else if let Some(t) = app.command_copied_at.filter(|_| copied) {
        // Wake up to turn the button back once the moment is over, even if
        // nothing else repaints meanwhile.
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64((t + COPIED_FOR - now).max(0.0)));
    }
    if reset {
        app.command_edit = None;
    }
}

/// The Copy button's confirmation state: a check mark and "Copied" in the
/// success green on a faint green fill, at the small command-card text size.
fn copied_button() -> egui::Button<'static> {
    let text = RichText::new(widgets::with_icon(icon::CHECK, "Copied")).size(12.0).color(theme::SUCCESS);
    widgets::button(text)
        .fill(theme::tint(theme::SUCCESS, 28))
        .stroke(Stroke::new(1.0, theme::SUCCESS))
}
