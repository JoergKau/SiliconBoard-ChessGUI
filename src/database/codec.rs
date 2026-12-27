//! How a game is stored in `games.pgn`.
//!
//! PGN repeats a lot: the tags are in the columns of the row anyway, and a
//! move in a known position is one of a few dozen. A blob therefore has one of
//! three forms, told apart by its first byte:
//!
//! | First byte | Content |
//! | --- | --- |
//! | `1` | **Compact.** Tags as references to the columns, one byte per half-move. The PGN is written again from these. |
//! | `2` | **Annotated.** One byte per half-move for the position search, then the text, deflated. |
//! | other | **Text only**, deflated or as it was ([`store::encode_pgn`]). |
//!
//! The compact form is used only when nothing but line breaks, spaces and the
//! style of the move numbers is lost. A game with comments, variations, NAGs,
//! `!?` marks or an unusual spelling keeps its text.
//!
//! **One byte per half-move:** the number of legal moves whose [`move_key`] is
//! smaller. That key depends on the squares and the promotion only, so a new
//! version of the chess library cannot change what a stored game means.
//! No position has more than 218 legal moves.

use std::fmt::Write;

use rusqlite::Row;
use shakmaty::{san::SanPlus, Chess, Color, Move, Position};

use crate::chess::game_state::GameState;
use crate::chess::openings::OpeningNames;
use crate::chess::pgn::{self, MovetextScan};

use super::model::date_key_text;
use super::store::{self, DbError};

/// First byte of a compact blob.
const COMPACT: u8 = 1;
/// First byte of an annotated blob.
const ANNOTATED: u8 = 2;

/// Bits of the second byte of a compact blob that hold the result token at the
/// end of the moves: a `games.result` code, or [`NO_RESULT`].
const RESULT_BITS: u8 = 0b111;
/// The moves end without a result token.
const NO_RESULT: u8 = 4;
/// The moves are written without `+` and `#`.
const NO_CHECK_SIGNS: u8 = 0b1000;

/// Tag names with a number of their own. The number is the place in this list
/// plus one and is stored in every compact game: **only ever append**.
const TAG_NAMES: [&str; 34] = [
    "Event",
    "Site",
    "Date",
    "Round",
    "White",
    "Black",
    "Result",
    "WhiteElo",
    "BlackElo",
    "WhiteTitle",
    "BlackTitle",
    "ECO",
    "PlyCount",
    "FEN",
    "SetUp",
    "Termination",
    "TimeControl",
    "EventDate",
    "UTCDate",
    "UTCTime",
    "Opening",
    "Variation",
    "Annotator",
    "Source",
    "SourceDate",
    "SourceTitle",
    "SourceVersion",
    "EventType",
    "WhiteFideId",
    "BlackFideId",
    "WhiteTeam",
    "BlackTeam",
    "WhiteRatingDiff",
    "BlackRatingDiff",
];
/// Set on a tag number when the value is the one [`GameColumns::tag_value`]
/// gives, so it is not stored again.
const FROM_COLUMN: u8 = 0x80;

/// The columns of a `games` row that repeat tags of the game.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GameColumns {
    /// `players.name` of White: the first spelling imported for this player.
    pub white: String,
    /// `players.name` of Black.
    pub black: String,
    /// `events.name`.
    pub event: Option<String>,
    /// `sites.name`.
    pub site: Option<String>,
    /// `Round` tag.
    pub round: Option<String>,
    /// `yyyymmdd`, 0 when unknown.
    pub date_key: i64,
    /// 0 white, 1 black, 2 draw, 3 unknown.
    pub result: i64,
    /// White's rating.
    pub white_elo: Option<i64>,
    /// Black's rating.
    pub black_elo: Option<i64>,
    /// `WhiteTitle` tag.
    pub white_title: Option<String>,
    /// `BlackTitle` tag.
    pub black_title: Option<String>,
    /// `ECO` tag.
    pub eco: Option<String>,
    /// Mainline half-moves.
    pub ply_count: i64,
    /// `FEN` tag, `None` for the normal starting position.
    pub start_fen: Option<String>,
    /// `Termination` tag.
    pub termination: Option<String>,
    /// `TimeControl` tag.
    pub time_control: Option<String>,
}

impl GameColumns {
    /// What the columns say about the tag `name`, spelled as PGN does.
    fn tag_value(&self, name: &str) -> Option<String> {
        let text = |value: &Option<String>| value.clone().unwrap_or_else(|| "?".to_string());
        let number = |value: &Option<i64>| value.map_or("?".to_string(), |value| value.to_string());
        Some(match name {
            "Event" => text(&self.event),
            "Site" => text(&self.site),
            "Date" | "EventDate" | "UTCDate" => date_key_text(self.date_key),
            "Round" => text(&self.round),
            "White" => self.white.clone(),
            "Black" => self.black.clone(),
            "Result" => result_text(self.result).to_string(),
            "WhiteElo" => number(&self.white_elo),
            "BlackElo" => number(&self.black_elo),
            "WhiteTitle" => text(&self.white_title),
            "BlackTitle" => text(&self.black_title),
            "ECO" => text(&self.eco),
            "PlyCount" => self.ply_count.to_string(),
            "FEN" => text(&self.start_fen),
            "SetUp" => "1".to_string(),
            "Termination" => text(&self.termination),
            "TimeControl" => text(&self.time_control),
            _ => return None,
        })
    }
}

/// The PGN token of a `games.result` code.
pub fn result_text(code: i64) -> &'static str {
    match code {
        0 => "1-0",
        1 => "0-1",
        2 => "1/2-1/2",
        _ => "*",
    }
}

/// The columns [`StoredGame::from_row`] reads, in its order.
pub const STORED_COLUMNS: &str = "g.pgn, w.name, b.name, e.name, s.name, g.round, g.date_key,
    g.result, g.white_elo, g.black_elo, g.white_title, g.black_title, g.eco,
    g.ply_count, g.start_fen, g.termination, g.time_control";
/// The tables [`STORED_COLUMNS`] come from.
pub const STORED_TABLES: &str = "games g
    JOIN players w ON w.id = g.white_id
    JOIN players b ON b.id = g.black_id
    LEFT JOIN events e ON e.id = g.event_id
    LEFT JOIN sites s ON s.id = g.site_id";

/// A game as it is in the database.
#[derive(Clone, Debug)]
pub struct StoredGame {
    /// `games.pgn`.
    pub blob: Vec<u8>,
    /// The columns the blob refers to.
    pub columns: GameColumns,
}

impl StoredGame {
    /// Read [`STORED_COLUMNS`], the first of which is column `at` of the row.
    pub fn from_row(row: &Row<'_>, at: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            blob: row.get(at)?,
            columns: GameColumns {
                white: row.get(at + 1)?,
                black: row.get(at + 2)?,
                event: row.get(at + 3)?,
                site: row.get(at + 4)?,
                round: row.get(at + 5)?,
                date_key: row.get(at + 6)?,
                result: row.get(at + 7)?,
                white_elo: row.get(at + 8)?,
                black_elo: row.get(at + 9)?,
                white_title: row.get(at + 10)?,
                black_title: row.get(at + 11)?,
                eco: row.get(at + 12)?,
                ply_count: row.get(at + 13)?,
                start_fen: row.get(at + 14)?,
                termination: row.get(at + 15)?,
                time_control: row.get(at + 16)?,
            },
        })
    }

    /// The game's PGN text.
    pub fn text(&self) -> Result<Vec<u8>, DbError> {
        match self.blob.first() {
            Some(&COMPACT) => self.write_pgn().map(String::into_bytes),
            Some(&ANNOTATED) => {
                let mut reader = Reader(&self.blob[1..]);
                reader.sized()?;
                store::decode_pgn(reader.0)
            }
            _ => store::decode_pgn(&self.blob),
        }
    }

    /// Write the PGN of a compact game.
    fn write_pgn(&self) -> Result<String, DbError> {
        let mut reader = Reader(&self.blob[1..]);
        let style = reader.byte()?;
        let mut tags = Reader(reader.sized()?);
        let mut out = String::with_capacity(1_024);
        while !tags.0.is_empty() {
            let number = tags.byte()?;
            let name = match number & !FROM_COLUMN {
                0 => tags.text()?,
                number => TAG_NAMES
                    .get(usize::from(number) - 1)
                    .copied()
                    .ok_or_else(corrupt)?,
            };
            if number & FROM_COLUMN == 0 {
                pgn::push_tag(&mut out, name, tags.text()?);
            } else {
                let value = self.columns.tag_value(name).ok_or_else(corrupt)?;
                pgn::push_tag(&mut out, name, &value);
            }
        }
        if !out.is_empty() {
            out.push('\n');
        }

        let mut position = start_position(self.columns.start_fen.as_deref()).ok_or_else(corrupt)?;
        let mut number = position.fullmoves().get();
        let mut lines = pgn::LineWriter::new(&mut out);
        let mut word = String::new();
        for (index, code) in reader.0.iter().enumerate() {
            if position.turn() == Color::White {
                word.clear();
                let _ = write!(word, "{number}.");
                lines.push(&word);
            } else {
                if index == 0 {
                    word.clear();
                    let _ = write!(word, "{number}...");
                    lines.push(&word);
                }
                number += 1;
            }
            let m = coded_move(&position, *code).ok_or_else(corrupt)?;
            let san = SanPlus::from_move_and_play_unchecked(&mut position, m);
            word.clear();
            let _ = if style & NO_CHECK_SIGNS == 0 {
                write!(word, "{san}")
            } else {
                write!(word, "{}", san.san)
            };
            lines.push(&word);
        }
        match style & RESULT_BITS {
            NO_RESULT => {}
            code => lines.push(result_text(i64::from(code))),
        }
        lines.finish();
        Ok(out)
    }
}

/// Play through a stored game. `visit` gets every position with the move that
/// follows, `None` after the last one, and returns whether to go on.
pub fn walk(
    blob: &[u8],
    start_fen: Option<&str>,
    mut visit: impl FnMut(&Chess, Option<Move>) -> bool,
) {
    let moves = match blob.first() {
        Some(&COMPACT) => {
            let mut reader = Reader(&blob[1..]);
            reader
                .byte()
                .and_then(|_| reader.sized())
                .map(|_| reader.0)
                .ok()
        }
        Some(&ANNOTATED) => Reader(&blob[1..]).sized().ok(),
        _ => None,
    };
    let Some(moves) = moves else {
        return walk_text(blob, visit);
    };
    let Some(mut position) = start_position(start_fen) else {
        return;
    };
    let mut moves = moves.iter();
    loop {
        let next = moves.next().and_then(|code| coded_move(&position, *code));
        if !visit(&position, next) {
            return;
        }
        let Some(m) = next else { return };
        position.play_unchecked(m);
    }
}

/// [`walk`] for a game that has only its text.
fn walk_text(blob: &[u8], mut visit: impl FnMut(&Chess, Option<Move>) -> bool) {
    let Ok(text) = store::decode_pgn(blob) else {
        return;
    };
    let Ok(import) = pgn::parse_pgn_with_report(&String::from_utf8_lossy(&text)) else {
        return;
    };
    let mut position = import.game.start_position();
    let mut moves = import.game.history().iter().map(|ply| ply.move_);
    loop {
        let next = moves.next();
        if !visit(&position, next) {
            return;
        }
        let Some(m) = next else { return };
        position.play_unchecked(m);
    }
}

/// A game ready to be stored, before its players have a row.
#[derive(Clone, Debug)]
pub enum EncodedGame {
    /// Written again from the columns and the moves.
    Compact {
        /// Second byte of the blob.
        style: u8,
        /// The tags in their order.
        tags: Vec<(String, String)>,
        /// One byte per half-move.
        moves: Vec<u8>,
    },
    /// Keeps its text.
    Text(Vec<u8>),
}

/// A game after [`encode`].
pub struct Encoding {
    /// The game.
    pub game: EncodedGame,
    /// Whether all moves are legal. When they are not, the game cannot be
    /// found by position.
    pub legal: bool,
    /// The ECO code of the opening that was played.
    pub eco: Option<&'static str>,
}

/// Encode a game from its text and what a scan of that text gave.
pub fn encode(
    text: &str,
    tags: &[(String, String)],
    movetext: &str,
    scan: &MovetextScan,
) -> Encoding {
    let start_fen = tags
        .iter()
        .find(|(name, _)| name == "FEN")
        .map(|(_, value)| value.as_str());
    let Some((start, moves)) = start_position(known(start_fen))
        .and_then(|start| encode_moves(&start, &scan.tokens).map(|moves| (start, moves)))
    else {
        return Encoding {
            game: EncodedGame::Text(store::encode_pgn(text.as_bytes())),
            legal: false,
            eco: None,
        };
    };
    let style = moves
        .check_signs
        .and_then(|signs| Some((signs, plain_result(movetext, &start)?)))
        .filter(|_| tags_are_plain(text, tags));
    let game = match style {
        Some((signs, result)) => EncodedGame::Compact {
            style: result | if signs { 0 } else { NO_CHECK_SIGNS },
            tags: tags.to_vec(),
            moves: moves.codes,
        },
        None => EncodedGame::Text(annotated(text, &moves.codes)),
    };
    Encoding {
        game,
        legal: true,
        eco: moves.eco,
    }
}

impl EncodedGame {
    /// The blob for a row with these columns.
    pub fn blob(self, columns: &GameColumns) -> Vec<u8> {
        let (style, tags, moves) = match self {
            Self::Text(blob) => return blob,
            Self::Compact { style, tags, moves } => (style, tags, moves),
        };
        let mut coded = Vec::with_capacity(32);
        for (name, value) in &tags {
            let number = TAG_NAMES
                .iter()
                .position(|known| known == name)
                .map_or(0, |index| index as u8 + 1);
            if number != 0 && columns.tag_value(name).as_ref() == Some(value) {
                coded.push(number | FROM_COLUMN);
                continue;
            }
            coded.push(number);
            if number == 0 {
                push_sized(&mut coded, name.as_bytes());
            }
            push_sized(&mut coded, value.as_bytes());
        }
        let mut blob = Vec::with_capacity(coded.len() + moves.len() + 4);
        blob.extend([COMPACT, style]);
        push_sized(&mut blob, &coded);
        blob.extend(moves);
        blob
    }
}

/// The blob of a game that keeps its text.
pub fn annotated(text: &str, moves: &[u8]) -> Vec<u8> {
    let stored = store::encode_pgn(text.as_bytes());
    let mut blob = Vec::with_capacity(stored.len() + moves.len() + 3);
    blob.push(ANNOTATED);
    push_sized(&mut blob, moves);
    blob.extend(stored);
    blob
}

/// The mainline of a game, one byte per half-move.
struct EncodedMoves {
    codes: Vec<u8>,
    /// Whether check and mate are marked — `None` when the moves are spelled
    /// in neither of the two ways the decoder can write.
    check_signs: Option<bool>,
    /// The ECO code of the last position that is in the table of openings.
    eco: Option<&'static str>,
}

/// Encode SAN moves, or `None` when one of them is not legal.
fn encode_moves(start: &Chess, tokens: &[String]) -> Option<EncodedMoves> {
    let mut position = start.clone();
    let mut codes = Vec::with_capacity(tokens.len());
    let (mut with_signs, mut without_signs) = (true, true);
    let mut spelled = String::with_capacity(8);
    let openings = OpeningNames::built_in();
    let mut eco = None;
    for token in tokens {
        let m = pgn::read_move(token, &position)?;
        let key = move_key(m);
        let smaller = position
            .legal_moves()
            .iter()
            .filter(|other| move_key(**other) < key)
            .count();
        codes.push(smaller as u8);
        let san = SanPlus::from_move_and_play_unchecked(&mut position, m);
        if codes.len() <= openings.longest() {
            eco = openings.eco_for(&position).or(eco);
        }
        spelled.clear();
        let _ = write!(spelled, "{san}");
        with_signs &= spelled == *token;
        without_signs &= spelled.trim_end_matches(['+', '#']) == token;
    }
    Some(EncodedMoves {
        codes,
        check_signs: match (with_signs, without_signs) {
            (true, _) => Some(true),
            (false, true) => Some(false),
            (false, false) => None,
        },
        eco,
    })
}

/// The move a byte stands for.
fn coded_move(position: &Chess, code: u8) -> Option<Move> {
    let mut moves = position.legal_moves();
    moves.sort_unstable_by_key(|m| move_key(*m));
    moves.get(usize::from(code)).copied()
}

/// Orders the legal moves of a position: from-square, then to-square (`a1` =
/// 0 … `h8` = 63), then the promotion (none, knight, bishop, rook, queen).
/// Castling goes from the king to the rook.
///
/// Stored games depend on this order. It must never change.
fn move_key(m: Move) -> u32 {
    let from = m.from().map_or(0, u32::from);
    let promotion = m.promotion().map_or(0, |role| match role {
        shakmaty::Role::Knight => 1,
        shakmaty::Role::Bishop => 2,
        shakmaty::Role::Rook => 3,
        _ => 4,
    });
    (from << 9) | (u32::from(m.to()) << 3) | promotion
}

/// The position a game starts from.
fn start_position(fen: Option<&str>) -> Option<Chess> {
    match fen {
        None => Some(Chess::default()),
        Some(fen) => GameState::from_fen(fen)
            .ok()
            .map(|game| game.start_position().clone()),
    }
}

/// A tag value, unless it only says "unknown".
fn known(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty() && *value != "?")
}

/// The result at the end of a movetext that holds nothing else than move
/// numbers and moves, as a code for the blob. `None` when there is more.
fn plain_result(movetext: &str, start: &Chess) -> Option<u8> {
    if movetext.contains(['{', '}', ';', '(', ')', '$', '!', '?', '%', '[']) {
        return None;
    }
    let mut result = NO_RESULT;
    let mut ply = u32::from(start.turn() == Color::Black);
    for word in movetext.split_whitespace() {
        if result != NO_RESULT {
            return None;
        }
        if let Some(code) = (0..4).find(|code| result_text(*code) == word) {
            result = code as u8;
            continue;
        }
        let digits = word.len() - word.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let after = &word[digits..];
        if digits > 0 && !after.starts_with("-0") {
            // A move number, perhaps with the move glued to it.
            let expected = start.fullmoves().get() + ply / 2;
            if !after.starts_with('.') || word[..digits].parse() != Ok(expected) {
                return None;
            }
            if after.trim_start_matches('.').is_empty() {
                continue;
            }
        }
        ply += 1;
    }
    Some(result)
}

/// Whether writing `tags` gives the tag lines of `text`.
fn tags_are_plain(text: &str, tags: &[(String, String)]) -> bool {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('['));
    let mut written = String::new();
    tags.iter().all(|(name, value)| {
        written.clear();
        pgn::push_tag(&mut written, name, value);
        lines.next() == Some(written.trim_end())
    }) && lines.next().is_none()
}

/// Append a length and then the bytes.
fn push_sized(out: &mut Vec<u8>, bytes: &[u8]) {
    let mut rest = bytes.len();
    while rest >= 0x80 {
        out.push(rest as u8 | 0x80);
        rest >>= 7;
    }
    out.push(rest as u8);
    out.extend(bytes);
}

/// Reads what the functions above wrote. Every call checks the length, so a
/// damaged blob gives an error and no panic.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8, DbError> {
        let (first, rest) = self.0.split_first().ok_or_else(corrupt)?;
        self.0 = rest;
        Ok(*first)
    }

    /// The bytes [`push_sized`] wrote.
    fn sized(&mut self) -> Result<&'a [u8], DbError> {
        let mut length = 0usize;
        for shift in (0..35).step_by(7) {
            let byte = self.byte()?;
            length |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                let (bytes, rest) = self.0.split_at_checked(length).ok_or_else(corrupt)?;
                self.0 = rest;
                return Ok(bytes);
            }
        }
        Err(corrupt())
    }

    fn text(&mut self) -> Result<&'a str, DbError> {
        std::str::from_utf8(self.sized()?).map_err(|_| corrupt())
    }
}

/// The error for a blob that does not follow the format.
fn corrupt() -> DbError {
    DbError::CorruptPgn("the stored moves are damaged".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::model::PositionTarget;

    /// Whether a stored game went through `target`.
    fn reaches(blob: &[u8], start_fen: Option<&str>, target: &PositionTarget) -> bool {
        let mut found = false;
        walk(blob, start_fen, |position, _| {
            found |= target.is(position);
            !found
        });
        found
    }

    const TAGS: &str = "[Event \"Cup\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n";

    fn columns() -> GameColumns {
        GameColumns {
            white: "A".to_string(),
            black: "B".to_string(),
            event: Some("Cup".to_string()),
            ..GameColumns::default()
        }
    }

    /// Encode, store with `columns`, and read back.
    fn round_trip(text: &str, mut columns: GameColumns) -> (Vec<u8>, String) {
        let (tags, movetext) = pgn::scan_game_text(text);
        let scan = pgn::scan_movetext(&movetext);
        columns.ply_count = scan.tokens.len() as i64;
        columns.start_fen = tags
            .iter()
            .find(|(name, _)| name == "FEN")
            .map(|(_, value)| value.clone());
        let game = encode(text, &tags, &movetext, &scan).game;
        let blob = game.blob(&columns);
        let stored = StoredGame {
            blob: blob.clone(),
            columns,
        };
        (blob, String::from_utf8(stored.text().unwrap()).unwrap())
    }

    #[test]
    fn a_plain_game_takes_one_byte_per_half_move() {
        let text = format!("{TAGS}\n1. e4 e5 2. Nf3 Nc6 3. Bb5 a6 4. Bxc6 dxc6 5. O-O 1-0\n");
        let (blob, back) = round_trip(&text, columns());
        assert_eq!(back, text);
        // Two bytes in front, the length of the tags, four tags, nine moves.
        assert_eq!(blob.len(), 2 + 1 + 4 + 9, "{blob:?}");
    }

    #[test]
    fn every_kind_of_move_is_read_back() {
        for (fen, moves) in [
            (None, "1. e4 a6 2. e5 d5 3. exd6 h6 4. dxc7 h5 5. cxb8=N h4 6. Nf3 h3 7. Be2 hxg2 8. a3 gxh1=Q+ 9. Bf1 *"),
            (None, "1. f3 e5 2. g4 Qh4# 0-1"),
            // Black moves first, two rooks can go to one square, and castling
            // to the queen's side.
            (
                Some("r3k2r/8/8/8/8/8/8/R3K2R b KQkq - 0 12"),
                "12... O-O-O 13. O-O Rhe8 14. Rae1 1/2-1/2",
            ),
        ] {
            let setup = fen.map_or(String::new(), |fen| {
                format!("[SetUp \"1\"]\n[FEN \"{fen}\"]\n")
            });
            let text = format!("{TAGS}{setup}\n{moves}\n");
            let (blob, back) = round_trip(&text, columns());
            assert_eq!(blob[0], COMPACT, "{moves}");
            // The writer wraps lines; the words must be the same.
            assert!(
                back.split_whitespace().eq(text.split_whitespace()),
                "{back}"
            );
        }
    }

    #[test]
    fn tags_the_columns_do_not_have_are_kept_in_their_order() {
        let text = "[White \"a\"]\n[Lucky \"say \\\"7\\\"\"]\n[Date \"2024.05.??\"]\n\
                    [Annotator \"Ünal\"]\n[Event \"\"]\n[Black \"?\"]\n\n1. e4 *\n";
        let columns = GameColumns {
            date_key: 20_240_501,
            ..columns()
        };
        let (blob, back) = round_trip(text, columns);
        assert_eq!(blob[0], COMPACT);
        assert_eq!(back, text, "names in another spelling are not replaced");
    }

    #[test]
    fn moves_without_check_signs_are_written_without_them() {
        let text = format!("{TAGS}\n1. e4 f6 2. Qh5 g6 3. Qxg6 hxg6 1-0\n");
        let (blob, back) = round_trip(&text, columns());
        assert_eq!(blob[0], COMPACT);
        assert_eq!(back, text);
    }

    #[test]
    fn anything_unusual_keeps_its_text() {
        for moves in [
            "1. e4 {best} e5 1-0",
            "1. e4 (1. d4) e5 1-0",
            "1. e4 $1 e5 1-0",
            "1. e4! e5 1-0",
            "1. e4 e5 ; to the end\n1-0",
            "1. e4 e5 3. Nf3 1-0",
            "1. f4 e5 2. g4 Qh4+ 1-0",
            "1. e4 e5 1-0 0-1",
            "1. e4 Ke7 1-0",
            "1. e4 e5 2. Bc4 Bc5 3. Nf3 Nf6 4. 0-0 1-0",
        ] {
            let text = format!("{TAGS}\n{moves}\n");
            let (blob, back) = round_trip(&text, columns());
            assert_ne!(blob[0], COMPACT, "{moves}");
            assert_eq!(back, text);
        }
        let odd_tag = "[White A]\n\n1. e4 *\n";
        assert_eq!(round_trip(odd_tag, columns()).1, odd_tag);
    }

    #[test]
    fn a_position_is_found_in_every_stored_form() {
        let target = |moves: &str| PositionTarget::from(&pgn::parse_pgn(moves).unwrap());
        for moves in ["1. e4 e5 2. Nf3 *", "1. e4 {!} e5 2. Nf3 *"] {
            let (blob, _) = round_trip(&format!("{TAGS}\n{moves}\n"), columns());
            for reached in ["*", "1. e4 *", "1. e4 e5 2. Nf3 *"] {
                assert!(reaches(&blob, None, &target(reached)), "{moves}: {reached}");
            }
            assert!(!reaches(&blob, None, &target("1. e4 e5 2. Nf3 Nc6 *")));
            assert!(!reaches(&blob, None, &target("1. d4 *")));
        }
        let old = store::encode_pgn(b"1. e4 e5 *");
        assert!(reaches(&old, None, &target("1. e4 *")));
    }

    #[test]
    fn a_damaged_blob_is_an_error_and_not_a_panic() {
        let text = format!("{TAGS}\n1. e4 e5 2. Nf3 1-0\n");
        let (blob, _) = round_trip(&text, columns());
        let start = PositionTarget::from(&GameState::new());
        for cut in 0..blob.len() {
            for flip in [0u8, 0xff] {
                let mut blob = blob[..cut].to_vec();
                blob.push(flip);
                let _ = reaches(&blob, None, &start);
                let _ = StoredGame {
                    blob,
                    columns: columns(),
                }
                .text();
            }
        }
    }

    #[test]
    fn a_walk_shows_every_position_with_its_next_move() {
        for moves in ["1. e4 e5 2. Nf3 *", "1. e4 {!} e5 2. Nf3 *"] {
            let (blob, _) = round_trip(&format!("{TAGS}\n{moves}\n"), columns());
            let mut seen = Vec::new();
            walk(&blob, None, |position, next| {
                seen.push(next.map(|m| SanPlus::from_move(position.clone(), m).to_string()));
                true
            });
            let next = |san: &str| Some(san.to_string());
            assert_eq!(seen, [next("e4"), next("e5"), next("Nf3"), None]);
        }
    }

    #[test]
    fn the_opening_is_the_last_one_with_a_code() {
        let eco = |moves: &str| {
            let (tags, movetext) = pgn::scan_game_text(moves);
            encode(moves, &tags, &movetext, &pgn::scan_movetext(&movetext)).eco
        };
        assert_eq!(
            eco("1. e4 c5 2. Nf3 d6 3. d4 cxd4 4. Nxd4 Nf6 5. Nc3 a6 6. a4 h5 *"),
            Some("B90")
        );
        assert_eq!(eco("*"), None);
        assert_eq!(eco("1. e4 Ke7 *"), None);
    }
}
