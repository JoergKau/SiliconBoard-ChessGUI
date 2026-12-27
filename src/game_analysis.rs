//! Automatic analysis of a whole game: an engine evaluates every position of
//! the main line, weak moves get a mark and, if wanted, the better line.
//!
//! The evaluations are written into the comments as `[%eval …]`, the way other
//! programs do it. The curve in the evaluation panel is drawn from there, so
//! it also works for games that were analysed elsewhere.
//!
//! [`GameAnalysis`] is only told what the engine found. The app starts the
//! searches.

use shakmaty::{Color, Position};

use crate::chess::annotation;
use crate::chess::game_tree::NodeId;
use crate::chess::GameState;
use crate::engine::protocol::{EngineStats, GoControl};
use crate::engine::{Score, SearchGoal, SearchPosition};
use crate::gui::eval_panel::{format_score_white, white_point_of_view};

/// How much of the winning chance (0 to 100) a move has to give away for `?!`,
/// `?` and `??`. These are the limits Lichess uses.
const LOSSES: [(f64, u8); 3] = [(15.0, 4), (10.0, 2), (5.0, 6)];

/// The longest line added for a weak move, in half-moves.
const LINE_LENGTH: usize = 10;

/// What the user can choose for an analysis.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AnalysisOptions {
    /// The engine to use.
    pub slot: usize,
    /// How long it thinks about each position.
    pub move_ms: u64,
    /// Whether the better line is added to weak moves.
    pub add_lines: bool,
}

/// What the engine found out about a position.
#[derive(Clone, Debug)]
struct Found {
    /// The evaluation from White's point of view.
    score: Score,
    /// The best line in UCI notation.
    line: Vec<String>,
}

/// A running analysis.
pub struct GameAnalysis {
    options: AnalysisOptions,
    /// [`GameState::id`] of the game.
    game: u64,
    /// The moves of its main line. Position `i` is the one before move `i`.
    moves: Vec<NodeId>,
    /// The result for each position, the last one included.
    found: Vec<Option<Found>>,
    /// The position that is being evaluated. The analysis goes backwards, so
    /// the engine already remembers what comes after a position.
    current: usize,
    /// The game before the analysis.
    before: GameState,
    /// Whether the engine was analysing before.
    was_on: bool,
}

impl GameAnalysis {
    /// Start at the end of `game`. `None` when there is nothing to analyse.
    pub fn new(game: &GameState, options: AnalysisOptions, was_on: bool) -> Option<Self> {
        let moves = game.tree().main_line();
        let last = moves.len();
        // A finished game needs no engine to judge its last position.
        let over = game.final_position().is_game_over();
        let current = last.checked_sub(usize::from(over))?;
        (last > 0).then(|| Self {
            options,
            game: game.id(),
            found: vec![None; last + 1],
            moves,
            current,
            before: game.clone(),
            was_on,
        })
    }

    /// The engine this runs on.
    pub fn slot(&self) -> usize {
        self.options.slot
    }

    /// Whether the engine was analysing before.
    pub fn was_on(&self) -> bool {
        self.was_on
    }

    /// The game before the analysis.
    pub fn into_before(self) -> GameState {
        self.before
    }

    /// Whether `game` still is the game that is analysed.
    pub fn fits(&self, game: &GameState) -> bool {
        self.game == game.id() && game.tree().main_line() == self.moves
    }

    /// Positions done and positions in all.
    pub fn progress(&self) -> (usize, usize) {
        let all = self.moves.len() + 1;
        (all - 1 - self.current, all)
    }

    /// The position to search now.
    pub fn position(&self, game: &GameState) -> SearchPosition {
        let mut game = game.clone();
        game.goto_node(self.node_before(self.current));
        SearchPosition::from(&game)
    }

    /// How to search it.
    pub fn goal(&self) -> SearchGoal {
        SearchGoal::Evaluate(GoControl::MoveTime(self.options.move_ms))
    }

    /// The move that leads to position `index`.
    fn node_before(&self, index: usize) -> Option<NodeId> {
        index.checked_sub(1).map(|before| self.moves[before])
    }

    /// Take what the engine found about the current position, and annotate
    /// `game` with it. Returns whether that was the last position.
    pub fn record(&mut self, game: &mut GameState, stats: &EngineStats) -> bool {
        let index = self.current;
        let node = self.node_before(index);
        if let Some(score) = stats.score {
            let white_to_move = game.position_after(node).turn() == Color::White;
            let score = white_point_of_view(score, white_to_move);
            if let Some(node) = node {
                game.annotate(|tree| annotation::set_eval(tree.comments_mut(Some(node)), score));
            }
            self.found[index] = Some(Found {
                score,
                line: stats.pv.clone(),
            });
            self.judge(game, index);
        }
        self.current = index.saturating_sub(1);
        index == 0
    }

    /// Mark the move after position `index` when it was a weak one.
    fn judge(&self, game: &mut GameState, index: usize) {
        let (Some(before), Some(&node)) = (&self.found[index], self.moves.get(index)) else {
            return;
        };
        let position = game.position_after(self.node_before(index));
        let mover = position.turn();
        let after = match &self.found[index + 1] {
            Some(found) => winning_chance(found.score),
            None => match finished_chance(game.position_after(Some(node))) {
                Some(chance) => chance,
                None => return,
            },
        };
        let played = &game.tree().node(node).ply;
        let best = before.line.first().is_some_and(|best| {
            best.parse::<shakmaty::uci::UciMove>()
                .ok()
                .and_then(|uci| uci.to_move(position).ok())
                == Some(played.move_)
        });
        let loss = match mover {
            Color::White => winning_chance(before.score) - after,
            Color::Black => after - winning_chance(before.score),
        };
        let Some((_, nag)) = LOSSES.iter().find(|(limit, _)| loss >= *limit && !best) else {
            return;
        };
        if game.tree().node(node).nags.iter().all(|nag| *nag > 6) {
            game.toggle_nag(node, *nag);
        }
        if self.options.add_lines {
            let line = &before.line[..before.line.len().min(LINE_LENGTH)];
            game.add_line(self.node_before(index), line);
        }
    }
}

/// White's winning chance in percent for an evaluation from White's point of
/// view.
fn winning_chance(score: Score) -> f64 {
    match score {
        Score::Mate(moves) if moves > 0 => 100.0,
        Score::Mate(_) => 0.0,
        Score::Cp(cp) => 100.0 / (1.0 + (-0.003_682_08 * f64::from(cp)).exp()),
    }
}

/// White's winning chance in a finished game.
fn finished_chance(position: &shakmaty::Chess) -> Option<f64> {
    if position.is_checkmate() {
        return Some(match position.turn() {
            Color::White => 0.0,
            Color::Black => 100.0,
        });
    }
    position.is_game_over().then_some(50.0)
}

/// A move of the main line in the evaluation curve.
#[derive(Clone, Debug, PartialEq)]
pub struct CurvePoint {
    /// The move.
    pub node: NodeId,
    /// White's winning chance after it in percent, when it is known.
    pub chance: Option<f64>,
    /// `?`, `??` or `?!` as a NAG.
    pub mark: Option<u8>,
    /// The move with its number and evaluation.
    pub label: String,
}

/// How one player did.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayerReport {
    /// Moves marked `?!`.
    pub inaccuracies: usize,
    /// Moves marked `?`.
    pub mistakes: usize,
    /// Moves marked `??`.
    pub blunders: usize,
    /// How many centipawns each move lost on average.
    pub average_loss: Option<u32>,
}

/// The evaluations in a game, ready to be drawn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Curve {
    /// One point for each move of the main line.
    pub points: Vec<CurvePoint>,
    /// White's and Black's report.
    pub players: [PlayerReport; 2],
}

impl Curve {
    /// Read the evaluations of `game`. `None` when it has none.
    pub fn read(game: &GameState) -> Option<Self> {
        let tree = game.tree();
        let mut curve = Self::default();
        let mut losses = [(0i64, 0i64); 2];
        let mut before: Option<Score> = None;
        let mut evaluated = false;
        for id in tree.main_line() {
            let node = tree.node(id);
            let score = annotation::eval_of(&node.comments);
            evaluated |= score.is_some();
            let position = game.position_after(node.parent);
            let side = usize::from(position.turn() == Color::Black);
            let mark = node
                .nags
                .iter()
                .copied()
                .find(|nag| matches!(nag, 2 | 4 | 6));
            let report = &mut curve.players[side];
            match mark {
                Some(2) => report.mistakes += 1,
                Some(4) => report.blunders += 1,
                Some(_) => report.inaccuracies += 1,
                None => {}
            }
            if let (Some(before), Some(after)) = (before, score) {
                let lost = centipawns(before) - centipawns(after);
                let lost = if side == 0 { lost } else { -lost };
                losses[side].0 += i64::from(lost.max(0));
                losses[side].1 += 1;
            }
            let dots = if side == 0 { "." } else { "..." };
            let evaluation = score.map_or(String::new(), |score| {
                format!("  {}", format_score_white(score))
            });
            curve.points.push(CurvePoint {
                node: id,
                chance: score
                    .map(winning_chance)
                    .or_else(|| finished_chance(&node.ply.after)),
                mark,
                label: format!(
                    "{}{dots} {}{}{evaluation}",
                    position.fullmoves(),
                    node.ply.san,
                    mark.map_or(String::new(), annotation::nag_text)
                ),
            });
            before = score;
        }
        for (report, (sum, count)) in curve.players.iter_mut().zip(losses) {
            report.average_loss = (count > 0).then(|| (sum / count) as u32);
        }
        evaluated.then_some(curve)
    }
}

/// An evaluation as a number to calculate with. More than ten pawns are not
/// told apart, or one lost mate would hide everything else.
fn centipawns(score: Score) -> i32 {
    match score {
        Score::Cp(cp) => cp.clamp(-1_000, 1_000),
        Score::Mate(moves) if moves > 0 => 1_000,
        Score::Mate(_) => -1_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chess::pgn;

    /// What an engine says about a position, for the side to move.
    fn stats(cp: i32, line: &[&str]) -> EngineStats {
        EngineStats {
            score: Some(Score::Cp(cp)),
            pv: line.iter().map(|m| m.to_string()).collect(),
            ..EngineStats::default()
        }
    }

    const OPTIONS: AnalysisOptions = AnalysisOptions {
        slot: 0,
        move_ms: 100,
        add_lines: true,
    };

    #[test]
    fn a_blunder_is_marked_with_the_better_line() {
        // 2.Qh5 Ke7?? loses to 3.Qxe5#.
        let mut game = pgn::parse_pgn("1. e4 e5 2. Qh5 Ke7 3. Qxe5# 1-0").unwrap();
        let mut run = GameAnalysis::new(&game, OPTIONS, false).unwrap();
        assert_eq!(run.progress(), (1, 6), "the mate needs no engine");
        let answers = [
            // Before 3.Qxe5#, 2...Ke7, 2.Qh5, 1...e5 and 1.e4.
            EngineStats {
                score: Some(Score::Mate(1)),
                pv: vec!["h5e5".into()],
                ..EngineStats::default()
            },
            stats(40, &["b8c6", "f1c4", "g7g6"]),
            stats(30, &["g1f3", "b8c6"]),
            stats(-35, &["e7e5"]),
            stats(30, &["e2e4"]),
        ];
        for (index, answer) in answers.iter().enumerate() {
            assert!(run.fits(&game));
            let position = run.position(&game);
            assert_eq!(position.moves.len(), 4 - index);
            assert_eq!(run.record(&mut game, answer), index == 4);
        }
        let text = pgn::to_pgn(&game, None).replace('\n', " ");
        let moves = text.split("  ").last().unwrap().trim();
        assert_eq!(
            moves,
            "1. e4 {[%eval 0.35]} 1... e5 {[%eval 0.30]} 2. Qh5 $6 {[%eval -0.40]} \
             (2. Nf3 Nc6) 2... Ke7 $4 {[%eval #1]} (2... Nc6 3. Bc4 g6) 3. Qxe5# 1-0"
        );

        let curve = Curve::read(&game).unwrap();
        assert_eq!(curve.points.len(), 5);
        assert_eq!(curve.points[3].label, "2... Ke7??  #1");
        assert_eq!(curve.points[4].chance, Some(100.0), "mate");
        assert_eq!(curve.players[0].inaccuracies, 1);
        assert_eq!(curve.players[0].average_loss, Some(70));
        assert_eq!(curve.players[1].blunders, 1);
        assert_eq!(curve.players[1].average_loss, Some(1_040 / 2));
        assert_eq!(run.into_before().tree().main_line().len(), 5);
    }

    #[test]
    fn marks_of_the_user_stay_and_a_changed_game_is_noticed() {
        let mut game = pgn::parse_pgn("1. f3 $1 e5 *").unwrap();
        let options = AnalysisOptions {
            add_lines: false,
            ..OPTIONS
        };
        let mut run = GameAnalysis::new(&game, options, true).unwrap();
        run.record(&mut game, &stats(-200, &["g2g3"]));
        run.record(&mut game, &stats(200, &["e7e5"]));
        run.record(&mut game, &stats(30, &["e2e4"]));
        let f3 = game.tree().main_line()[0];
        assert_eq!(game.tree().node(f3).nags, [1]);
        assert_eq!(game.tree().children(None).len(), 1, "no line was wanted");
        assert!(run.fits(&game), "annotations do not change the game");
        game.goto_end();
        game.apply_uci("g2g4").unwrap();
        assert!(!run.fits(&game));
    }

    #[test]
    fn games_without_moves_or_evaluations_have_nothing_to_show() {
        assert!(GameAnalysis::new(&GameState::new(), OPTIONS, false).is_none());
        let game = pgn::parse_pgn("1. e4 {good} e5 *").unwrap();
        assert_eq!(Curve::read(&game), None);
    }

    #[test]
    fn winning_chances_grow_with_the_evaluation() {
        assert_eq!(winning_chance(Score::Cp(0)), 50.0);
        assert!((winning_chance(Score::Cp(100)) - 59.1).abs() < 0.1);
        assert_eq!(winning_chance(Score::Mate(3)), 100.0);
        assert_eq!(winning_chance(Score::Mate(-3)), 0.0);
    }
}
