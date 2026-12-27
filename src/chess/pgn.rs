//! PGN reading and writing for single games.
//!
//! * [`to_pgn`] renders a [`GameState`] as a PGN game: tag pairs, a `FEN`
//!   header when the game does not start from the standard position, and
//!   wrapped movetext.
//! * [`parse_pgn_with_report`] reads the first game of a PGN text with its
//!   comments, NAGs and variations. Each SAN move is validated against the
//!   position it is played in.
//! * [`LoadedPgn`] remembers the tags and the text a game came with, so saving
//!   an unchanged game gives back exactly what was read.

use std::borrow::Cow;
use std::fmt::Write;

use shakmaty::{
    fen::Fen, san::SanPlus, zobrist::Zobrist64, Chess, Color, EnPassantMode, Move, Position,
};

use crate::chess::annotation;
use crate::chess::game_state::{Ending, FenError, GameState};
use crate::chess::game_tree::{NodeId, TreeItem};
use crate::chess::PieceColor;

/// Movetext is wrapped before this many columns.
const LINE_WIDTH: usize = 80;

/// PolyGlot Zobrist key of the standard starting position
/// (`0x463b96181691fc9c`). Comparing the key, not a FEN string, keeps the
/// "is this the normal start?" check stable if shakmaty ever canonicalises a
/// FEN differently (audit §2.4).
const STANDARD_START_ZOBRIST: u64 = 0x463b_9618_1691_fc9c;

/// The seven mandatory PGN tag pairs, plus any extra tags a caller wants
/// (for example the tournament's `TimeControl` and `Termination` tags).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgnHeaders {
    /// `Event` tag.
    pub event: String,
    /// `Site` tag.
    pub site: String,
    /// `Date` tag.
    pub date: String,
    /// `Round` tag.
    pub round: String,
    /// `White` tag.
    pub white: String,
    /// `Black` tag.
    pub black: String,
    /// Additional tags written after the mandatory seven.
    pub extra_tags: Vec<(String, String)>,
}

impl Default for PgnHeaders {
    /// The headers of a game saved from the board.
    fn default() -> Self {
        Self {
            event: "SiliconBoard game".to_string(),
            site: "?".to_string(),
            date: "????.??.??".to_string(),
            round: "?".to_string(),
            white: "?".to_string(),
            black: "?".to_string(),
            extra_tags: Vec::new(),
        }
    }
}

/// Result token for the game: the ending when the game loop decided it
/// (resignation, agreed draw, flag), otherwise the final position's result.
/// `*` while the game is still running.
pub fn result_token(game: &GameState, ending: Option<Ending>) -> &'static str {
    if let Some(ending) = ending {
        return ending.result_token();
    }
    let pos = game.final_position();
    if pos.is_checkmate() {
        // The side to move is mated.
        match pos.turn() {
            Color::White => "0-1",
            Color::Black => "1-0",
        }
    } else if pos.is_game_over() {
        "1/2-1/2"
    } else {
        "*"
    }
}

/// Render the whole recorded game as PGN, including moves after the cursor.
/// The result tag comes from `ending`, or from the final position when the
/// game loop did not end the game.
pub fn to_pgn(game: &GameState, ending: Option<Ending>) -> String {
    to_pgn_with_headers(game, result_token(game, ending), &PgnHeaders::default())
}

/// Render a game with explicit headers and a result token. Tournament games
/// use this so each game carries its event, round, player names, time control
/// and termination reason.
pub fn to_pgn_with_headers(game: &GameState, result: &str, headers: &PgnHeaders) -> String {
    let mut out = String::new();
    push_tag(&mut out, "Event", &headers.event);
    push_tag(&mut out, "Site", &headers.site);
    push_tag(&mut out, "Date", &headers.date);
    push_tag(&mut out, "Round", &headers.round);
    push_tag(&mut out, "White", &headers.white);
    push_tag(&mut out, "Black", &headers.black);
    push_tag(&mut out, "Result", result);
    for (name, value) in &headers.extra_tags {
        push_tag(&mut out, name, value);
    }
    push_start(&mut out, game);
    out.push('\n');
    push_wrapped(&mut out, &movetext(game, result));
    out
}

/// Add the `SetUp` and `FEN` tags of a game that does not start as usual.
fn push_start(out: &mut String, game: &GameState) {
    let start = game.start_position();
    if start.zobrist_hash::<Zobrist64>(EnPassantMode::Legal).0 != STANDARD_START_ZOBRIST {
        let start_fen = Fen::from_position(&start, EnPassantMode::Legal).to_string();
        push_tag(out, "SetUp", "1");
        push_tag(out, "FEN", &start_fen);
    }
}

/// The words of the movetext: move numbers, SAN moves, NAGs, comments,
/// variations and the result.
fn movetext(game: &GameState, result: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    // A bracket goes with the word it stands next to.
    let mut opened = String::new();
    let push = |words: &mut Vec<String>, opened: &mut String, word: &str| {
        words.push(std::mem::take(opened) + word);
    };
    for item in game.items() {
        match item {
            TreeItem::Move { node, number, .. } => {
                let node = game.tree().node(node);
                if let Some(number) = number {
                    push(&mut words, &mut opened, &number);
                }
                push(&mut words, &mut opened, &node.ply.san.to_string());
                words.extend(node.nags.iter().map(|nag| format!("${nag}")));
            }
            TreeItem::Comment { text, .. } => {
                // A `}` would end the comment early; PGN has no escape for it.
                let text = format!("{{{}}}", text.replace('}', ")"));
                // Word by word, so comments wrap with the moves.
                for word in text.split_whitespace() {
                    push(&mut words, &mut opened, word);
                }
            }
            TreeItem::Open { .. } => opened.push('('),
            TreeItem::Close { .. } => {
                if let Some(last) = words.last_mut() {
                    last.push(')');
                }
            }
        }
    }
    words.push(result.to_string());
    words
}

/// Append `tokens` separated by spaces, wrapped at [`LINE_WIDTH`].
fn push_wrapped(out: &mut String, tokens: &[String]) {
    let mut lines = LineWriter::new(out);
    for token in tokens {
        lines.push(token);
    }
    lines.finish();
}

/// Writes words separated by spaces and wraps them at [`LINE_WIDTH`].
pub struct LineWriter<'a> {
    out: &'a mut String,
    /// Bytes in the current line.
    width: usize,
}

impl<'a> LineWriter<'a> {
    /// Start a line at the end of `out`.
    pub fn new(out: &'a mut String) -> Self {
        Self { out, width: 0 }
    }

    /// Append one word.
    pub fn push(&mut self, word: &str) {
        if self.width > 0 {
            if self.width + 1 + word.len() > LINE_WIDTH {
                self.out.push('\n');
                self.width = 0;
            } else {
                self.out.push(' ');
                self.width += 1;
            }
        }
        self.out.push_str(word);
        self.width += word.len();
    }

    /// End the last line.
    pub fn finish(self) {
        self.out.push('\n');
    }
}

/// Where the game on the board comes from: its tags, and the text it was read
/// from.
#[derive(Clone, Debug)]
pub struct LoadedPgn {
    /// The tags, in the order of the file.
    tags: Vec<(String, String)>,
    /// The game's own text, without the rest of a collection. `None` once the
    /// tags were changed.
    text: Option<String>,
    /// [`GameState::id`] and [`GameState::revision`] when it was read.
    game: (u64, u64),
    /// The main line at that time.
    main_line: Vec<NodeId>,
}

impl LoadedPgn {
    /// Remember `text`, which was read into `game`.
    pub fn new(text: &str, game: &GameState) -> Self {
        Self {
            text: Some(format!("{}\n", text.trim())),
            ..Self::with_tags(split_tags_and_movetext(text).0, game)
        }
    }

    /// Give `game` these tags.
    pub fn with_tags(tags: Vec<(String, String)>, game: &GameState) -> Self {
        Self {
            tags,
            text: None,
            game: (game.id(), game.revision()),
            main_line: game.tree().main_line(),
        }
    }

    /// The tags of the game.
    pub fn tags(&self) -> &[(String, String)] {
        &self.tags
    }

    /// Change the tags of the game.
    pub fn set_tags(&mut self, tags: Vec<(String, String)>) {
        if tags != self.tags {
            self.tags = tags;
            self.text = None;
        }
    }

    /// Whether `game` is still as it was read.
    pub fn unchanged(&self, game: &GameState) -> bool {
        self.text.is_some() && self.game == (game.id(), game.revision())
    }

    /// `game` as PGN with its tags. An unchanged game is written back exactly
    /// as it was read. `None` when `game` is another game.
    pub fn render(&self, game: &GameState, ending: Option<Ending>) -> Option<String> {
        if self.game.0 != game.id() {
            return None;
        }
        let main_line = game.tree().main_line();
        let given = self
            .tags
            .iter()
            .find(|(name, _)| name == "Result")
            .map(|(_, value)| value.as_str())
            .filter(|value| is_result(value));
        // A result that the moves do not show stays as long as they are the
        // same.
        let result = match (result_token(game, ending), given) {
            ("*", Some(given)) if main_line == self.main_line => given,
            (result, _) => result,
        };
        let decided_here = ending.is_some_and(|ending| !matches!(ending, Ending::FromPgn { .. }))
            && given != Some(result);
        if let Some(text) = &self.text {
            if self.unchanged(game) && !decided_here {
                return Some(text.clone());
            }
        }

        let mut out = String::new();
        for (name, value) in &self.tags {
            match name.as_str() {
                "Result" => push_tag(&mut out, name, result),
                "PlyCount" => push_tag(&mut out, name, &main_line.len().to_string()),
                _ => push_tag(&mut out, name, value),
            }
        }
        if !self.tags.iter().any(|(name, _)| name == "Result") {
            push_tag(&mut out, "Result", result);
        }
        if !self.tags.iter().any(|(name, _)| name == "FEN") {
            push_start(&mut out, game);
        }
        out.push('\n');
        push_wrapped(&mut out, &movetext(game, result));
        Some(out)
    }
}

/// Where the last word of the mainline is. Words inside a comment or a
/// variation do not count.
fn last_word(movetext: &str) -> Option<(usize, usize)> {
    let mut last: Option<(usize, usize)> = None;
    let mut word: Option<usize> = None;
    let mut depth = 0usize;
    let mut comment: Option<char> = None;
    for (at, c) in movetext.char_indices() {
        if let Some(end) = comment {
            if c == end {
                comment = None;
            }
            continue;
        }
        if c.is_whitespace() || matches!(c, '{' | ';' | '(' | ')') {
            if let Some(from) = word.take() {
                last = Some((from, at));
            }
            match c {
                '{' => comment = Some('}'),
                ';' => comment = Some('\n'),
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        } else if depth == 0 && word.is_none() {
            word = Some(at);
        }
    }
    if let Some(from) = word {
        last = Some((from, movetext.len()));
    }
    last
}

/// Append one `[Name "value"]` tag pair. Quotes and backslashes in the value
/// are escaped as the PGN standard requires.
pub fn push_tag(out: &mut String, name: &str, value: &str) {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    let _ = writeln!(out, "[{} \"{}\"]", name, escaped);
}

/// Parse the first game of a PGN text into a [`GameState`] at its final
/// position. Test convenience; the app uses [`parse_pgn_with_report`].
///
/// # Errors
/// [`PgnError::Empty`] if the text holds no movetext or tags,
/// [`PgnError::Fen`] for an unusable `FEN` tag,
/// [`PgnError::IllegalMove`] when a move does not fit the position it is in.
#[cfg(test)]
pub fn parse_pgn(text: &str) -> Result<GameState, PgnError> {
    parse_pgn_with_report(text).map(|import| import.game)
}

/// Like [`parse_pgn`], but also returns what the tags say and reports what was
/// left out: further games in the file, and the end of variations that contain
/// an illegal move.
pub fn parse_pgn_with_report(text: &str) -> Result<PgnImport, PgnError> {
    let (tags, movetext, extra_games) = split_tags_and_movetext(text);
    if tags.is_empty() && movetext.trim().is_empty() {
        return Err(PgnError::Empty);
    }
    let result = tags
        .iter()
        .find(|(name, _)| name == "Result")
        .and_then(|(_, value)| PgnResult::parse(value))
        .or_else(|| result_from_movetext(&movetext));
    let termination = tags
        .iter()
        .find(|(name, _)| name == "Termination")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let mut game = match tags.iter().find(|(name, _)| name == "FEN") {
        Some((_, fen)) => GameState::from_fen(fen).map_err(PgnError::Fen)?,
        None => GameState::new(),
    };
    let variations = read_movetext(&mut game, &movetext)?;
    Ok(PgnImport {
        game,
        ignored: IgnoredContent {
            variations,
            games: extra_games,
        },
        result,
        termination,
    })
}

/// Read the moves of a game with its comments, NAGs and variations into
/// `game`, which then shows the end of its main line. Returns how many
/// variations had to be cut at an illegal move.
fn read_movetext(game: &mut GameState, movetext: &str) -> Result<usize, PgnError> {
    /// The line that is being read.
    #[derive(Default)]
    struct Line {
        /// Its last move, or the move before it while it has none.
        at: Option<NodeId>,
        /// Whether it has a move yet.
        begun: bool,
        /// Whether the rest is left out.
        cut: bool,
        /// Comments that wait for its first move.
        before: Vec<String>,
    }
    let mut line = Line::default();
    let mut outer: Vec<Line> = Vec::new();
    let mut ply = 0usize;
    let mut cut = 0usize;
    for word in Words(movetext) {
        let text = match word {
            Word::Open => {
                let at = match line.at {
                    Some(id) if line.begun => game.tree().node(id).parent,
                    at => at,
                };
                let variation = Line {
                    at,
                    cut: line.cut,
                    ..Line::default()
                };
                outer.push(std::mem::replace(&mut line, variation));
                continue;
            }
            Word::Close => {
                if let Some(around) = outer.pop() {
                    line = around;
                }
                continue;
            }
            _ if line.cut => continue,
            Word::Comment(text) => {
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if text.is_empty() {
                } else if line.begun || outer.is_empty() {
                    game.annotate(|tree| tree.comments_mut(line.at).push(text));
                } else {
                    line.before.push(text);
                }
                continue;
            }
            Word::Text(text) => text,
        };
        let nag = if let Some(number) = text.strip_prefix('$') {
            number.parse().ok()
        } else if is_move_number(text) || is_result(text) {
            None
        } else {
            let token = strip_move_number(text);
            let san = token.trim_end_matches(['!', '?']);
            if !san.is_empty() {
                ply += usize::from(outer.is_empty());
                match read_move(san, game.position_after(line.at)) {
                    Some(m) => {
                        let node = game.add_move(line.at, m);
                        let before = std::mem::take(&mut line.before);
                        game.annotate(|tree| tree.node_mut(node).before = before);
                        line.at = Some(node);
                        line.begun = true;
                    }
                    None if outer.is_empty() => {
                        return Err(PgnError::IllegalMove {
                            ply,
                            san: san.to_string(),
                        })
                    }
                    None => {
                        line.cut = true;
                        cut += 1;
                        continue;
                    }
                }
            }
            annotation::nag_of_suffix(&token[san.len()..])
        };
        if let (Some(nag), Some(node), true) = (nag, line.at, line.begun) {
            game.annotate(|tree| tree.node_mut(node).nags.push(nag));
        }
    }
    game.goto_node(game.tree().main_line().last().copied());
    Ok(cut)
}

/// The result token at the end of the movetext, for a `Result` tag that is
/// missing or `*`. A result named in a comment or a variation does not count.
pub fn result_from_movetext(movetext: &str) -> Option<PgnResult> {
    last_word(movetext).and_then(|(from, to)| PgnResult::parse(&movetext[from..to]))
}

/// The move a SAN token stands for in `position`, or `None` when it is not
/// legal there.
pub fn read_move(token: &str, position: &Chess) -> Option<Move> {
    // `SanPlus` accepts the check and mate suffixes (`Qb6+`, `Qh4#`).
    let parsed = if token.starts_with("0-0") {
        SanPlus::from_ascii(normalise_castling(token).as_bytes())
    } else {
        SanPlus::from_ascii(token.as_bytes())
    };
    parsed.ok()?.san.to_move(position).ok()
}

/// The `[Tag "value"]` pairs and the movetext of the first game in `text`.
///
/// The database importer needs both without paying for a full parse: it stores
/// published games verbatim and only reads their headers and move count.
pub fn scan_game_text(text: &str) -> (Vec<(String, String)>, String) {
    let (tags, movetext, _further_games) = split_tags_and_movetext(text);
    (tags, movetext)
}

/// A cheap description of a game's movetext, built for the database importer.
///
/// Nothing here validates a move: it counts the mainline SAN tokens and notes
/// what the text contains, which is all the game table and the dedupe key need.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MovetextScan {
    /// The SAN tokens of the mainline (move numbers, comments, variations and
    /// NAGs are skipped, exactly as when reading the game on the board).
    pub tokens: Vec<String>,
    /// Top-level variations.
    pub variations: usize,
    /// Whether the text contains a comment (`{…}` or `;…`), at any depth.
    pub comments: bool,
    /// Whether the text contains a NAG (`$n`).
    pub nags: bool,
}

/// Count and describe a movetext without validating it.
pub fn scan_movetext(movetext: &str) -> MovetextScan {
    let (tokens, variations) = main_line_tokens(movetext);
    MovetextScan {
        variations,
        comments: movetext.contains('{') || movetext.contains(';'),
        nags: movetext.contains('$'),
        tokens,
    }
}

/// The mainline moves of a movetext as one comparable string.
///
/// Two copies of a game compare equal when they differ only in how they were
/// written: comments, variations, NAGs, move numbers, check and mate signs,
/// `0-0` for `O-O` and `e8Q` for `e8=Q`.
pub fn comparable_moves(movetext: &str) -> String {
    let (tokens, _variations) = main_line_tokens(movetext);
    tokens
        .iter()
        .map(|token| normalise_castling(token).replace(['+', '#', '='], ""))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The result token of a PGN game, when the file states one.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum PgnResult {
    /// `1-0`.
    WhiteWin,
    /// `0-1`.
    BlackWin,
    /// `1/2-1/2`.
    Draw,
}

impl PgnResult {
    /// Parse a PGN result token. `*` and anything else give `None`.
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim() {
            "1-0" => Some(Self::WhiteWin),
            "0-1" => Some(Self::BlackWin),
            "1/2-1/2" => Some(Self::Draw),
            _ => None,
        }
    }

    /// The winning side, or `None` for a draw.
    pub fn winner(self) -> Option<PieceColor> {
        match self {
            Self::WhiteWin => Some(PieceColor::White),
            Self::BlackWin => Some(PieceColor::Black),
            Self::Draw => None,
        }
    }

    /// The PGN result token.
    pub fn token(self) -> &'static str {
        match self {
            Self::WhiteWin => "1-0",
            Self::BlackWin => "0-1",
            Self::Draw => "1/2-1/2",
        }
    }
}

/// A parsed PGN game together with the content that was skipped.
#[derive(Clone, Debug)]
pub struct PgnImport {
    /// The mainline game, at its final position.
    pub game: GameState,
    /// What was skipped while reading it.
    pub ignored: IgnoredContent,
    /// The result the file states, if any.
    pub result: Option<PgnResult>,
    /// `Termination` tag, when the file gives a reason such as
    /// `Black wins on time` or `Draw by repetition`.
    pub termination: String,
}

/// One game in a multi-game PGN file. The moves are kept as text and parsed
/// only when the user selects the game.
#[derive(Clone, Debug)]
pub struct PgnGameEntry {
    /// 1-based game number.
    pub number: usize,
    /// `White` tag.
    pub white: String,
    /// `Black` tag.
    pub black: String,
    /// `Event` tag.
    pub event: String,
    /// `Date` tag.
    pub date: String,
    /// `Termination` tag, when the game states why it ended, e.g.
    /// `Black wins on time` or `Draw by repetition`.
    pub termination: String,
    /// Result token, when the game states one.
    pub result: Option<PgnResult>,
    /// The full PGN text of this game, parsed on selection.
    pub text: String,
}

/// All games found in a PGN file.
#[derive(Clone, Debug)]
pub struct PgnCollection {
    /// File name, for the browser heading.
    pub name: String,
    /// Games in file order.
    pub games: Vec<PgnGameEntry>,
}

impl PgnCollection {
    /// Parse one selected game fully.
    pub fn load_game(&self, index: usize) -> Result<PgnImport, PgnError> {
        let entry = self.games.get(index).ok_or(PgnError::Empty)?;
        parse_pgn_with_report(&entry.text)
    }

    /// Whether the file holds more than one game.
    pub fn is_multi_game(&self) -> bool {
        self.games.len() > 1
    }
}

/// Split a PGN text into games and read only their headers. Move text is kept
/// for [`PgnCollection::load_game`], so opening a file with thousands of games
/// stays fast.
pub fn parse_pgn_collection(text: &str) -> Result<PgnCollection, PgnError> {
    let slices = split_games(text);
    if slices.is_empty() {
        return Err(PgnError::Empty);
    }
    let mut games = Vec::with_capacity(slices.len());
    for slice in slices {
        let (tags, movetext, _) = split_tags_and_movetext(slice);
        if tags.is_empty() && movetext.trim().is_empty() {
            continue;
        }
        let tag = |name: &str| {
            tags.iter()
                .find(|(tag_name, _)| tag_name == name)
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        };
        let result = tags
            .iter()
            .find(|(name, _)| name == "Result")
            .and_then(|(_, value)| PgnResult::parse(value))
            .or_else(|| result_from_movetext(&movetext));
        games.push(PgnGameEntry {
            number: games.len() + 1,
            white: tag("White"),
            black: tag("Black"),
            event: tag("Event"),
            date: tag("Date"),
            termination: tag("Termination"),
            result,
            text: slice.to_string(),
        });
    }
    if games.is_empty() {
        return Err(PgnError::Empty);
    }
    Ok(PgnCollection {
        name: String::new(),
        games,
    })
}

/// What one PGN line is, from the point of view of splitting games.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PgnLineKind {
    /// The first tag line of the *next* game: a tag pair that follows the
    /// current game's movetext, or the blank line that ends a header-only
    /// game's tags.
    NewGame,
    /// A tag pair in the current game's header.
    Tag,
    /// A non-empty movetext line (including a line inside a brace comment).
    Movetext,
    /// A blank separator line.
    Blank,
}

/// Line-by-line state machine that decides where one PGN game ends and the
/// next begins.
///
/// This is the single source of truth for the rule: the in-memory splitter
/// ([`split_games`]), the first-game splitter
/// ([`split_tags_and_movetext`]) and the streaming database importer
/// (`database::pgn_stream::PgnStream`) all feed their lines through it. Keeping
/// the rule here means an exporter quirk only has to be understood once.
#[derive(Clone, Debug, Default)]
pub(crate) struct GameBoundary {
    /// Whether the current game has started its movetext.
    in_movetext: bool,
    /// Whether the current game has seen any tag pair.
    saw_tag: bool,
    /// Whether the current game's tag section ended with a blank line, so a
    /// following tag pair belongs to the next game (header-only games).
    tags_finished: bool,
    /// Unclosed `{ … }` comments from previous lines.
    comment_depth: usize,
    /// Whether the previous line was blank.
    after_blank: bool,
}

impl GameBoundary {
    /// A machine at the start of a file (no game in progress).
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Classify one line and advance the state. `line` may keep its `\n`;
    /// whitespace is trimmed for the decision.
    ///
    /// A line that starts with `[` is only a tag pair while no brace comment is
    /// open. Exporters wrap engine annotations in `{ … }`, and a wrapped line
    /// can itself begin with an annotation such as `[%eval …]` or `[%wdl …]`
    /// (see [`scan_comment_depth`]); treating that as a tag would cut the game
    /// in half and leave an unparseable fragment. This happened with the CCRL
    /// collection `all-ELO-2400-gamest-part4.pgn` (BUG-8-10).
    ///
    /// The exception is an `[Event "…"]` pair after a blank line: that is how
    /// every exported game begins, so an open comment there was never closed.
    /// Without this one missing `}` would swallow the rest of the file.
    pub(crate) fn classify(&mut self, line: &str) -> PgnLineKind {
        let trimmed = line.trim();
        if self.comment_depth > 0 && self.after_blank && is_event_tag(trimmed) {
            self.comment_depth = 0;
        }
        self.after_blank = trimmed.is_empty();
        let is_tag = self.comment_depth == 0 && trimmed.starts_with('[');
        let kind = if is_tag && (self.in_movetext || self.tags_finished) {
            self.in_movetext = false;
            self.tags_finished = false;
            self.saw_tag = true;
            PgnLineKind::NewGame
        } else if is_tag {
            self.saw_tag = true;
            PgnLineKind::Tag
        } else if trimmed.is_empty() {
            if self.saw_tag {
                self.tags_finished = true;
            }
            PgnLineKind::Blank
        } else {
            self.in_movetext = true;
            self.tags_finished = false;
            PgnLineKind::Movetext
        };
        self.comment_depth = scan_comment_depth(line, self.comment_depth);
        kind
    }
}

/// Whether a trimmed line is a complete `[Event "…"]` tag pair.
fn is_event_tag(line: &str) -> bool {
    line.starts_with("[Event \"") && line.ends_with("\"]")
}

/// Split a PGN text at the tag section of each following game.
fn split_games(text: &str) -> Vec<&str> {
    let mut games = Vec::new();
    let mut start = 0usize;
    let mut offset = 0usize;
    let mut boundary = GameBoundary::new();
    for line in text.split_inclusive('\n') {
        let line_start = offset;
        offset += line.len();
        if boundary.classify(line) == PgnLineKind::NewGame && line_start > start {
            games.push(&text[start..line_start]);
            start = line_start;
        }
    }
    if start < text.len() {
        games.push(&text[start..]);
    }
    games
}

/// The brace-comment depth after processing one line.
///
/// PGN comments are `{ … }` pairs and may span lines, so splitting a file at
/// "lines that start with `[`" must know whether such a line is still inside
/// a comment. Exported engine annotations do exactly that:
///
/// ```text
/// 19. Qd2 {+0.53/34 [%wdl 106,845,49] 29s} Rb8 {+0.24/32
/// [%wdl 106,845,49] 29s} 20. f4 …
/// ```
///
/// The second line starts with `[`, but it is comment text, not a tag pair.
/// A `;` comment runs to the end of its line and a `%` in column one is an
/// escape line, so braces on those parts of a line are ignored. Braces are not
/// nested, matching [`Words`], which ends a comment at the first
/// `}`. A line that starts with `[` at depth zero is a tag pair; it is not
/// scanned, so a `{` inside a quoted tag value cannot open a comment.
pub(crate) fn scan_comment_depth(line: &str, mut depth: usize) -> usize {
    if depth == 0 && (line.starts_with('%') || line.trim_start().starts_with('[')) {
        return 0;
    }
    for c in line.chars() {
        if depth > 0 {
            if c == '}' {
                depth = 0;
            }
        } else {
            match c {
                '{' => depth = 1,
                // The rest of the line is a comment.
                ';' => break,
                _ => {}
            }
        }
    }
    depth
}

/// Counts of PGN content the importer does not keep.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IgnoredContent {
    /// Variations with an illegal move. They are kept up to that move.
    pub variations: usize,
    /// Further games after the first one in the file.
    pub games: usize,
}

impl IgnoredContent {
    /// Human-readable list, or `None` when nothing was skipped.
    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.variations > 0 {
            parts.push(format!(
                "the end of {} variation(s) with an illegal move",
                self.variations
            ));
        }
        if self.games > 0 {
            parts.push(format!("{} further game(s)", self.games));
        }
        if parts.is_empty() {
            None
        } else {
            Some(format!("ignored {}", parts.join(", ")))
        }
    }
}

/// Split the first game's tag pairs from its movetext. Also returns how many
/// further games follow it in the text; their content is not collected.
///
/// The boundary rule comes from [`GameBoundary`], so a `[` line inside a brace
/// comment is movetext, not a tag pair and not the start of another game.
fn split_tags_and_movetext(text: &str) -> (Vec<(String, String)>, String, usize) {
    let mut tags = Vec::new();
    let mut movetext = String::new();
    let mut in_movetext = false;
    let mut collecting = true;
    let mut extra_games = 0usize;
    let mut boundary = GameBoundary::new();
    for line in text.lines() {
        match boundary.classify(line) {
            PgnLineKind::NewGame => {
                // The first tag line of a further game.
                extra_games += 1;
                collecting = false;
            }
            PgnLineKind::Tag if collecting => {
                if let Some(tag) = parse_tag(line.trim()) {
                    tags.push(tag);
                }
            }
            PgnLineKind::Movetext if collecting => {
                in_movetext = true;
                movetext.push_str(line);
                movetext.push('\n');
            }
            PgnLineKind::Blank if collecting && in_movetext => {
                movetext.push_str(line);
                movetext.push('\n');
            }
            _ => {}
        }
    }
    (tags, movetext, extra_games)
}

/// Parse a `[Name "value"]` line. Returns `None` for malformed tags, which
/// are ignored rather than rejected.
fn parse_tag(line: &str) -> Option<(String, String)> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?;
    let (name, rest) = inner.split_once(' ')?;
    let rest = rest.trim();
    // Quoted values unescape `\"` and `\\`. Unquoted values are taken as written:
    // some exporters leave the quotes off, e.g. `[FEN rnbq… w KQkq - 0 1]`.
    let value = match rest.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\\\"", "\"").replace("\\\\", "\\"),
        None => rest.to_string(),
    };
    Some((name.to_string(), value))
}

/// A piece of a movetext.
enum Word<'a> {
    /// Anything that is not one of the others: a move, a move number, a NAG or
    /// a result.
    Text(&'a str),
    /// A `{…}` or `;…` comment.
    Comment(&'a str),
    /// A variation begins.
    Open,
    /// A variation ends.
    Close,
}

/// Cuts a movetext into its [`Word`]s.
struct Words<'a>(&'a str);

impl<'a> Iterator for Words<'a> {
    type Item = Word<'a>;

    fn next(&mut self) -> Option<Word<'a>> {
        let text = self.0.trim_start();
        let first = text.chars().next()?;
        let after = &text[first.len_utf8()..];
        let comment = |end: char| {
            let (comment, rest) = after.split_once(end).unwrap_or((after, ""));
            (Word::Comment(comment), rest)
        };
        let (word, rest) = match first {
            '{' => comment('}'),
            ';' => comment('\n'),
            '(' => (Word::Open, after),
            ')' => (Word::Close, after),
            _ => {
                let end = after
                    .find(|c: char| c.is_whitespace() || matches!(c, '{' | ';' | '(' | ')' | '$'))
                    .map_or(text.len(), |at| at + first.len_utf8());
                (Word::Text(&text[..end]), &text[end..])
            }
        };
        self.0 = rest;
        Some(word)
    }
}

/// The SAN tokens of the main line and the number of variations around it.
fn main_line_tokens(movetext: &str) -> (Vec<String>, usize) {
    let mut tokens = Vec::new();
    let mut variations = 0usize;
    let mut depth = 0usize;
    for word in Words(movetext) {
        match word {
            Word::Open => {
                variations += usize::from(depth == 0);
                depth += 1;
            }
            Word::Close => depth = depth.saturating_sub(1),
            Word::Text(text)
                if depth == 0
                    && !is_move_number(text)
                    && !is_result(text)
                    && !text.starts_with('$') =>
            {
                let san = strip_move_number(text).trim_end_matches(['!', '?']);
                if !san.is_empty() {
                    tokens.push(san.to_string());
                }
            }
            Word::Text(_) | Word::Comment(_) => {}
        }
    }
    (tokens, variations)
}

/// Remove a move number glued to the move: `1.e4` → `e4`, `12...Nc6` → `Nc6`.
fn strip_move_number(token: &str) -> &str {
    let digits = token.trim_start_matches(|c: char| c.is_ascii_digit());
    if digits.len() < token.len() && digits.starts_with('.') {
        digits.trim_start_matches('.')
    } else {
        token
    }
}

/// `12.`, `12...` and similar move-number tokens.
fn is_move_number(token: &str) -> bool {
    let digits = token.trim_end_matches('.');
    !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
        && token.len() - digits.len() <= 3
}

/// The four PGN result tokens.
fn is_result(token: &str) -> bool {
    matches!(token, "1-0" | "0-1" | "1/2-1/2" | "*")
}

/// Accept `0-0` / `0-0-0` (zero castling, common in exported games) as
/// `O-O` / `O-O-O`.
fn normalise_castling(token: &str) -> String {
    if token.starts_with("0-0") {
        token.replace('0', "O")
    } else {
        token.to_string()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Text decoding
// ─────────────────────────────────────────────────────────────────────────────

/// Decode PGN bytes as UTF-8 and repair the invalid parts instead of refusing
/// the file.
///
/// Published collections often carry a handful of annotated comments written
/// in a legacy single-byte encoding (Windows-1252 is the common one: `½-½`,
/// `Adjudicación`, `repetición`). A strict reader rejects the whole file with
/// *"stream did not contain valid UTF-8"*, so every invalid byte sequence is
/// decoded as Windows-1252, falling back to Latin-1 for the five bytes that
/// code page leaves undefined. Valid UTF-8 is never touched, and a leading
/// byte-order mark is dropped.
pub fn decode_pgn_bytes(bytes: &[u8]) -> Cow<'_, str> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => Cow::Owned(repair_utf8(bytes)),
    };
    match text.strip_prefix('\u{feff}') {
        Some(stripped) => Cow::Owned(stripped.to_string()),
        None => text,
    }
}

/// Replace every invalid UTF-8 sequence in `bytes` with Windows-1252 text.
fn repair_utf8(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 16);
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(text) => {
                out.push_str(text);
                break;
            }
            Err(err) => {
                let valid = err.valid_up_to();
                if valid > 0 {
                    // This prefix was just proven valid.
                    out.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or_default());
                }
                // `None` means the sequence is cut short at the end of the
                // slice; take the remainder as the damaged part.
                let damaged = err.error_len().unwrap_or(rest.len() - valid).max(1);
                for &byte in &rest[valid..valid + damaged] {
                    out.push(cp1252_char(byte));
                }
                rest = &rest[valid + damaged..];
            }
        }
    }
    out
}

/// One Windows-1252 byte as a character. The five codes that page leaves
/// undefined (0x81, 0x8D, 0x8F, 0x90, 0x9D) and every other byte keep their
/// Latin-1 meaning, which is also how the fallback decoder treats them.
fn cp1252_char(byte: u8) -> char {
    match byte {
        0x80 => '\u{20AC}', // €
        0x82 => '\u{201A}', // ‚
        0x83 => '\u{0192}', // ƒ
        0x84 => '\u{201E}', // „
        0x85 => '\u{2026}', // …
        0x86 => '\u{2020}', // †
        0x87 => '\u{2021}', // ‡
        0x88 => '\u{02C6}', // ˆ
        0x89 => '\u{2030}', // ‰
        0x8A => '\u{0160}', // Š
        0x8B => '\u{2039}', // ‹
        0x8C => '\u{0152}', // Œ
        0x8E => '\u{017D}', // Ž
        0x91 => '\u{2018}', // ‘
        0x92 => '\u{2019}', // ’
        0x93 => '\u{201C}', // “
        0x94 => '\u{201D}', // ”
        0x95 => '\u{2022}', // •
        0x96 => '\u{2013}', // –
        0x97 => '\u{2014}', // —
        0x98 => '\u{02DC}', // ˜
        0x99 => '\u{2122}', // ™
        0x9A => '\u{0161}', // š
        0x9B => '\u{203A}', // ›
        0x9C => '\u{0153}', // œ
        0x9E => '\u{017E}', // ž
        0x9F => '\u{0178}', // Ÿ
        other => char::from(other),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Errors
// ─────────────────────────────────────────────────────────────────────────────

/// Errors raised while reading a PGN game.
#[derive(Debug)]
pub enum PgnError {
    /// The text holds neither tags nor movetext.
    Empty,
    /// The `FEN` tag does not describe a legal position.
    Fen(FenError),
    /// A move token does not match a legal move in its position.
    IllegalMove {
        /// 1-based half-move number within the game.
        ply: usize,
        /// The SAN token as written in the file.
        san: String,
    },
}

impl std::fmt::Display for PgnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PgnError::Empty => f.write_str("the PGN file contains no game"),
            PgnError::Fen(source) => write!(f, "invalid FEN tag: {}", source),
            PgnError::IllegalMove { ply, san } => {
                write!(f, "illegal move `{}` at half-move {}", san, ply)
            }
        }
    }
}

impl std::error::Error for PgnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PgnError::Fen(source) => Some(source),
            PgnError::Empty | PgnError::IllegalMove { .. } => None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chess::game_state::GameComment;
    use shakmaty::Square;

    fn sq(name: &str) -> Square {
        Square::from_ascii(name.as_bytes()).unwrap()
    }

    fn play(game: &mut GameState, from: &str, to: &str) {
        game.play_squares(sq(from), sq(to), None).unwrap();
    }

    fn sans(game: &GameState) -> Vec<String> {
        game.active_history()
            .iter()
            .map(|p| p.san.to_string())
            .collect()
    }

    #[test]
    fn written_game_parses_back_to_the_same_moves() {
        let mut game = GameState::new();
        play(&mut game, "e2", "e4");
        play(&mut game, "e7", "e5");
        play(&mut game, "g1", "f3");
        play(&mut game, "b8", "c6");
        let text = to_pgn(&game, None);
        assert!(text.contains("1. e4 e5 2. Nf3 Nc6 *"), "movetext: {}", text);
        let parsed = parse_pgn(&text).unwrap();
        assert_eq!(sans(&parsed), vec!["e4", "e5", "Nf3", "Nc6"]);
        assert_eq!(parsed.fen(), game.fen());
    }

    #[test]
    fn result_tag_matches_checkmate() {
        // Fool's mate: Black wins.
        let mut game = GameState::new();
        play(&mut game, "f2", "f3");
        play(&mut game, "e7", "e5");
        play(&mut game, "g2", "g4");
        play(&mut game, "d8", "h4");
        assert_eq!(result_token(&game, None), "0-1");
        assert!(to_pgn(&game, None).contains("[Result \"0-1\"]"));
        assert!(to_pgn(&game, None).trim_end().ends_with("0-1"));
    }

    #[test]
    fn game_from_fen_writes_fen_tags_and_move_numbers_with_dots() {
        // Black to move at move 12: moves are written as `12...`.
        let fen = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 12";
        let mut game = GameState::from_fen(fen).unwrap();
        play(&mut game, "c7", "c5");
        let text = to_pgn(&game, None);
        assert!(text.contains("[SetUp \"1\"]"));
        assert!(text.contains("[FEN \""));
        assert!(text.contains("12... c5"), "movetext: {}", text);
        let parsed = parse_pgn(&text).unwrap();
        assert_eq!(parsed.fen(), game.fen());
    }

    #[test]
    fn a_black_first_game_round_trips_through_pgn() {
        // FEN start with Black to move at move 12: the movetext starts at
        // `12...`, the White replies carry `13.`, and the result must survive
        // the export/import round trip.
        let fen = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq - 0 12";
        let mut game = GameState::from_fen(fen).unwrap();
        play(&mut game, "c7", "c5");
        play(&mut game, "g1", "f3");
        play(&mut game, "d7", "d6");
        play(&mut game, "d2", "d4");
        let text = to_pgn(&game, None);
        assert!(
            text.contains("12... c5 13. Nf3 d6 14. d4 *"),
            "movetext: {}",
            text
        );
        let parsed = parse_pgn(&text).unwrap();
        assert_eq!(sans(&parsed), vec!["c5", "Nf3", "d6", "d4"]);
        assert_eq!(parsed.fen(), game.fen());
    }

    #[test]
    fn annotations_do_not_change_the_main_line() {
        let text = r#"
[Event "Test"]
[Result "1-0"]

1. e4 {the king's pawn} e5 $1 2. Nf3 (2. Bc4 Bc5 3. d3) 2... Nc6 ; line ends
3. Bb5 a6 1-0
"#;
        let game = parse_pgn(text).unwrap();
        assert_eq!(sans(&game), vec!["e4", "e5", "Nf3", "Nc6", "Bb5", "a6"]);
    }

    #[test]
    fn zero_castling_is_accepted() {
        let text = "[Event \"Castle\"]\n\n1. e4 e5 2. Nf3 Nc6 3. Bc4 Bc5 4. 0-0 *\n";
        let game = parse_pgn(text).unwrap();
        assert_eq!(sans(&game).last().map(String::as_str), Some("O-O"));
    }

    #[test]
    fn illegal_move_reports_its_ply() {
        let text = "[Event \"Bad\"]\n\n1. e4 e6 2. e5 e5 *\n";
        match parse_pgn(text) {
            Err(PgnError::IllegalMove { ply, san }) => {
                assert_eq!(ply, 4);
                assert_eq!(san, "e5");
            }
            other => panic!("expected IllegalMove, got {:?}", other),
        }
    }

    #[test]
    fn empty_text_is_an_error_and_movetext_only_is_a_game() {
        assert!(matches!(parse_pgn("   \n"), Err(PgnError::Empty)));
        let game = parse_pgn("1. d4 d5 *").unwrap();
        assert_eq!(sans(&game), vec!["d4", "d5"]);
    }

    #[test]
    fn report_counts_further_games_and_keeps_comments() {
        let text = "[Event \"One\"]\n\n1. e4 {a} e5 (1... c5) 2. Nf3 ; note\n*\n\n[Event \"Two\"]\n\n1. d4 *\n";
        let import = parse_pgn_with_report(text).unwrap();
        assert_eq!(sans(&import.game), vec!["e4", "e5", "Nf3"]);
        assert_eq!(
            import.ignored,
            IgnoredContent {
                variations: 0,
                games: 1
            }
        );
        assert_eq!(
            import.ignored.summary().as_deref(),
            Some("ignored 1 further game(s)")
        );
        // Both mainline comments are kept, each after the move it follows.
        assert_eq!(
            import.game.comments().to_vec(),
            vec![
                GameComment {
                    ply: 1,
                    text: "a".to_string()
                },
                GameComment {
                    ply: 3,
                    text: "note".to_string()
                },
            ]
        );
        assert_eq!(import.game.comments().len(), 2);
    }

    #[test]
    fn a_comment_before_the_first_move_has_ply_zero() {
        let text = "[Event \"Intro\"]\n\n{ A short introduction. } 1. e4 e5 { Reply } 2. Nf3 *\n";
        let import = parse_pgn_with_report(text).unwrap();
        assert_eq!(
            import.game.comments().to_vec(),
            vec![
                GameComment {
                    ply: 0,
                    text: "A short introduction.".to_string()
                },
                GameComment {
                    ply: 2,
                    text: "Reply".to_string()
                },
            ]
        );
    }

    #[test]
    fn multiline_comment_text_is_collapsed_to_one_line() {
        let text = "1. e4 {A long note\n   that spans lines } e5 *\n";
        let import = parse_pgn_with_report(text).unwrap();
        assert_eq!(import.game.comments().len(), 1);
        assert_eq!(
            import.game.comments()[0].text,
            "A long note that spans lines"
        );
    }

    #[test]
    fn a_header_only_game_is_its_own_entry_in_a_collection() {
        let text = "[Event \"Empty\"]\n[White \"A\"]\n[Black \"B\"]\n\n\
                    [Event \"Real\"]\n[White \"C\"]\n[Black \"D\"]\n\n1. e4 e5 1-0\n";
        let collection = parse_pgn_collection(text).unwrap();
        assert_eq!(collection.games.len(), 2);
        assert_eq!(collection.games[0].event, "Empty");
        assert_eq!(collection.games[1].event, "Real");
    }

    #[test]
    fn a_multi_game_pgn_is_split_into_headers_and_loads_on_demand() {
        let text = "[Event \"One\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n[Termination \"White wins on time\"]\n\n1. e4 e5 1-0\n\n[Event \"Two\"]\n[White \"C\"]\n[Black \"D\"]\n[Result \"0-1\"]\n\n1. d4 d5 0-1\n";
        let collection = parse_pgn_collection(text).unwrap();
        assert_eq!(collection.games.len(), 2);
        assert_eq!(collection.games[0].number, 1);
        assert_eq!(collection.games[0].white, "A");
        assert_eq!(collection.games[0].result, Some(PgnResult::WhiteWin));
        assert_eq!(collection.games[0].termination, "White wins on time");
        assert_eq!(collection.games[1].white, "C");
        assert_eq!(collection.games[1].result, Some(PgnResult::BlackWin));
        assert_eq!(collection.games[1].termination, "");
        let first = collection.load_game(0).unwrap();
        assert_eq!(first.game.total_plies(), 2);
        assert_eq!(first.result, Some(PgnResult::WhiteWin));
    }

    #[test]
    fn eval_annotation_lines_inside_a_comment_do_not_split_the_game() {
        // Regression for BUG-8-10: the CCRL exporter wraps a comment so that
        // the continuation line begins with `[%eval …]`. The line is movetext,
        // not a tag pair, and must keep the game in one piece.
        let text = "[Event \"One\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n\n\
                    1. e4 {+0.20/30\n[%eval #5,37] 11s} e5 2. Nf3 Nc6 1-0\n\n\
                    [Event \"Two\"]\n[White \"C\"]\n[Black \"D\"]\n[Result \"0-1\"]\n\n\
                    1. d4 d5 0-1\n";
        let collection = parse_pgn_collection(text).unwrap();
        assert_eq!(collection.games.len(), 2);
        assert_eq!(collection.games[0].event, "One");
        assert_eq!(collection.games[1].event, "Two");
        let first = collection.load_game(0).unwrap();
        assert_eq!(
            first.game.total_plies(),
            4,
            "the comment continuation must not cut the movetext"
        );
    }

    #[test]
    fn a_bracketed_line_inside_a_comment_is_not_a_new_game() {
        // A comment may contain a line that looks exactly like a tag pair.
        let text = "[Event \"One\"]\n\n\
                    1. e4 {a note\n[Event \"not a game\"]\ncontinued} e5 1-0\n\n\
                    [Event \"Two\"]\n\n1. d4 d5 0-1\n";
        let collection = parse_pgn_collection(text).unwrap();
        assert_eq!(collection.games.len(), 2);
        assert_eq!(collection.games[0].event, "One");
        assert_eq!(collection.games[1].event, "Two");
        assert_eq!(collection.load_game(0).unwrap().game.total_plies(), 2);
    }

    #[test]
    fn the_bundled_pgn_lists_all_games() {
        let text = bundled_pgn("WorldChamp1972.pgn");
        let collection = parse_pgn_collection(&text).unwrap();
        assert_eq!(collection.games.len(), 21);
        assert_eq!(collection.games[0].white, "Spassky, Boris V");
        assert_eq!(collection.games[0].black, "Fischer, Robert James");
        assert_eq!(collection.games[0].result, Some(PgnResult::WhiteWin));
        let import = collection.load_game(0).unwrap();
        assert!(import.game.total_plies() > 0);
    }

    #[test]
    fn legacy_encoded_comments_are_repaired_instead_of_rejected() {
        // Windows-1252 bytes for "Café", "Adjudicación" and "½-½".
        let bytes = b"[Event \"Caf\xe9\"]\n[White \"One\"]\n[Black \"Two\"]\n[Result \"1-0\"]\n\n1. e4 e5 {Adjudicaci\xf3n \xbd-\xbd} 1-0\n";
        let text = decode_pgn_bytes(bytes);
        assert!(text.contains("Café"), "decoded: {text}");
        assert!(text.contains("Adjudicación ½-½"), "decoded: {text}");
        let import = parse_pgn_with_report(&text).unwrap();
        assert_eq!(import.game.total_plies(), 2);
        assert!(import
            .game
            .comments()
            .iter()
            .any(|c| c.text.contains("½-½")));
    }

    #[test]
    fn valid_utf8_is_untouched_and_a_bom_is_dropped() {
        let text = decode_pgn_bytes("1. e4 {Grüße} *".as_bytes());
        assert_eq!(&*text, "1. e4 {Grüße} *");
        let with_bom = decode_pgn_bytes(b"\xef\xbb\xbf[Event \"x\"]\n");
        assert_eq!(&*with_bom, "[Event \"x\"]\n");
    }

    #[test]
    fn clean_game_reports_nothing_ignored() {
        let import = parse_pgn_with_report("1. e4 e5 *").unwrap();
        assert_eq!(import.ignored.summary(), None);
    }

    #[test]
    fn the_pgn_result_is_read_from_the_tag_or_the_final_token() {
        let import = parse_pgn_with_report("[Result \"1-0\"]\n\n1. e4 e5 1-0\n").unwrap();
        assert_eq!(import.result, Some(PgnResult::WhiteWin));
        let import = parse_pgn_with_report("1. e4 e5 0-1\n").unwrap();
        assert_eq!(import.result, Some(PgnResult::BlackWin));
        let import = parse_pgn_with_report("1. e4 e5 1/2-1/2\n").unwrap();
        assert_eq!(import.result, Some(PgnResult::Draw));
        let import = parse_pgn_with_report("[Result \"*\"]\n\n1. e4 *\n").unwrap();
        assert_eq!(import.result, None);
        let import = parse_pgn_with_report("[Result \"0-1\"]\n\n1. e4\n").unwrap();
        assert_eq!(import.result, Some(PgnResult::BlackWin));
    }

    #[test]
    fn move_numbers_glued_to_moves_and_check_suffixes_are_read() {
        let game = parse_pgn("1.e4 e5 2.Nf3 Nc6 3.Bb5+ a6 4.Ba4 Nf6 5.O-O\n").unwrap();
        assert_eq!(
            sans(&game),
            vec!["e4", "e5", "Nf3", "Nc6", "Bb5", "a6", "Ba4", "Nf6", "O-O"]
        );
    }

    #[test]
    fn result_tag_follows_the_ending_the_game_loop_gives() {
        let mut game = GameState::new();
        game.play_squares(
            Square::from_ascii(b"e2").unwrap(),
            Square::from_ascii(b"e4").unwrap(),
            None,
        )
        .unwrap();
        assert!(to_pgn(&game, None).contains("[Result \"*\"]"));
        let resigned = Some(Ending::Resigned {
            loser: crate::chess::PieceColor::Black,
        });
        assert_eq!(result_token(&game, resigned), "1-0");
        let text = to_pgn(&game, Some(Ending::DrawAgreed));
        assert!(text.contains("[Result \"1/2-1/2\"]"));
        assert!(text.trim_end().ends_with("1/2-1/2"));
    }

    #[test]
    fn mate_suffix_is_read_and_the_result_is_derived_from_the_position() {
        // Scholar's mate: 4.Qxf7# ends the game with White winning.
        let game = parse_pgn("1.e4 e5 2.Bc4 Nc6 3.Qh5 Nf6 4.Qxf7#\n").unwrap();
        assert_eq!(sans(&game).last().map(String::as_str), Some("Qxf7#"));
        assert!(game.is_checkmate());
        assert_eq!(result_token(&game, None), "1-0");
    }

    /// Text of a PGN file that ships with the repository (`PGN/`).
    fn bundled_pgn(name: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("PGN")
            .join(name);
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|err| panic!("fixture {} must be readable: {}", path.display(), err));
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[test]
    fn real_world_game_with_crlf_glued_numbers_and_suffixes_loads_fully() {
        // The bundled PGN: CRLF endings, `1.d4` style numbers, `O-O`,
        // `Rxd1+` and a result token directly after the last move.
        let import = parse_pgn_with_report(&bundled_pgn("WorldChamp1972.pgn")).unwrap();
        assert_eq!(
            import.game.total_plies(),
            111,
            "55 full moves and White's 56th"
        );
        assert_eq!(
            import
                .game
                .active_history()
                .last()
                .map(|p| p.san.to_string())
                .as_deref(),
            Some("Kd6")
        );
        assert_eq!(
            import.ignored.games, 20,
            "the other games of the collection are skipped"
        );
    }

    #[test]
    fn only_the_first_game_of_a_file_is_read() {
        let text = "[Event \"One\"]\n\n1. e4 *\n\n[Event \"Two\"]\n\n1. d4 *\n";
        let game = parse_pgn(text).unwrap();
        assert_eq!(sans(&game), vec!["e4"]);
    }

    #[test]
    fn unquoted_tag_values_are_accepted() {
        // Missing quotes around the FEN must not drop the starting position.
        let text = "[FEN rnbqkb1r/ppp1pppp/5n2/3p4/3P1B2/5N2/PPP1PPPP/RN1QKB1R b KQkq - 3 3]\n\n3... c5 *\n";
        let game = parse_pgn(text).unwrap();
        assert_eq!(sans(&game), vec!["c5"]);
    }

    #[test]
    fn quoted_tag_values_survive_escaping() {
        let (tags, _, _) = split_tags_and_movetext("[Event \"A \\\"quoted\\\" name\"]\n\n*\n");
        assert_eq!(
            tags,
            vec![("Event".to_string(), "A \"quoted\" name".to_string())]
        );
    }

    #[test]
    fn saving_keeps_every_move_even_when_browsing_back() {
        let mut game = GameState::new();
        for (from, to) in [("e2", "e4"), ("e7", "e5"), ("g1", "f3"), ("b8", "c6")] {
            game.play_squares(sq(from), sq(to), None).unwrap();
        }
        game.goto_start();
        let text = to_pgn(&game, None);
        assert!(
            text.contains("1. e4 e5 2. Nf3 Nc6 *"),
            "saved text: {}",
            text
        );
        assert_eq!(game.cur_ply(), 0, "saving must not move the cursor");
    }

    const ANNOTATED: &str = "[Event \"WCh\"]\n[White \"Spassky\"]\n[Black \"Fischer\"]\n\
        [WhiteElo \"2660\"]\n[Result \"0-1\"]\n[PlyCount \"3\"]\n\n\
        1. d4 {main} Nf6 $1 (1... d5 2. c4 1-0) 2. c4 {ends 1-0} 0-1\n";

    #[test]
    fn a_loaded_game_is_saved_with_its_tags_variations_and_nags() {
        let import = parse_pgn_with_report(ANNOTATED).unwrap();
        let loaded = LoadedPgn::new(ANNOTATED, &import.game);
        let ending = Some(Ending::FromPgn {
            winner: Some(PieceColor::Black),
        });
        assert_eq!(loaded.render(&import.game, ending).unwrap(), ANNOTATED);
    }

    #[test]
    fn moves_added_to_a_loaded_game_follow_its_annotated_text() {
        let import = parse_pgn_with_report(ANNOTATED).unwrap();
        let loaded = LoadedPgn::new(ANNOTATED, &import.game);
        let mut game = import.game;
        game.apply_uci("e7e6").unwrap();
        game.apply_uci("b1c3").unwrap();
        let text = loaded.render(&game, None).unwrap();
        assert!(text.contains("[White \"Spassky\"]"), "{text}");
        assert!(text.contains("[Result \"*\"]"), "{text}");
        assert!(text.contains("[PlyCount \"5\"]"), "{text}");
        assert!(
            text.ends_with(
                "\n1. d4 {main} 1... Nf6 $1 (1... d5 2. c4) 2. c4 {ends 1-0} 2... e6 3. Nc3 *\n"
            ),
            "{text}"
        );
        assert_eq!(sans(&parse_pgn(&text).unwrap()), sans(&game));
    }

    #[test]
    fn moves_after_an_unclosed_comment_are_saved() {
        let text = "[White \"A\"]\n\n1. e4 e5 {never closed 1-0\n";
        let mut game = parse_pgn_with_report(text).unwrap().game;
        let loaded = LoadedPgn::new(text, &game);
        game.apply_uci("g1f3").unwrap();
        let saved = loaded.render(&game, None).unwrap();
        assert!(
            saved.ends_with("1. e4 e5 {never closed 1-0} 2. Nf3 *\n"),
            "{saved}"
        );
    }

    /// The movetext of `text` after reading and writing it.
    fn rewritten(text: &str) -> String {
        let import = parse_pgn_with_report(text).unwrap();
        let mut loaded = LoadedPgn::new(text, &import.game);
        loaded.set_tags(vec![("White".into(), "A".into())]);
        let saved = loaded.render(&import.game, None).unwrap();
        saved.split_once("\n\n").unwrap().1.replace('\n', " ")
    }

    #[test]
    fn variations_comments_and_nags_survive_reading_and_writing() {
        for text in [
            "{Start} 1. e4 $1 $14 {a} {b} 1... e5 ({why} 1... c5 $5 2. Nf3 (2. Nc3 \
             {closed} 2... Nc6) 2... d6) (1... e6) 2. Nf3 * ",
            "1. e4 ({first} 1. d4 d5 {x}) 1... e5 * ",
            "* ",
        ] {
            assert_eq!(rewritten(text), text);
        }
        assert_eq!(
            rewritten("1.e4!(1.d4?! ;to the end\n d5!?)e5$2 2.Nf3+ !! 1/2-1/2"),
            "1. e4 $1 (1. d4 $6 {to the end} 1... d5 $5) 1... e5 $2 2. Nf3 $3 * "
        );
    }

    #[test]
    fn a_variation_is_kept_up_to_an_illegal_move() {
        let text = "1. e4 e5 (1... c5 2. Ke5 Nf6 (2... d6) {x} 3. a3) (1... e6 2. d4) 2. Nf3 *";
        let import = parse_pgn_with_report(text).unwrap();
        assert_eq!(import.ignored.variations, 1);
        assert_eq!(
            rewritten(text),
            "1. e4 e5 (1... c5) (1... e6 2. d4) 2. Nf3 * "
        );
        // Brackets that do not match do no harm.
        assert_eq!(rewritten("(1. d4) 1. e4 ) e5 ("), "1. d4 (1. e4 e5) * ");
    }

    #[test]
    fn a_variation_does_not_change_the_result_of_the_file() {
        let import = parse_pgn_with_report(ANNOTATED).unwrap();
        let loaded = LoadedPgn::new(ANNOTATED, &import.game);
        let mut game = import.game;
        game.goto_start();
        game.apply_uci("c2c4").unwrap();
        let text = loaded.render(&game, None).unwrap();
        assert!(text.contains("[Result \"0-1\"]"), "{text}");
        assert!(text.contains("[PlyCount \"3\"]"), "{text}");
        assert!(text.contains("1. d4 {main} (1. c4) 1... Nf6"), "{text}");
        assert!(text.ends_with(" 0-1\n"), "{text}");
    }

    #[test]
    fn a_loaded_game_that_ends_in_mate_is_saved_unchanged() {
        let text = "[White \"A\"]\n[Result \"0-1\"]\n\n1. f3 e5 2. g4 {ouch} Qh4# 0-1\n";
        let game = parse_pgn_with_report(text).unwrap().game;
        let loaded = LoadedPgn::new(text, &game);
        assert!(game.is_checkmate());
        assert_eq!(loaded.render(&game, None).unwrap(), text);
    }

    #[test]
    fn another_game_does_not_inherit_the_loaded_text() {
        let import = parse_pgn_with_report(ANNOTATED).unwrap();
        let loaded = LoadedPgn::new(ANNOTATED, &import.game);
        let mut other = GameState::new();
        other.apply_uci("e2e4").unwrap();
        assert!(loaded.render(&other, None).is_none());
    }

    #[test]
    fn comments_are_written_and_read_back() {
        let import = parse_pgn_with_report("{Start} 1. e4 {best by test} e5 2. Nf3 *").unwrap();
        let text = to_pgn(&import.game, None);
        assert!(
            text.contains("{Start} 1. e4 {best by test} 1... e5 2. Nf3 *"),
            "{text}"
        );
        let again = parse_pgn_with_report(&text).unwrap();
        assert_eq!(again.game.comments(), import.game.comments());
    }

    #[test]
    fn an_unclosed_comment_does_not_swallow_the_following_games() {
        let text = "[Event \"One\"]\n\n1. e4 {oops e5 1-0\n\n\
                    [Event \"Two\"]\n[White \"C\"]\n\n1. d4 d5 0-1\n\n\
                    [Event \"Three\"]\n\n1. c4 1-0\n";
        let collection = parse_pgn_collection(text).unwrap();
        assert_eq!(collection.games.len(), 3);
        assert_eq!(collection.games[1].white, "C");
        assert_eq!(collection.games[2].event, "Three");
    }

    #[test]
    fn comparable_moves_ignore_how_a_game_was_written() {
        assert_eq!(
            comparable_moves("1. e4 {x} e5 (1... c5) 2. 0-0+ $1 e8=Q# 1-0"),
            comparable_moves("1.e4 e5 2.O-O e8Q *")
        );
        assert_ne!(comparable_moves("1. e4 e5"), comparable_moves("1. d4 d5"));
    }

    #[test]
    fn a_result_named_in_a_comment_is_not_the_result() {
        let result = |moves: &str| {
            let text = format!("[Result \"*\"]\n\n{moves}\n");
            parse_pgn_with_report(&text).unwrap().result
        };
        assert_eq!(result("1. e4 {a draw 1/2-1/2 was offered, 1-0} e5 *"), None);
        assert_eq!(result("1. e4 e5 (1... c5 1-0) *"), None);
        assert_eq!(result("1. e4 {1-0}"), None);
        assert_eq!(
            result("1. e4 e5 0-1 {White resigns}"),
            Some(PgnResult::BlackWin)
        );
    }
}
