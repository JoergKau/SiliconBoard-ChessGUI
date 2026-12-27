//! Data types shared by the database store, its queries and the UI.
//!
//! Nothing in this module touches SQLite; [`store`](super::store) and
//! [`query`](super::query) turn these structures into statements. Keeping the
//! types separate means the browser window can be laid out and tested without
//! a database file.

use std::time::Duration;

use shakmaty::{Bitboard, Board, Chess, Color, Move, Position, Rank, Role};

use crate::chess::GameState;

/// A database as the UI shows it: identity plus the headline counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseInfo {
    /// The `.sbd` file.
    pub path: std::path::PathBuf,
    /// `db_info.title` — the name the user gave it.
    pub title: String,
    /// `db_info.description`, empty when none was given.
    pub description: String,
    /// Games in the file, including games marked deleted.
    pub game_count: u64,
    /// Unix seconds when the file was created.
    pub created_at: i64,
}

/// Counts shown on the database overview screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DbStats {
    /// Games that are not marked deleted.
    pub games: u64,
    /// Distinct player names used by those games.
    pub players: u64,
    /// Distinct event names used by those games.
    pub events: u64,
}

/// Which side the player and Elo filters apply to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SideFilter {
    /// Both sides: the player name may match either player, and an Elo range
    /// must hold for **both** players of the game.
    #[default]
    Either,
    /// Only the White player.
    White,
    /// Only the Black player.
    Black,
}

impl SideFilter {
    /// Label for the UI selector.
    pub fn label(self) -> &'static str {
        match self {
            SideFilter::Either => "Both sides",
            SideFilter::White => "White",
            SideFilter::Black => "Black",
        }
    }
}

/// The result values a search may return. All three are on by default; a
/// filter with none selected matches nothing, which is what the checkboxes
/// then say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResultMask {
    /// `1-0`.
    pub white: bool,
    /// `1/2-1/2`.
    pub draw: bool,
    /// `0-1`.
    pub black: bool,
}

impl Default for ResultMask {
    fn default() -> Self {
        Self {
            white: true,
            draw: true,
            black: true,
        }
    }
}

impl ResultMask {
    /// Whether at least one result is selected.
    pub fn any(self) -> bool {
        self.white || self.draw || self.black
    }

    /// The `games.result` codes this mask allows (0 white, 1 black, 2 draw).
    pub fn codes(self) -> Vec<i64> {
        let mut codes = Vec::new();
        if self.white {
            codes.push(0);
        }
        if self.draw {
            codes.push(2);
        }
        if self.black {
            codes.push(1);
        }
        codes
    }
}

/// One search. An empty field means "no restriction"; the UI keeps the raw
/// text and [`Default`] is the unfiltered search.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GameFilter {
    /// Substring of the player name, matched against the normalised form
    /// (`carlsen magnus`), so "Carlsen, M." is found by `carlsen m`.
    pub player: String,
    /// When true, [`player`](Self::player) must match a stored name exactly
    /// (after normalisation) instead of as a substring. The autocomplete sets
    /// this when the user picks a name, so `NN` does not also return `EveAnn`.
    pub player_exact: bool,
    /// Which side [`player`](Self::player) applies to.
    pub side: SideFilter,
    /// Inclusive Elo window; `None` bounds are ignored.
    pub elo_min: Option<u16>,
    /// Upper inclusive Elo bound.
    pub elo_max: Option<u16>,
    /// Substring of the event name.
    pub event: String,
    /// Results to include.
    pub results: ResultMask,
    /// First year (inclusive), when set.
    pub year_from: Option<i32>,
    /// Last year (inclusive), when set.
    pub year_to: Option<i32>,
    /// First and last ECO code (inclusive), when set.
    pub eco: Option<(String, String)>,
    /// Fewest full moves, when set.
    pub moves_min: Option<u32>,
    /// Most full moves, when set.
    pub moves_max: Option<u32>,
    /// Substring of the annotator's name.
    pub annotator: String,
    /// The pieces that must have been left at some point of the game.
    pub material: Option<Material>,
    /// A position the game must have contained.
    pub position: Option<PositionTarget>,
    /// Include games marked deleted.
    pub include_deleted: bool,
}

/// The ECO codes a filter text stands for: `B90`, `B9`, `B` or `B80-B99`.
pub fn parse_eco_range(text: &str) -> Option<(String, String)> {
    let code = |text: &str, fill: char| -> Option<String> {
        let text = text.trim().to_ascii_uppercase();
        let mut chars = text.chars();
        let valid = matches!(chars.next(), Some('A'..='E'))
            && text.len() <= 3
            && chars.all(|c| c.is_ascii_digit());
        valid.then(|| {
            let missing = 3 - text.len();
            text + &fill.to_string().repeat(missing)
        })
    };
    let (from, to) = text.split_once('-').unwrap_or((text, text));
    let range = (code(from, '0')?, code(to, '9')?);
    (range.0 <= range.1).then_some(range)
}

/// The pieces both sides have, whichever side is which.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Material {
    /// Pawns, knights, bishops, rooks and queens of the two sides.
    sides: [[u8; 5]; 2],
}

impl Material {
    /// Read a text like `KRP-KR`, `RPP v R` or `Q 4P / Q 3P`. The kings may be
    /// left out.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_uppercase();
        let (first, second) = text.split_once(['-', 'V', '/', ':'])?;
        let side = |text: &str| -> Option<[u8; 5]> {
            let mut pieces = [0u8; 5];
            let mut count: Option<u8> = None;
            for c in text.chars().filter(|c| !c.is_whitespace()) {
                let role = match c {
                    'P' => 0,
                    'N' => 1,
                    'B' => 2,
                    'R' => 3,
                    'Q' => 4,
                    'K' if count.is_none() => continue,
                    '1'..='8' if count.is_none() => {
                        count = c.to_digit(10).map(|digit| digit as u8);
                        continue;
                    }
                    _ => return None,
                };
                pieces[role] = pieces[role].checked_add(count.take().unwrap_or(1))?;
            }
            (count.is_none() && pieces.iter().map(|n| u32::from(*n)).sum::<u32>() <= 15)
                .then_some(pieces)
        };
        Some(Self {
            sides: [side(first)?, side(second)?],
        })
    }

    /// All pieces including the kings.
    pub fn pieces(&self) -> usize {
        2 + self
            .sides
            .iter()
            .flatten()
            .map(|n| usize::from(*n))
            .sum::<usize>()
    }

    /// Whether these are the pieces on `board`.
    pub fn is_on(&self, board: &Board) -> bool {
        let side = |color: Color| {
            [
                Role::Pawn,
                Role::Knight,
                Role::Bishop,
                Role::Rook,
                Role::Queen,
            ]
            .map(|role| (board.by_color(color) & board.by_role(role)).count() as u8)
        };
        let [first, second] = &self.sides;
        let (white, black) = (side(Color::White), side(Color::Black));
        (white == *first && black == *second) || (white == *second && black == *first)
    }
}

/// What was played in a position, from all games of a database.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Explored {
    /// The position's own numbers.
    pub total: MoveCount,
    /// The moves played there, the most frequent one first.
    pub moves: Vec<ExploredMove>,
}

/// One move in the opening explorer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExploredMove {
    /// The move.
    pub m: Move,
    /// The move in SAN.
    pub san: String,
    /// Its numbers.
    pub count: MoveCount,
}

/// A stored game as it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbGame {
    /// `games.id`.
    pub id: i64,
    /// Its PGN text.
    pub text: String,
}

/// How games went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MoveCount {
    /// All games, those without a result included.
    pub games: u64,
    /// Games White won.
    pub white: u64,
    /// Drawn games.
    pub draw: u64,
    /// Games Black won.
    pub black: u64,
    /// Sum and number of the ratings of the player to move.
    pub elo: (u64, u64),
    /// Year of the latest game, 0 when unknown.
    pub last_year: i64,
}

impl MoveCount {
    /// Count a game: its `games.result` code, the rating of the player to move
    /// and its `date_key`.
    pub fn add(&mut self, result: i64, elo: Option<i64>, date_key: i64) {
        self.games += 1;
        match result {
            0 => self.white += 1,
            1 => self.black += 1,
            2 => self.draw += 1,
            _ => {}
        }
        if let Some(elo) = elo.and_then(|elo| u64::try_from(elo).ok()) {
            self.elo.0 += elo;
            self.elo.1 += 1;
        }
        self.last_year = self.last_year.max(date_key / 10_000);
    }

    /// White's points in percent, from the games with a result.
    pub fn white_score(&self) -> Option<f64> {
        let decided = self.white + self.draw + self.black;
        (decided > 0).then(|| (self.white as f64 + self.draw as f64 / 2.0) * 100.0 / decided as f64)
    }

    /// The average rating of the players who were to move.
    pub fn average_elo(&self) -> Option<u64> {
        self.elo.0.checked_div(self.elo.1)
    }
}

/// The position a search looks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionTarget {
    /// Its pieces.
    pub board: Board,
    /// The side to move.
    pub turn: Color,
    /// Its Polyglot key, which adds castling rights and en passant.
    pub key: u64,
}

impl PositionTarget {
    /// Whether `position` is the one searched for.
    pub fn is(&self, position: &Chess) -> bool {
        position.board() == &self.board
            && position.turn() == self.turn
            && crate::chess::game_state::position_key(position) == self.key
    }

    /// Whether a game can still get here from `board`: pieces never come back,
    /// and neither does a pawn that has left its first square.
    pub fn can_follow(&self, board: &Board) -> bool {
        let at_home = |board: &Board| {
            board.pawns()
                & ((board.white() & Bitboard::from(Rank::Second))
                    | (board.black() & Bitboard::from(Rank::Seventh)))
        };
        board.occupied().count() >= self.board.occupied().count()
            && at_home(&self.board).is_subset(at_home(board))
    }
}

impl From<&GameState> for PositionTarget {
    /// The position at the game's cursor.
    fn from(game: &GameState) -> Self {
        let position = game.position();
        Self {
            board: position.board().clone(),
            turn: position.turn(),
            key: game.zobrist(),
        }
    }
}

/// A column the game table can be sorted by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortKey {
    /// Insertion order (the default: newest import last).
    #[default]
    Id,
    /// `date_key`.
    Date,
    /// White's rating.
    WhiteElo,
    /// Black's rating.
    BlackElo,
    /// Number of half-moves.
    PlyCount,
    /// ECO code.
    Eco,
    /// White's name.
    WhiteName,
    /// Black's name.
    BlackName,
}

/// Ascending or descending.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortDir {
    /// Smallest first.
    Asc,
    /// Largest first.
    #[default]
    Desc,
}

impl SortDir {
    /// The SQL keyword.
    pub fn sql(self) -> &'static str {
        match self {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        }
    }
}

/// One row of the game table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameRow {
    /// `games.id`, used to load the game.
    pub id: i64,
    /// White player as written.
    pub white: String,
    /// Black player as written.
    pub black: String,
    /// White's rating, when the PGN had one.
    pub white_elo: Option<i64>,
    /// Black's rating, when the PGN had one.
    pub black_elo: Option<i64>,
    /// `yyyymmdd`; 0 when the year is unknown.
    pub date_key: i64,
    /// `1-0`, `0-1`, `1/2-1/2` or `*`.
    pub result: String,
    /// Event name, empty when the PGN had none.
    pub event: String,
    /// ECO code, empty when the PGN had none.
    pub eco: String,
    /// Mainline half-moves.
    pub ply_count: i64,
    /// Bit 0 is the deleted flag, bit 1 variations, bit 2 comments, bit 3 NAGs.
    pub flags: i64,
}

impl GameRow {
    /// `2024.05.12`, `2024.??.??` or `????.??.??` as a PGN would show it.
    pub fn date_text(&self) -> String {
        date_key_text(self.date_key)
    }
}

/// Format a `yyyymmdd` key the way PGN does (`2024.05.12`).
pub fn date_key_text(date_key: i64) -> String {
    if date_key <= 0 {
        return "????.??.??".to_string();
    }
    let year = date_key / 10_000;
    let month = (date_key / 100) % 100;
    let day = date_key % 100;
    format!("{year:04}.{month:02}.{day:02}")
}

/// One page of the game table.
#[derive(Clone, Debug, Default)]
pub struct GamePage {
    /// Rows for the requested page, in the requested order.
    pub rows: Vec<GameRow>,
    /// Whether another page follows.
    pub has_more: bool,
}

/// What an import did, for the status line and the dialog.
#[derive(Clone, Debug, Default)]
pub struct ImportSummary {
    /// Games written to the database.
    pub imported: u64,
    /// Games already present (same dedupe fingerprint).
    pub duplicates: u64,
    /// Games that could not be read (with move validation, or from a damaged
    /// Scid file).
    pub skipped: u64,
    /// Wall-clock time the import took.
    pub elapsed: Duration,
    /// The user cancelled; the games up to that point are kept.
    pub cancelled: bool,
    /// First few reasons a game was skipped, for the dialog's details line.
    pub reasons: Vec<String>,
}

/// Progress of a running database job (import, export, upgrade).
#[derive(Clone, Copy, Debug, Default)]
pub struct JobProgress {
    /// Games processed so far.
    pub games: u64,
    /// Total games, when known up front (Scid knows it, PGN does not).
    pub total_games: Option<u64>,
    /// Source bytes consumed.
    pub bytes: u64,
    /// Source size in bytes (0 when unknown).
    pub total_bytes: u64,
}

impl JobProgress {
    /// Fraction done in `0.0..=1.0`, preferring the game count when known.
    pub fn fraction(&self) -> f32 {
        if let Some(total) = self.total_games.filter(|total| *total > 0) {
            return (self.games as f32 / total as f32).clamp(0.0, 1.0);
        }
        if self.total_bytes > 0 {
            return (self.bytes as f32 / self.total_bytes as f32).clamp(0.0, 1.0);
        }
        0.0
    }

    /// Whether a real total is known, so a percentage bar is meaningful.
    ///
    /// Housekeeping jobs first have to scan the database to find their work;
    /// until that scan returns a total, the UI shows a spinner instead of a
    /// bar frozen at 0 %.
    pub fn is_determinate(&self) -> bool {
        self.total_games.is_some_and(|total| total > 0) || self.total_bytes > 0
    }
}

/// How an import was asked to behave.
#[derive(Clone, Debug, Default)]
pub struct ImportOptions {
    /// Skip games with an illegal move. Otherwise they are stored too and the
    /// mistake is reported when the user opens them.
    pub validate_moves: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eco_filters_can_be_codes_prefixes_and_ranges() {
        let range = |from: &str, to: &str| Some((from.to_string(), to.to_string()));
        assert_eq!(parse_eco_range("b90"), range("B90", "B90"));
        assert_eq!(parse_eco_range(" B9 "), range("B90", "B99"));
        assert_eq!(parse_eco_range("C"), range("C00", "C99"));
        assert_eq!(parse_eco_range("B80 - C1"), range("B80", "C19"));
        for wrong in ["", "F10", "B9x", "B900", "C10-B10", "-"] {
            assert_eq!(parse_eco_range(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn material_is_read_and_found_for_both_colours() {
        let board = |fen: &str| GameState::from_fen(fen).unwrap().position().board().clone();
        let ending = Material::parse("krpp - kr").unwrap();
        assert_eq!(ending, Material::parse("R 2P v R").unwrap());
        assert_eq!(ending.pieces(), 6);
        assert!(ending.is_on(&board("4k3/r7/8/8/8/8/PP6/R3K3 w - - 0 1")));
        assert!(ending.is_on(&board("4k3/rpp5/8/8/8/8/8/R3K3 w - - 0 1")));
        assert!(!ending.is_on(&board("4k3/r7/8/8/8/8/P7/R3K3 w - - 0 1")));
        assert!(Material::parse("KP-K").is_some());
        for wrong in ["", "KRP", "KRP-KX", "9P-K", "R2-R", "8Q8R-K"] {
            assert_eq!(Material::parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn scores_leave_out_unfinished_games() {
        let mut count = MoveCount::default();
        assert_eq!(count.white_score(), None);
        for (result, elo, date) in [
            (0, Some(2_500), 20_200_101),
            (2, None, 0),
            (3, Some(2_400), 0),
        ] {
            count.add(result, elo, date);
        }
        assert_eq!((count.games, count.white_score()), (3, Some(75.0)));
        assert_eq!((count.average_elo(), count.last_year), (Some(2_450), 2_020));
    }

    #[test]
    fn a_position_is_given_up_when_it_cannot_come_any_more() {
        let after = |moves: &str| crate::chess::pgn::parse_pgn(moves).unwrap();
        let target = PositionTarget::from(&after("1. e4 e5 2. Nf3 *"));
        let possible = |moves: &str| target.can_follow(after(moves).position().board());
        assert!(possible("*"));
        assert!(possible("1. Nf3 e5 *"));
        assert!(possible("1. e4 e5 2. Nf3 *"));
        assert!(!possible("1. d4 *"), "the pawn is needed on d2");
        assert!(!possible("1. e4 e5 2. Nf3 d6 *"));
        assert!(!possible("1. Nf3 e5 2. Nxe5 *"));
    }
}
