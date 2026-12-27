//! ECO opening names.
//!
//! The table is the CC0 `lichess-org/chess-openings` data shipped as
//! `public/data/openings/openings.tsv`. Each line is replayed once and the
//! final position is mapped to its code and name. Matching ignores the
//! half-move and full-move counters, so the name follows the board position.
//!
//! This is a name lookup, not a book. It labels the book box, and the database
//! uses it to give games without an `ECO` tag a code.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use shakmaty::san::SanPlus;
use shakmaty::{Chess, Position};

use super::game_state::position_key;

/// A read failure for the opening table.
#[derive(Debug)]
pub enum OpeningError {
    /// The table file could not be read.
    Read {
        /// File that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
}

impl std::fmt::Display for OpeningError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpeningError::Read { path, source } => {
                write!(f, "could not read `{}`: {}", path.display(), source)
            }
        }
    }
}

impl std::error::Error for OpeningError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OpeningError::Read { source, .. } => Some(source),
        }
    }
}

/// The table that comes with this build. What the database writes must not
/// depend on the files of the installation.
const BUILT_IN: &str = include_str!("../../public/data/openings/openings.tsv");

/// Opening names keyed by the position after their PGN line.
#[derive(Debug, Default)]
pub struct OpeningNames {
    /// Position key → ECO code and name.
    by_position: HashMap<u64, (String, String)>,
    /// Half-moves of the longest line.
    longest: usize,
}

impl OpeningNames {
    /// The table that comes with this build, read on first use.
    pub fn built_in() -> &'static Self {
        static TABLE: OnceLock<OpeningNames> = OnceLock::new();
        TABLE.get_or_init(|| Self::parse(BUILT_IN))
    }

    /// Read and index the table at `path`.
    pub fn load(path: &Path) -> Result<Self, OpeningError> {
        let text = std::fs::read_to_string(path).map_err(|source| OpeningError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Self::parse(&text))
    }

    /// Index tab-separated `eco`, `name`, `pgn` rows. A malformed row is
    /// skipped; the table is data, not user input.
    pub fn parse(text: &str) -> Self {
        let mut table = Self::default();
        for line in text.lines().skip(1) {
            let mut fields = line.splitn(3, '\t');
            let (Some(eco), Some(name), Some(pgn)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Some((key, plies)) = key_after_pgn(pgn) else {
                continue;
            };
            table.longest = table.longest.max(plies);
            table
                .by_position
                .entry(key)
                .or_insert_with(|| (eco.to_string(), name.to_string()));
        }
        table
    }

    /// The name of the opening that ends at `position`, if the table has it.
    pub fn name_for(&self, position: &Chess) -> Option<&str> {
        let (_, name) = self.by_position.get(&position_key(position))?;
        Some(name)
    }

    /// The ECO code of the opening that ends at `position`, if the table has it.
    pub fn eco_for(&self, position: &Chess) -> Option<&str> {
        let (eco, _) = self.by_position.get(&position_key(position))?;
        Some(eco)
    }

    /// No opening in the table is longer than this many half-moves.
    pub fn longest(&self) -> usize {
        self.longest
    }

    /// Number of indexed positions, for logs and tests.
    pub fn len(&self) -> usize {
        self.by_position.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.by_position.is_empty()
    }
}

/// Play a PGN line and return its final position key and its length, or `None`
/// if a token is not legal. Move numbers (`1.`, `1...`) are skipped.
fn key_after_pgn(pgn: &str) -> Option<(u64, usize)> {
    let mut position = Chess::default();
    let mut plies = 0;
    for token in pgn.split_whitespace() {
        if token.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let san = SanPlus::from_ascii(token.as_bytes()).ok()?;
        let m = san.san.to_move(&position).ok()?;
        position.play_unchecked(m);
        plies += 1;
    }
    Some((position_key(&position), plies))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after_line(line: &str) -> Chess {
        let mut position = Chess::default();
        for token in line.split_whitespace() {
            if token.starts_with(|c: char| c.is_ascii_digit()) {
                continue;
            }
            let san = SanPlus::from_ascii(token.as_bytes()).unwrap();
            let m = san.san.to_move(&position).unwrap();
            position.play_unchecked(m);
        }
        position
    }

    #[test]
    fn opening_names_follow_the_position() {
        let names = OpeningNames::parse(
            "eco\tname\tpgn\n\
             C20\tOpen Game\t1. e4 e5\n\
             B20\tSicilian Defense\t1. e4 c5\n\
             C50\tItalian Game\t1. e4 e5 2. Nf3 Nc6 3. Bc4\n",
        );
        assert_eq!(names.name_for(&after_line("1. e4 e5")), Some("Open Game"));
        assert_eq!(
            names.name_for(&after_line("1. e4 c5")),
            Some("Sicilian Defense")
        );
        assert_eq!(
            names.name_for(&after_line("1. e4 e5 2. Nf3 Nc6 3. Bc4")),
            Some("Italian Game")
        );
        assert_eq!(
            names.name_for(&Chess::default()),
            None,
            "the start position is not in the table"
        );
    }

    #[test]
    fn malformed_rows_are_skipped() {
        let names = OpeningNames::parse(
            "eco\tname\tpgn\n\
             not a row\n\
             A00\tAmar Opening\t1. Nh3\n",
        );
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn the_built_in_table_knows_the_codes() {
        let table = OpeningNames::built_in();
        assert!(table.len() > 3_000);
        assert!((20..=40).contains(&table.longest()), "{}", table.longest());
        let najdorf = after_line("1. e4 c5 2. Nf3 d6 3. d4 cxd4 4. Nxd4 Nf6 5. Nc3 a6");
        assert_eq!(table.eco_for(&najdorf), Some("B90"));
    }
}
