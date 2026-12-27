//! The analysis of a whole game on screen: the dialog that starts it and the
//! card with the evaluation curve.

use eframe::egui::{self, Color32, Pos2, Rect, RichText, Sense, Shape, Stroke, Ui, Vec2};

use crate::chess::game_tree::NodeId;
use crate::game_analysis::{AnalysisOptions, Curve, CurvePoint, PlayerReport};
use crate::gui::theme;

/// Height of the curve.
const CURVE_HEIGHT: f32 = 110.0;

/// What the user asked for on the card.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum CurveAction {
    /// Show the position after this move.
    Show(NodeId),
    /// Stop the running analysis.
    Stop,
}

/// Draw the card. `current` is the point the board stands at, `progress` the
/// positions done and all positions of a running analysis.
pub fn curve_card(
    ui: &mut Ui,
    curve: Option<&Curve>,
    current: Option<usize>,
    progress: Option<(usize, usize)>,
) -> Option<CurveAction> {
    let mut action = None;
    egui::Frame::new()
        .fill(theme::CARD_BG)
        .corner_radius(4.0)
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Game evaluation")
                        .color(theme::NEON_CYAN)
                        .small(),
                );
                if let Some((done, all)) = progress {
                    ui.label(
                        RichText::new(format!("analysing, {done} of {all} positions done"))
                            .color(theme::ALERT_YELLOW)
                            .small(),
                    );
                    if ui.small_button("Stop").clicked() {
                        action = Some(CurveAction::Stop);
                    }
                }
            });
            let Some(curve) = curve else {
                return;
            };
            if let Some(node) = plot(ui, &curve.points, current) {
                action = Some(CurveAction::Show(node));
            }
            for (name, report) in ["White", "Black"].iter().zip(&curve.players) {
                ui.label(RichText::new(report_line(name, report)).small());
            }
        });
    action
}

/// One player's report as text.
fn report_line(name: &str, report: &PlayerReport) -> String {
    let loss = report.average_loss.map_or(String::new(), |loss| {
        format!(", {loss} centipawns lost per move")
    });
    let inaccuracies = match report.inaccuracies {
        1 => "1 inaccuracy".to_string(),
        count => format!("{count} inaccuracies"),
    };
    let plural = |count, word: &str| match count {
        1 => format!("1 {word}"),
        _ => format!("{count} {word}s"),
    };
    format!(
        "{name}: {inaccuracies}, {}, {}{loss}",
        plural(report.mistakes, "mistake"),
        plural(report.blunders, "blunder")
    )
}

/// Where point `index` of `count` is, from left to right.
fn x_of(rect: Rect, index: usize, count: usize) -> f32 {
    rect.left() + rect.width() * (index as f32 + 0.5) / count.max(1) as f32
}

/// The point at `x`.
fn point_at(rect: Rect, x: f32, count: usize) -> usize {
    let share = (x - rect.left()) / rect.width().max(1.0);
    ((share * count as f32).max(0.0) as usize).min(count.saturating_sub(1))
}

/// Draw White's winning chance over the game. Returns the move clicked on.
fn plot(ui: &mut Ui, points: &[CurvePoint], current: Option<usize>) -> Option<NodeId> {
    let size = Vec2::new(ui.available_width(), CURVE_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, theme::BAR_BLACK);
    let spot = |index: usize, chance: f64| {
        Pos2::new(
            x_of(rect, index, points.len()),
            rect.bottom() - rect.height() * chance as f32 / 100.0,
        )
    };
    let known: Vec<(usize, f64)> = points
        .iter()
        .enumerate()
        .filter_map(|(index, point)| Some((index, point.chance?)))
        .collect();
    let white = Color32::from_gray(0xc8);
    for pair in known.windows(2) {
        let (from, to) = (spot(pair[0].0, pair[0].1), spot(pair[1].0, pair[1].1));
        painter.add(Shape::convex_polygon(
            vec![
                from,
                to,
                Pos2::new(to.x, rect.bottom()),
                Pos2::new(from.x, rect.bottom()),
            ],
            white.gamma_multiply(0.45),
            Stroke::NONE,
        ));
        painter.line_segment([from, to], Stroke::new(1.5, white));
    }
    painter.hline(
        rect.x_range(),
        rect.center().y,
        Stroke::new(1.0, theme::MUTED.gamma_multiply(0.6)),
    );
    if let Some(index) = current {
        painter.vline(
            x_of(rect, index, points.len()),
            rect.y_range(),
            Stroke::new(1.5, theme::BLUE),
        );
    }
    for (index, chance) in known {
        let color = match points[index].mark {
            Some(4) => theme::DANGER_RED,
            Some(2) => theme::MISTAKE_ORANGE,
            Some(_) => theme::ALERT_YELLOW,
            None => continue,
        };
        painter.circle_filled(spot(index, chance), 3.5, color);
    }

    let hovered = response
        .hover_pos()
        .filter(|_| !points.is_empty())
        .map(|pos| &points[point_at(rect, pos.x, points.len())]);
    let clicked = response.clicked();
    if let Some(point) = hovered {
        response.on_hover_text_at_pointer(&point.label);
    }
    hovered.filter(|_| clicked).map(|point| point.node)
}

/// What the user did in the dialog.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AnalysisDialogOutcome {
    /// Still open.
    Open,
    /// Closed without starting.
    Cancel,
    /// Start with these options.
    Start(AnalysisOptions),
}

/// Engine → Analyse game…
pub struct AnalysisDialog {
    slot: usize,
    seconds: f64,
    add_lines: bool,
}

impl AnalysisDialog {
    /// A dialog that starts with `options`.
    pub fn new(options: AnalysisOptions) -> Self {
        Self {
            slot: options.slot,
            seconds: options.move_ms as f64 / 1_000.0,
            add_lines: options.add_lines,
        }
    }

    /// Draw the dialog. `engines` has the names of the engines that can be
    /// used; `positions` is how many there are to evaluate.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        engines: &[Option<String>; 2],
        positions: usize,
    ) -> AnalysisDialogOutcome {
        let mut outcome = AnalysisDialogOutcome::Open;
        let mut open = true;
        if engines[self.slot].is_none() {
            self.slot = engines.iter().position(Option::is_some).unwrap_or(0);
        }
        let ready = engines[self.slot].is_some() && positions > 0;
        egui::Window::new("Analyse game")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.label(
                    "The engine evaluates every position of the game and marks \
                     inaccuracies ?!, mistakes ? and blunders ??.",
                );
                ui.add_space(8.0);
                for (slot, name) in engines.iter().enumerate() {
                    let letter = char::from(b'A' + slot as u8);
                    let text = match name {
                        Some(name) => format!("Engine {letter}: {name}"),
                        None => format!("Engine {letter}: not loaded"),
                    };
                    ui.add_enabled_ui(name.is_some(), |ui| {
                        ui.radio_value(&mut self.slot, slot, text);
                    });
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("Seconds per position");
                    ui.add(
                        egui::DragValue::new(&mut self.seconds)
                            .range(0.1..=120.0)
                            .speed(0.1)
                            .max_decimals(1),
                    );
                    let total = self.seconds * positions as f64;
                    ui.label(
                        RichText::new(format!("{positions} positions, about {}", duration(total)))
                            .color(theme::MUTED),
                    );
                });
                ui.checkbox(&mut self.add_lines, "Add the better line to weak moves");
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    let start = ui
                        .add_enabled(ready, egui::Button::new("Start"))
                        .on_disabled_hover_text(if positions == 0 {
                            "The game has no moves."
                        } else {
                            "Load an engine first."
                        });
                    if start.clicked() {
                        outcome = AnalysisDialogOutcome::Start(AnalysisOptions {
                            slot: self.slot,
                            move_ms: (self.seconds * 1_000.0).round() as u64,
                            add_lines: self.add_lines,
                        });
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = AnalysisDialogOutcome::Cancel;
                    }
                });
            });
        if !open || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            outcome = AnalysisDialogOutcome::Cancel;
        }
        outcome
    }
}

/// Seconds as `40 s` or `3 min`.
fn duration(seconds: f64) -> String {
    if seconds < 90.0 {
        format!("{seconds:.0} s")
    } else {
        format!("{:.0} min", seconds / 60.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_hits_the_point_drawn_there() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 0.0), Vec2::new(200.0, 50.0));
        for index in 0..40 {
            assert_eq!(point_at(rect, x_of(rect, index, 40), 40), index);
        }
        assert_eq!(point_at(rect, 0.0, 40), 0);
        assert_eq!(point_at(rect, 999.0, 40), 39);
    }

    #[test]
    fn times_are_readable() {
        assert_eq!(duration(40.4), "40 s");
        assert_eq!(duration(180.0), "3 min");
    }

    #[test]
    fn the_card_is_drawn_for_a_game_with_gaps() {
        let text = "1. e4 {[%eval 0.3]} e5 2. Nf3 $4 {[%eval #-2]} Nc6 {[%eval 0.1]} *";
        let game = crate::chess::pgn::parse_pgn(text).unwrap();
        let curve = Curve::read(&game).unwrap();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert_eq!(curve_card(ui, Some(&curve), Some(2), Some((1, 5))), None);
            assert_eq!(curve_card(ui, None, None, Some((0, 5))), None);
        });
        output.textures_delta.clear();
        assert_eq!(
            report_line("White", &curve.players[0]),
            "White: 0 inaccuracies, 0 mistakes, 1 blunder"
        );
    }
}
