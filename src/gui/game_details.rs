//! The dialog for the tags of the game on the board. It also saves the game to
//! the open database.

use eframe::egui::{self, RichText, Vec2};

use crate::gui::theme;

/// The tags with a field of their own: name, caption and hint.
const FIELDS: [(&str, &str, &str); 11] = [
    ("Event", "Event", ""),
    ("Site", "Site", ""),
    ("Date", "Date", "YYYY.MM.DD"),
    ("Round", "Round", ""),
    ("White", "White", "Surname, First name"),
    ("Black", "Black", "Surname, First name"),
    ("WhiteElo", "White Elo", ""),
    ("BlackElo", "Black Elo", ""),
    ("ECO", "ECO", ""),
    ("Annotator", "Annotator", ""),
    ("TimeControl", "Time control", ""),
];

/// Every PGN game has these, with a placeholder when they are not known.
const REQUIRED: [&str; 6] = ["Event", "Site", "Date", "Round", "White", "Black"];

/// The results a game can have.
const RESULTS: [&str; 4] = ["1-0", "0-1", "1/2-1/2", "*"];

/// The value of a required tag that is not known.
fn placeholder(name: &str) -> &'static str {
    match name {
        "Date" => "????.??.??",
        _ => "?",
    }
}

/// The tags of a game nobody has described yet.
pub fn empty_tags() -> Vec<(String, String)> {
    REQUIRED
        .iter()
        .map(|name| (name.to_string(), placeholder(name).to_string()))
        .collect()
}

/// The value of tag `name`.
pub fn tag<'a>(tags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    tags.iter()
        .find(|(known, _)| known == name)
        .map(|(_, value)| value.as_str())
}

/// Give tag `name` a value, in its place or at the end.
pub fn set_tag(tags: &mut Vec<(String, String)>, name: &str, value: &str) {
    match tags.iter_mut().find(|(known, _)| known == name) {
        Some((_, old)) => *old = value.to_string(),
        None => tags.push((name.to_string(), value.to_string())),
    }
}

/// What the user did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailsOutcome {
    /// Still open.
    Open,
    /// Closed without a change.
    Cancel,
    /// Give the game these tags.
    Apply(Vec<(String, String)>),
    /// Give the game these tags and save it to the database, over the game it
    /// came from when `replace` is set.
    Save {
        /// The tags.
        tags: Vec<(String, String)>,
        /// Whether the stored game is replaced.
        replace: bool,
    },
}

/// The dialog.
pub struct GameDetails {
    /// The tags as they were.
    tags: Vec<(String, String)>,
    /// The text of each of [`FIELDS`].
    fields: [String; FIELDS.len()],
    /// The result.
    result: String,
    /// Whether the moves or the play decided the result.
    result_fixed: bool,
    /// The ECO code of the moves.
    eco: Option<String>,
}

impl GameDetails {
    /// A dialog for a game with `tags` and `result`. `eco` is the code of its
    /// moves.
    pub fn new(
        tags: Vec<(String, String)>,
        result: &str,
        result_fixed: bool,
        eco: Option<String>,
    ) -> Self {
        Self {
            fields: FIELDS.map(|(name, _, _)| shown(&tags, name)),
            tags,
            result: result.to_string(),
            result_fixed,
            eco,
        }
    }

    /// The tags with what the user typed. A tag that was not touched stays
    /// exactly as it was.
    fn edited(&self) -> Vec<(String, String)> {
        let mut tags = self.tags.clone();
        for ((name, _, _), text) in FIELDS.iter().zip(&self.fields) {
            let text = text.trim();
            if text == shown(&self.tags, name) {
                continue;
            }
            if !text.is_empty() {
                set_tag(&mut tags, name, text);
            } else if REQUIRED.contains(name) {
                set_tag(&mut tags, name, placeholder(name));
            } else {
                tags.retain(|(known, _)| known != name);
            }
        }
        set_tag(&mut tags, "Result", &self.result);
        tags
    }

    /// Draw the dialog. `database` is the title of the open database and
    /// `stored` the id of the game in it.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        database: Option<&str>,
        stored: Option<i64>,
    ) -> DetailsOutcome {
        let mut outcome = DetailsOutcome::Open;
        let mut open = true;
        egui::Window::new("Game details")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(460.0);
                egui::Grid::new("game_details")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        for ((name, caption, hint), text) in FIELDS.iter().zip(&mut self.fields) {
                            ui.label(RichText::new(*caption).color(theme::MUTED));
                            let hint = match (*name, &self.eco) {
                                ("ECO", Some(eco)) => format!("{eco} by the moves"),
                                _ => hint.to_string(),
                            };
                            ui.add(
                                egui::TextEdit::singleline(text)
                                    .hint_text(hint)
                                    .desired_width(340.0),
                            );
                            ui.end_row();
                        }
                        ui.label(RichText::new("Result").color(theme::MUTED));
                        ui.add_enabled_ui(!self.result_fixed, |ui| {
                            ui.horizontal(|ui| {
                                for result in RESULTS {
                                    ui.radio_value(&mut self.result, result.to_string(), result);
                                }
                            });
                        })
                        .response
                        .on_disabled_hover_text("The game decided this result.");
                        ui.end_row();
                    });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Apply")
                        .on_hover_text("Change the game on the board only")
                        .clicked()
                    {
                        outcome = DetailsOutcome::Apply(self.edited());
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = DetailsOutcome::Cancel;
                    }
                });
                ui.add_space(6.0);
                ui.separator();
                let Some(title) = database else {
                    ui.label(
                        RichText::new("Open or create a database to save the game there.")
                            .color(theme::MUTED),
                    );
                    return;
                };
                ui.label(RichText::new(format!("Database “{title}”")).color(theme::MUTED));
                ui.horizontal(|ui| {
                    if let Some(id) = stored {
                        if ui
                            .button(format!("Save changes to game {id}"))
                            .on_hover_text("Replaces the stored game")
                            .clicked()
                        {
                            outcome = DetailsOutcome::Save {
                                tags: self.edited(),
                                replace: true,
                            };
                        }
                    }
                    if ui.button("Save as new game").clicked() {
                        outcome = DetailsOutcome::Save {
                            tags: self.edited(),
                            replace: false,
                        };
                    }
                });
            });
        if !open || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            outcome = DetailsOutcome::Cancel;
        }
        outcome
    }
}

/// The text of a field: nothing for a placeholder.
fn shown(tags: &[(String, String)], name: &str) -> String {
    let value = tag(tags, name).unwrap_or_default().trim();
    if value == placeholder(name) || value == "?" {
        String::new()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(tags: &[(&str, &str)]) -> Vec<(String, String)> {
        tags.iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// Type `text` into the field of tag `name`.
    fn edit(details: &mut GameDetails, name: &str, text: &str) {
        let index = FIELDS
            .iter()
            .position(|(known, _, _)| *known == name)
            .unwrap();
        details.fields[index] = text.to_string();
    }

    #[test]
    fn only_edited_tags_change() {
        let tags = pairs(&[
            ("White", "A "),
            ("Lucky", "7"),
            ("Date", "?"),
            ("WhiteElo", "2000"),
            ("Result", "1-0"),
        ]);
        let mut details = GameDetails::new(tags.clone(), "1-0", false, None);
        assert_eq!(details.edited(), tags);

        edit(&mut details, "White", "");
        edit(&mut details, "WhiteElo", " ");
        edit(&mut details, "Black", " B ");
        details.result = "*".to_string();
        assert_eq!(
            details.edited(),
            pairs(&[
                ("White", "?"),
                ("Lucky", "7"),
                ("Date", "?"),
                ("Result", "*"),
                ("Black", "B"),
            ])
        );
    }

    #[test]
    fn the_dialog_is_drawn_with_and_without_a_database() {
        let ctx = egui::Context::default();
        let mut details = GameDetails::new(empty_tags(), "*", true, Some("B90".to_string()));
        for (database, stored) in [(None, None), (Some("Mine"), None), (Some("Mine"), Some(3))] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let ctx = ui.ctx().clone();
                assert_eq!(details.show(&ctx, database, stored), DetailsOutcome::Open);
            });
            output.textures_delta.clear();
        }
    }
}
