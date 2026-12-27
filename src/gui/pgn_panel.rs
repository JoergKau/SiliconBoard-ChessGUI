//! Move list along the bottom: the game with its variations, marks and
//! comments, the current move highlighted, and buttons to step through it.
//!
//! Above the moves are the marks and the comment of the current move. A right
//! click on any move offers the same and more. The panel only reports what the
//! user asked for as a [`MoveListAction`]; the app changes the game.

use std::sync::Arc;

use eframe::egui::{self, Align, Color32, Galley, RichText, Ui, WidgetText};
use shakmaty::Position;

use crate::chess::annotation;
use crate::chess::game_tree::{NodeId, TreeItem};
use crate::chess::pgn::{PgnCollection, PgnResult};
use crate::chess::GameState;
use crate::gui::{figurines, theme};

/// What the user asked for in the move list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveListAction {
    /// Show the first position.
    First,
    /// Step back.
    Previous,
    /// Step forward.
    Next,
    /// Show the end of the line.
    Last,
    /// Show the position after this move.
    Show(NodeId),
    /// Switch a mark on or off.
    ToggleNag(NodeId, u8),
    /// Change the comment after a move, or before the first one.
    SetComment(Option<NodeId>, String),
    /// Remove the comment in front of a variation.
    ClearBefore(NodeId),
    /// Move the variation around this move one place up.
    Promote(NodeId),
    /// Make the line of this move the game itself.
    MakeMain(NodeId),
    /// Delete this move and what follows it.
    Delete(NodeId),
    /// Delete the variation this move is in.
    DeleteVariation(NodeId),
    /// Take back the last deletion or game analysis.
    Undo,
}

/// What the move list has to know besides the game.
#[derive(Copy, Clone, Debug, Default)]
pub struct MoveListOptions<'a> {
    /// Whether the game may be changed.
    pub editable: bool,
    /// Whether a running game waits because an earlier move is shown.
    pub browsing: bool,
    /// What can be taken back, such as `delete`.
    pub undo: Option<&'a str>,
    /// Draw `♘f3` instead of `Nf3`.
    pub figurines: bool,
    /// The result, shown after the last move.
    pub result: Option<&'a str>,
}

/// What the move list keeps between frames.
#[derive(Default)]
pub struct MoveList {
    /// The game text with its layouts, and what it was made from: the game,
    /// its revision and the figurine setting.
    drawn: Option<((u64, u64, bool), Vec<Drawn>)>,
    /// The comment being edited, with the game and move it belongs to.
    comment: String,
    comment_of: Option<(u64, Option<NodeId>)>,
    /// The game and move shown last, to scroll when they change.
    shown: Option<(u64, Option<NodeId>)>,
}

/// A piece of the game text, ready to be drawn.
enum Drawn {
    /// A move number.
    Number(String),
    /// A move with its marks.
    Move {
        node: NodeId,
        text: Arc<Galley>,
        /// Commands of other programs in its comments, for the tooltip.
        hover: String,
    },
    /// A comment.
    Comment(String),
    /// A variation begins.
    Open(usize),
    /// A variation ends.
    Close(usize),
}

impl MoveList {
    /// Draw the move list and return what the user asked for.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        game: &GameState,
        options: MoveListOptions,
    ) -> Option<MoveListAction> {
        let mut action = None;
        let current = game.current_node();
        ui.horizontal(|ui| {
            for (text, hover, step) in [
                ("|<", "Start of game", MoveListAction::First),
                ("<", "Previous move (←)", MoveListAction::Previous),
                (">", "Next move (→)", MoveListAction::Next),
                (">|", "Latest position (End)", MoveListAction::Last),
            ] {
                if ui.button(text).on_hover_text(hover).clicked() {
                    action = Some(step);
                }
            }
            if options.browsing {
                ui.label(
                    RichText::new("browsing history — board is read-only")
                        .color(theme::ALERT_YELLOW),
                );
            }
            if options.editable {
                self.editor(ui, game, options, &mut action);
            }
        });

        let key = (game.id(), game.revision(), options.figurines);
        if self.drawn.as_ref().is_none_or(|(drawn, _)| *drawn != key) {
            self.drawn = Some((key, layout(ui, game, options.figurines)));
        }
        let follow = self.shown != Some((game.id(), current));
        self.shown = Some((game.id(), current));
        let drawn = self.drawn.as_ref().map_or(&[][..], |(_, drawn)| drawn);

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                ui.horizontal_wrapped(|ui| {
                    for item in drawn {
                        match item {
                            Drawn::Number(number) => {
                                ui.label(RichText::new(number).color(theme::MUTED).monospace());
                            }
                            Drawn::Comment(text) => {
                                ui.label(RichText::new(text).color(theme::PGN_COMMENT));
                            }
                            Drawn::Open(depth) => {
                                // Variations of the game itself get lines of
                                // their own; deeper ones stay in the text.
                                if *depth == 1 {
                                    ui.end_row();
                                    ui.add_space(16.0);
                                }
                                ui.label(RichText::new("(").color(theme::MUTED));
                            }
                            Drawn::Close(depth) => {
                                ui.label(RichText::new(")").color(theme::MUTED));
                                if *depth == 1 {
                                    ui.end_row();
                                }
                            }
                            Drawn::Move { node, text, hover } => {
                                let shown = current == Some(*node);
                                let mut response = ui
                                    .selectable_label(shown, WidgetText::Galley(Arc::clone(text)));
                                if !hover.is_empty() {
                                    response = response.on_hover_text(hover);
                                }
                                if response.clicked() {
                                    action = Some(MoveListAction::Show(*node));
                                }
                                if follow && shown {
                                    response.scroll_to_me(Some(Align::Center));
                                }
                                if options.editable {
                                    response.context_menu(|ui| {
                                        edit_menu(ui, game, *node, &mut action);
                                    });
                                }
                            }
                        }
                    }
                    if let Some(result) = options.result {
                        ui.label(
                            RichText::new(result)
                                .color(theme::NEON_CYAN)
                                .monospace()
                                .strong(),
                        );
                    }
                });
                if drawn.is_empty() {
                    ui.label(
                        RichText::new("No moves yet — play one on the board.").color(theme::MUTED),
                    );
                }
            });
        action
    }

    /// The marks and the comment of the current move.
    fn editor(
        &mut self,
        ui: &mut Ui,
        game: &GameState,
        options: MoveListOptions,
        action: &mut Option<MoveListAction>,
    ) {
        let current = game.current_node();
        ui.separator();
        for (glyph, nag) in annotation::MOVE_MARKS {
            let set = current.is_some_and(|node| game.tree().node(node).nags.contains(&nag));
            let button = ui.add_enabled(
                current.is_some(),
                egui::Button::selectable(set, RichText::new(glyph).color(mark_color(nag))),
            );
            if let (true, Some(node)) = (button.clicked(), current) {
                *action = Some(MoveListAction::ToggleNag(node, nag));
            }
        }
        ui.add_enabled_ui(current.is_some(), |ui| {
            ui.menu_button("Edit", |ui| {
                if let Some(node) = current {
                    edit_menu(ui, game, node, action);
                }
            })
            .response
            .on_hover_text("Marks, variations and deleting; also a right click on a move");
        });
        if let Some(what) = options.undo {
            if ui.button(format!("Undo {what}")).clicked() {
                *action = Some(MoveListAction::Undo);
            }
        }

        // The text being typed stays as it is until another move is shown or
        // the comment changes elsewhere.
        let text = annotation::text_of(game.tree().comments(current));
        let typed: Vec<&str> = self.comment.split_whitespace().collect();
        if self.comment_of != Some((game.id(), current)) || typed.join(" ") != text {
            self.comment = text;
            self.comment_of = Some((game.id(), current));
        }
        let hint = match current {
            Some(_) => "comment on this move",
            None => "comment before the first move",
        };
        let field = ui.add(
            egui::TextEdit::singleline(&mut self.comment)
                .hint_text(hint)
                .text_color(theme::PGN_COMMENT)
                .desired_width(f32::INFINITY),
        );
        if field.changed() {
            *action = Some(MoveListAction::SetComment(current, self.comment.clone()));
        }
    }
}

/// The entries that change a move and its line.
fn edit_menu(ui: &mut Ui, game: &GameState, node: NodeId, action: &mut Option<MoveListAction>) {
    let tree = game.tree();
    let nags = &tree.node(node).nags;
    let mut chosen = None;
    ui.horizontal(|ui| {
        for (glyph, nag) in annotation::MOVE_MARKS {
            let text = RichText::new(glyph).color(mark_color(nag));
            if ui.selectable_label(nags.contains(&nag), text).clicked() {
                chosen = Some(MoveListAction::ToggleNag(node, nag));
            }
        }
    });
    ui.menu_button("Position", |ui| {
        for (glyph, nag, meaning) in annotation::POSITION_MARKS {
            let text = format!("{glyph}  {meaning}");
            if ui.selectable_label(nags.contains(&nag), text).clicked() {
                chosen = Some(MoveListAction::ToggleNag(node, nag));
            }
        }
    });
    if !tree.node(node).before.is_empty() && ui.button("Delete comment in front").clicked() {
        chosen = Some(MoveListAction::ClearBefore(node));
    }
    ui.separator();
    let in_variation = !tree.is_main(node);
    for (label, step) in [
        ("Move variation up", MoveListAction::Promote(node)),
        ("Make this the main line", MoveListAction::MakeMain(node)),
        ("Delete variation", MoveListAction::DeleteVariation(node)),
    ] {
        if ui
            .add_enabled(in_variation, egui::Button::new(label))
            .on_disabled_hover_text("Only for a move in a variation.")
            .clicked()
        {
            chosen = Some(step);
        }
    }
    if ui.button("Delete from this move on").clicked() {
        chosen = Some(MoveListAction::Delete(node));
    }
    if chosen.is_some() {
        *action = chosen;
        ui.close();
    }
}

/// The colour of a move mark: the worse the move, the redder.
fn mark_color(nag: u8) -> Color32 {
    match nag {
        1 | 3 => theme::NEON_GREEN,
        2 => theme::MISTAKE_ORANGE,
        4 => theme::DANGER_RED,
        6 => theme::ALERT_YELLOW,
        _ => theme::NEON_CYAN,
    }
}

/// Lay out the game text.
fn layout(ui: &Ui, game: &GameState, figurines: bool) -> Vec<Drawn> {
    let body = egui::TextStyle::Body.resolve(ui.style());
    let mut drawn = Vec::new();
    for item in game.items() {
        match item {
            TreeItem::Open { depth } => drawn.push(Drawn::Open(depth)),
            TreeItem::Close { depth } => drawn.push(Drawn::Close(depth)),
            TreeItem::Comment { text, .. } => {
                let text = annotation::split_commands(&text).0;
                if !text.is_empty() {
                    drawn.push(Drawn::Comment(text));
                }
            }
            TreeItem::Move {
                node: id,
                number,
                depth,
            } => {
                let node = game.tree().node(id);
                let white_moved = node.ply.after.turn() == shakmaty::Color::Black;
                // PGN repeats the number after every comment, but one without
                // text is not shown.
                if white_moved || !matches!(drawn.last(), Some(Drawn::Move { .. })) {
                    drawn.extend(number.map(Drawn::Number));
                }
                let color = match (white_moved, depth) {
                    (true, 0) => theme::WHITE_MOVE,
                    (false, 0) => theme::BLACK_MOVE,
                    (true, _) => theme::WHITE_VARIATION,
                    (false, _) => theme::BLACK_VARIATION,
                };
                let san = node.ply.san.to_string();
                let mut job = figurines::san_job(ui, &san, color, figurines);
                for nag in &node.nags {
                    let space = if *nag <= 6 { 0.0 } else { 4.0 };
                    let format = egui::TextFormat::simple(body.clone(), mark_color(*nag));
                    job.append(&annotation::nag_text(*nag), space, format);
                }
                let commands: Vec<&str> = node
                    .comments
                    .iter()
                    .flat_map(|comment| annotation::split_commands(comment).1)
                    .collect();
                drawn.push(Drawn::Move {
                    node: id,
                    text: ui.ctx().fonts_mut(|fonts| fonts.layout_job(job)),
                    hover: commands.join(" "),
                });
            }
        }
    }
    drawn
}

/// What the PGN games list asked for this frame.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GameListAction {
    /// Nothing changed.
    None,
    /// Load the game at this zero-based index.
    Select(usize),
    /// The user pressed **Close**.
    Close,
}

/// Smallest full width of the game table. When the list is narrower than this,
/// it keeps the table at this width and shows a horizontal scrollbar instead
/// of squeezing the columns.
const MIN_TABLE_WIDTH: f32 = 900.0;

/// The multi-game PGN list docked inside the right dashboard, below the two
/// engine cards. A title strip names the collection and carries the
/// **Close** button; clicking a row loads that game into the normal bottom
/// move list, and the list stays open so another game can be picked.
pub fn show_game_list_panel(
    ui: &mut Ui,
    collection: &PgnCollection,
    selected: usize,
) -> GameListAction {
    let mut action = GameListAction::None;

    // Title strip: collection name and game count on the left, Close on the
    // right.
    let bar_width = ui.available_width();
    let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(bar_width, 38.0), egui::Sense::hover());
    ui.painter().rect_filled(bar_rect, 0.0, theme::TOOLBAR_BG);
    let inner = bar_rect.shrink2(egui::vec2(8.0, 6.0));
    ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} — {} games",
                    collection.name,
                    collection.games.len()
                ))
                .size(15.0)
                .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("Close").min_size(egui::vec2(80.0, 26.0)))
                    .clicked()
                {
                    action = GameListAction::Close;
                }
            });
        });
    });
    ui.label(
        RichText::new("Click a game to load it in the move list below.")
            .size(12.0)
            .color(theme::MUTED),
    );

    let list_action = game_list(ui, collection, selected);
    if list_action != GameListAction::None {
        action = list_action;
    }
    action
}

/// The game list itself. Returns the selected game, if one was clicked.
///
/// This is a plain scrollable list rather than a table: every row spans the
/// full table width, the columns are distributed across that width, and the
/// whole row is clickable. The list scrolls vertically and horizontally; the
/// column captions stay put while the rows scroll under them.
fn game_list(ui: &mut Ui, collection: &PgnCollection, selected: usize) -> GameListAction {
    let mut action = GameListAction::None;
    let header_height = 24.0;
    let row_height = 22.0;
    // Tournament PGNs carry a `Termination` tag (e.g. "Black wins on time").
    // Show it next to the result when the file has it.
    let show_termination = collection
        .games
        .iter()
        .any(|game| !game.termination.is_empty());

    let content_width = ui.available_width().max(MIN_TABLE_WIDTH);
    #[cfg(test)]
    LAST_LIST_WIDTH.store(content_width as u32, std::sync::atomic::Ordering::Relaxed);
    let mut headers = vec!["#", "White", "Black", "Result"];
    if show_termination {
        headers.push("Termination");
    }
    headers.extend(["Date", "Event"]);

    // Reserve the caption strip. The captions are painted after the table
    // below, shifted by the table's horizontal scroll offset, so they stay in
    // step with the columns while the rows scroll under the strip.
    let width = ui.available_width();
    let (header_rect, _) =
        ui.allocate_exact_size(egui::vec2(width, header_height), egui::Sense::hover());
    ui.painter()
        .rect_filled(header_rect, 0.0, theme::TOOLBAR_BG);

    ui.separator();

    let out = egui::ScrollArea::both()
        .id_salt("pgn_games_table")
        .auto_shrink([false, false])
        .show_rows(ui, row_height, collection.games.len(), |ui, rows| {
            // Keep the table wider than the strip could ever squeeze it, so
            // the horizontal scrollbar appears instead of shrinking a column.
            ui.set_min_width(MIN_TABLE_WIDTH);
            let width = ui.available_width().max(MIN_TABLE_WIDTH);
            let widths = column_widths(width, show_termination);
            for index in rows {
                let entry = &collection.games[index];
                let (rect, response) =
                    ui.allocate_exact_size(egui::vec2(width, row_height), egui::Sense::click());
                let fill = if index == selected {
                    Some(ui.visuals().selection.bg_fill)
                } else if response.hovered() {
                    Some(ui.visuals().widgets.hovered.bg_fill)
                } else if index % 2 == 1 {
                    Some(ui.visuals().faint_bg_color)
                } else {
                    None
                };
                if let Some(fill) = fill {
                    ui.painter().rect_filled(rect, 0.0, fill);
                }

                let number = format!("#{}", entry.number);
                let result = entry.result.map_or("*", PgnResult::token);
                let date = if entry.date == "????.??.??" {
                    ""
                } else {
                    entry.date.as_str()
                };
                let mut cells = vec![
                    number.as_str(),
                    entry.white.as_str(),
                    entry.black.as_str(),
                    result,
                ];
                if show_termination {
                    cells.push(entry.termination.as_str());
                }
                cells.extend([date, entry.event.as_str()]);
                paint_list_row(ui, rect, &widths, &cells, theme::TEXT, 0.0);

                if response.clicked() {
                    action = GameListAction::Select(index);
                }
                response.on_hover_cursor(egui::CursorIcon::PointingHand);
            }
        });

    // The column captions, painted over the reserved strip and moved by the
    // table's horizontal offset, so they always label the visible columns.
    paint_list_row(
        ui,
        header_rect,
        &column_widths(content_width, show_termination),
        &headers,
        theme::TEXT,
        out.state.clamped_offset().x,
    );

    action
}

/// Width of the list columns for a given total width. The first columns get a
/// proportional share; `Event` takes the rest so the row always fills the
/// available width.
fn column_widths(total: f32, show_termination: bool) -> Vec<f32> {
    let number = (total * 0.05).clamp(40.0, 64.0);
    let white = (total * 0.19).clamp(90.0, 340.0);
    let black = (total * 0.19).clamp(90.0, 340.0);
    let result = (total * 0.08).clamp(44.0, 110.0);
    let date = (total * 0.10).clamp(64.0, 160.0);
    if show_termination {
        let termination = (total * 0.22).clamp(120.0, 340.0);
        let event = (total - number - white - black - result - termination - date).max(100.0);
        vec![number, white, black, result, termination, date, event]
    } else {
        let event = (total - number - white - black - result - date).max(120.0);
        vec![number, white, black, result, date, event]
    }
}

/// Draw one row of the list. Text is clipped to its column so long names do
/// not run into the next column. `offset_x` shifts the row left by the table's
/// horizontal scroll offset; the data rows pass `0.0`.
fn paint_list_row(
    ui: &Ui,
    rect: egui::Rect,
    widths: &[f32],
    cells: &[&str],
    color: egui::Color32,
    offset_x: f32,
) {
    let painter = ui.painter();
    let font = egui::FontId::proportional(14.0);
    let mut x = rect.left() - offset_x;
    for (text, width) in cells.iter().zip(widths.iter()) {
        let cell = egui::Rect::from_min_max(
            egui::pos2(x, rect.top()),
            egui::pos2(x + width, rect.bottom()),
        );
        painter.with_clip_rect(cell.intersect(ui.clip_rect())).text(
            egui::pos2(x + 6.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            *text,
            font.clone(),
            color,
        );
        x += width;
    }
}

#[cfg(test)]
static LAST_LIST_WIDTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    /// Draw the move list of `game` once.
    fn draw(list: &mut MoveList, game: &GameState, options: MoveListOptions) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 400.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            assert_eq!(list.show(ui, game, options), None);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn an_annotated_game_is_laid_out_and_kept_until_it_changes() {
        let text = "{Start} 1. e4 $1 {[%eval 0.3] good} (1. d4 d5 (1... Nf6)) 1... e5 $18 1-0";
        let mut game = crate::chess::pgn::parse_pgn(text).unwrap();
        let mut list = MoveList::default();
        let options = MoveListOptions {
            editable: true,
            result: Some("1-0"),
            ..MoveListOptions::default()
        };
        draw(&mut list, &game, options);
        let (key, drawn) = list.drawn.as_ref().unwrap();
        assert_eq!(*key, (game.id(), game.revision(), false));
        let hover = drawn.iter().find_map(|item| match item {
            Drawn::Move { hover, .. } => Some(hover.as_str()),
            _ => None,
        });
        assert_eq!(hover, Some("[%eval 0.3]"));
        let comments: Vec<&str> = drawn
            .iter()
            .filter_map(|item| match item {
                Drawn::Comment(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(comments, ["Start", "good"], "commands are not shown");
        assert_eq!(list.comment, "", "e5 has no comment");

        // The field follows the board.
        game.goto_ply(1);
        draw(&mut list, &game, options);
        assert_eq!(list.comment, "good");
        game.goto_start();
        draw(&mut list, &game, options);
        assert_eq!(list.comment, "Start");
        // Text being typed is not tidied up under the cursor.
        list.comment = "Start  ".to_string();
        draw(&mut list, &game, options);
        assert_eq!(list.comment, "Start  ");
    }

    #[test]
    fn the_multi_game_list_lays_out() {
        let text = "[Event \"One\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n\n[Event \"Two\"]\n[White \"C\"]\n[Black \"D\"]\n[Result \"0-1\"]\n\n1. d4 d5 0-1\n";
        let collection = crate::chess::pgn::parse_pgn_collection(text).unwrap();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 400.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let _ = show_game_list_panel(ui, &collection, 0);
        });
        output.textures_delta.clear();
        let width = LAST_LIST_WIDTH.load(std::sync::atomic::Ordering::Relaxed);
        println!("PGN games list table width: {width}");
        assert!(width > 700, "the table must span the panel, got {width}");
    }

    #[test]
    fn the_game_list_fills_the_available_width_or_scrolls() {
        let text = "[Event \"One\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n\n[Event \"Two\"]\n[White \"C\"]\n[Black \"D\"]\n[Result \"0-1\"]\n\n1. d4 d5 0-1\n";
        let collection = crate::chess::pgn::parse_pgn_collection(text).unwrap();
        let ctx = egui::Context::default();

        // A panel that is wide enough: the table spans all of it.
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 600.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.set_width(1200.0);
            let action = game_list(ui, &collection, 0);
            assert_eq!(action, GameListAction::None);
        });
        output.textures_delta.clear();
        let width = LAST_LIST_WIDTH.load(std::sync::atomic::Ordering::Relaxed) as f32;
        assert!(
            (width - 1200.0).abs() < 30.0,
            "the table must fill the available width, got {width}"
        );

        // A narrow panel keeps the table at its minimum width, so a
        // horizontal scrollbar appears instead of squeezing the columns.
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            ui.set_width(800.0);
            let _ = game_list(ui, &collection, 0);
        });
        output.textures_delta.clear();
        let width = LAST_LIST_WIDTH.load(std::sync::atomic::Ordering::Relaxed) as f32;
        assert!(
            width >= MIN_TABLE_WIDTH,
            "a narrow list must keep the table at its minimum width for the \
             horizontal scrollbar, got {width}"
        );
    }

    #[test]
    fn a_black_move_has_a_number_only_after_something_visible() {
        let text = "1. e4 {[%eval 0.3]} e5 2. Nf3 {!} Nc6 (2... d6) 3. Bb5 *";
        let game = crate::chess::pgn::parse_pgn(text).unwrap();
        let ctx = egui::Context::default();
        let mut numbers = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            numbers = layout(ui, &game, false)
                .into_iter()
                .filter_map(|drawn| match drawn {
                    Drawn::Number(number) => Some(number),
                    _ => None,
                })
                .collect();
        });
        output.textures_delta.clear();
        assert_eq!(numbers, ["1.", "2.", "2...", "2...", "3."]);
    }
}
