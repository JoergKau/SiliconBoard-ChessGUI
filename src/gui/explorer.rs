//! The opening explorer: what was played in the position on the board, from the
//! open database.
//!
//! [`Explorer`] decides which search runs next and keeps the answers; the app
//! runs the search in the background. [`card`] draws the answer.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use eframe::egui::{self, Color32, Rect, RichText, Sense, Ui, Vec2};
use shakmaty::Move;

use crate::database::{Explored, GameFilter, MoveCount};
use crate::gui::database_ui::grouped_number;
use crate::gui::theme;

/// Answers kept before the memory is cleared.
const MAX_RESULTS: usize = 500;

/// A search the app has to run.
#[derive(Clone, Debug)]
pub struct ExplorerSearch {
    /// What the answer must be handed back with.
    pub generation: u64,
    /// Set when the answer is not wanted any more.
    pub cancel: Arc<AtomicBool>,
}

/// The searches and their answers.
#[derive(Default)]
pub struct Explorer {
    /// The database and the filter the answers are for.
    source: Option<(PathBuf, GameFilter)>,
    /// Position key → answer.
    results: HashMap<u64, Result<Explored, String>>,
    /// The position that is being looked up.
    running: Option<(u64, Arc<AtomicBool>)>,
    /// Goes up when the answers become useless.
    generation: u64,
}

impl Explorer {
    /// Forget every answer, because the database has changed.
    pub fn reset(&mut self) {
        if let Some((_, cancel)) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.results.clear();
        self.generation += 1;
    }

    /// The search to start for position `key`, if one is needed. Only one runs
    /// at a time; one for another position is stopped.
    pub fn next(
        &mut self,
        path: &PathBuf,
        filter: &GameFilter,
        key: u64,
    ) -> Option<ExplorerSearch> {
        let same = self
            .source
            .as_ref()
            .is_some_and(|(old_path, old_filter)| old_path == path && old_filter == filter);
        if !same {
            self.reset();
            self.source = Some((path.clone(), filter.clone()));
        }
        if let Some((running, cancel)) = &self.running {
            if *running != key {
                cancel.store(true, Ordering::Relaxed);
            }
            return None;
        }
        if self.results.contains_key(&key) {
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.running = Some((key, cancel.clone()));
        Some(ExplorerSearch {
            generation: self.generation,
            cancel,
        })
    }

    /// The answer of a search; `None` when it was stopped.
    pub fn finish(&mut self, generation: u64, key: u64, outcome: Option<Result<Explored, String>>) {
        if generation != self.generation {
            return;
        }
        self.running = None;
        if let Some(outcome) = outcome {
            if self.results.len() >= MAX_RESULTS {
                self.results.clear();
            }
            self.results.insert(key, outcome);
        }
    }

    /// The answer for position `key`, once it is there.
    pub fn result(&self, key: u64) -> Option<&Result<Explored, String>> {
        self.results.get(&key)
    }
}

/// What the user asked for on the card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerAction {
    /// Play this move.
    Play(Move),
    /// List the games with the position.
    ShowGames,
}

/// Draw the card. `filtered` says whether a filter of the browser is in use,
/// `playable` whether a click may play a move.
pub fn card(
    ui: &mut Ui,
    title: &str,
    result: Option<&Result<Explored, String>>,
    filtered: bool,
    playable: bool,
) -> Option<ExplorerAction> {
    let mut action = None;
    egui::Frame::new()
        .fill(theme::CARD_BG)
        .corner_radius(4.0)
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Opening explorer: {title}"))
                        .color(theme::NEON_CYAN)
                        .small(),
                );
                if filtered {
                    ui.label(RichText::new("filtered").color(theme::ALERT_YELLOW).small())
                        .on_hover_text(
                            "Only the games that match the filters of the database window",
                        );
                }
            });
            let explored = match result {
                None => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(RichText::new("Searching…").color(theme::MUTED));
                    });
                    return;
                }
                Some(Err(err)) => {
                    ui.colored_label(theme::DANGER_RED, err);
                    return;
                }
                Some(Ok(explored)) => explored,
            };
            if explored.total.games == 0 {
                ui.label(RichText::new("No game has this position.").color(theme::MUTED));
                return;
            }
            ui.horizontal(|ui| {
                ui.label(summary(&explored.total));
                if ui.small_button("Show games").clicked() {
                    action = Some(ExplorerAction::ShowGames);
                }
            });
            egui::Grid::new("opening_explorer")
                .striped(true)
                .spacing([10.0, 3.0])
                .show(ui, |ui| {
                    for heading in [
                        "Move",
                        "Games",
                        "White / draw / Black",
                        "Score",
                        "Elo",
                        "Last",
                    ] {
                        ui.label(RichText::new(heading).color(theme::MUTED).small());
                    }
                    ui.end_row();
                    for entry in &explored.moves {
                        let button = egui::Button::new(RichText::new(&entry.san).strong());
                        if ui.add_enabled(playable, button).clicked() {
                            action = Some(ExplorerAction::Play(entry.m));
                        }
                        let share = entry.count.games as f64 * 100.0 / explored.total.games as f64;
                        ui.label(format!(
                            "{} ({share:.0} %)",
                            grouped_number(entry.count.games)
                        ));
                        result_bar(ui, &entry.count);
                        ui.label(score_text(&entry.count));
                        ui.label(or_dash(
                            entry.count.average_elo().map(|elo| elo.to_string()),
                        ));
                        let year = Some(entry.count.last_year).filter(|year| *year > 0);
                        ui.label(or_dash(year.map(|year| year.to_string())));
                        ui.end_row();
                    }
                });
        });
    action
}

/// `12.123 games, White scores 54.3 %`.
fn summary(count: &MoveCount) -> String {
    let games = grouped_number(count.games);
    match count.white_score() {
        Some(score) => format!("{games} games, White scores {score:.1} %"),
        None => format!("{games} games"),
    }
}

/// White's score as text.
fn score_text(count: &MoveCount) -> String {
    or_dash(count.white_score().map(|score| format!("{score:.0} %")))
}

/// A dash for a value nobody knows.
fn or_dash(text: Option<String>) -> String {
    text.unwrap_or_else(|| "–".to_string())
}

/// The shares of the results as one bar.
fn result_bar(ui: &mut Ui, count: &MoveCount) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(130.0, 14.0), Sense::hover());
    let decided = count.white + count.draw + count.black;
    if decided > 0 {
        let parts = [
            (count.white, Color32::from_gray(0xe0)),
            (count.draw, Color32::from_gray(0x88)),
            (count.black, Color32::from_gray(0x18)),
        ];
        let mut left = rect.left();
        for (games, color) in parts {
            let width = rect.width() * games as f32 / decided as f32;
            let part = Rect::from_min_size(egui::pos2(left, rect.top()), Vec2::new(width, 14.0));
            ui.painter().rect_filled(part, 0.0, color);
            left += width;
        }
    }
    response.on_hover_text(format!(
        "White won {}, {} drawn, Black won {}",
        grouped_number(count.white),
        grouped_number(count.draw),
        grouped_number(count.black)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer() -> Option<Result<Explored, String>> {
        Some(Ok(Explored::default()))
    }

    #[test]
    fn one_search_runs_at_a_time_and_answers_are_kept() {
        let mut explorer = Explorer::default();
        let (path, all) = (PathBuf::from("a.sbd"), GameFilter::default());
        let first = explorer.next(&path, &all, 1).unwrap();
        assert!(explorer.next(&path, &all, 1).is_none(), "it is running");
        assert!(!first.cancel.load(Ordering::Relaxed));
        assert!(explorer.next(&path, &all, 2).is_none(), "one at a time");
        assert!(first.cancel.load(Ordering::Relaxed));
        explorer.finish(first.generation, 1, None);
        let second = explorer.next(&path, &all, 2).unwrap();
        explorer.finish(second.generation, 2, answer());
        assert!(explorer.result(2).is_some());
        assert!(explorer.next(&path, &all, 2).is_none(), "known");
    }

    #[test]
    fn another_filter_or_a_change_makes_the_answers_useless() {
        let mut explorer = Explorer::default();
        let (path, all) = (PathBuf::from("a.sbd"), GameFilter::default());
        let first = explorer.next(&path, &all, 1).unwrap();
        let some = GameFilter {
            player: "x".to_string(),
            ..GameFilter::default()
        };
        let second = explorer.next(&path, &some, 1).unwrap();
        assert!(first.cancel.load(Ordering::Relaxed));
        explorer.finish(first.generation, 1, answer());
        assert!(explorer.result(1).is_none(), "an answer to the old filter");
        explorer.finish(second.generation, 1, answer());
        explorer.reset();
        assert!(explorer.next(&path, &some, 1).is_some());
    }

    #[test]
    fn the_card_is_drawn_in_every_state() {
        let mut count = MoveCount::default();
        count.add(0, Some(2_400), 20_240_101);
        count.add(3, None, 0);
        let m = crate::chess::GameState::new().legal_moves_from(shakmaty::Square::A2)[0];
        let explored = Explored {
            total: count,
            moves: vec![crate::database::model::ExploredMove {
                m,
                san: "a3".to_string(),
                count,
            }],
        };
        assert_eq!(summary(&count), "2 games, White scores 100.0 %");
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for result in [
                None,
                Some(Err("broken".to_string())),
                Some(Ok(Explored::default())),
                Some(Ok(explored.clone())),
            ] {
                assert_eq!(card(ui, "Mine", result.as_ref(), true, true), None);
            }
        });
        output.textures_delta.clear();
    }
}
