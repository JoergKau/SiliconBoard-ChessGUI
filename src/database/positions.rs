//! Finding the games that went through a position or had certain pieces left,
//! and what was played in a position.
//!
//! The moves are stored so compactly that playing through every game takes
//! about a second for a million of them. An index would need one row per
//! half-move, several times the size of the games.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use rusqlite::types::Value;
use rusqlite::Connection;
use shakmaty::san::SanPlus;
use shakmaty::{Color, Move, Position};

use super::codec;
use super::model::{Explored, ExploredMove, GameFilter, Material, MoveCount, PositionTarget};
use super::parallel;
use super::store::DbError;

/// Games read before the threads look at them.
const CHUNK: usize = 50_000;

/// The condition on `games g` that [`prepare`] makes usable.
pub const CONDITION: &str = "g.id IN (SELECT id FROM temp.position_matches)";

/// The result of the last search. The table, its count and each further page
/// ask for the same games one after the other.
static LAST: Mutex<Option<Search>> = Mutex::new(None);

/// A search and its result.
struct Search {
    file: FileState,
    filter: GameFilter,
    games: Arc<Vec<i64>>,
}

/// Tells whether a database file was changed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileState {
    path: PathBuf,
    /// Size and time of the file, and of its write-ahead log unless empty.
    parts: [Option<(u64, SystemTime)>; 2],
}

impl FileState {
    /// The state of the file behind `conn`, or `None` when it has none.
    fn of(conn: &Connection) -> Option<Self> {
        let path = conn.path().filter(|path| !path.is_empty())?;
        let state = |path: String| {
            let meta = std::fs::metadata(path).ok()?;
            Some((meta.len(), meta.modified().ok()?)).filter(|(size, _)| *size > 0)
        };
        Some(Self {
            path: PathBuf::from(path),
            parts: [state(path.to_string()), state(format!("{path}-wal"))],
        })
    }
}

/// Whether [`prepare`] has something to look for.
pub fn needed(filter: &GameFilter) -> bool {
    filter.position.is_some() || filter.material.is_some()
}

/// Look for the position and the material of `filter`, and put the games into
/// the temporary table [`CONDITION`] reads. `where_sql` and `values` are the
/// other conditions of the filter; only games that meet them are looked at.
pub fn prepare(
    conn: &Connection,
    filter: &GameFilter,
    where_sql: &str,
    values: Vec<Value>,
) -> Result<(), DbError> {
    // Held while searching: a second request for the same games waits for the
    // result and does not search again.
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let file = FileState::of(conn);
    let known = last
        .as_ref()
        .filter(|last| Some(&last.file) == file.as_ref() && last.filter == *filter)
        .map(|last| last.games.clone());
    let games = match known {
        Some(games) => games,
        None => {
            let sql = format!("SELECT g.id, g.start_fen, g.pgn FROM games g {where_sql}");
            let mut statement = conn.prepare(&sql)?;
            let mut rows = statement.query(rusqlite::params_from_iter(values))?;
            let mut found = Vec::new();
            loop {
                let mut chunk: Vec<(i64, Option<String>, Vec<u8>)> = Vec::new();
                while chunk.len() < CHUNK {
                    let Some(row) = rows.next()? else { break };
                    chunk.push((row.get(0)?, row.get(1)?, row.get(2)?));
                }
                if chunk.is_empty() {
                    break;
                }
                let reached = parallel::map(&chunk, |(_, start_fen, blob)| {
                    matches(blob, start_fen.as_deref(), filter)
                });
                found.extend(
                    chunk
                        .iter()
                        .zip(reached)
                        .filter(|(_, reached)| *reached)
                        .map(|((id, ..), _)| *id),
                );
            }
            let games = Arc::new(found);
            *last = file.map(|file| Search {
                file,
                filter: filter.clone(),
                games: games.clone(),
            });
            games
        }
    };
    drop(last);

    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.position_matches;
         CREATE TEMP TABLE position_matches(id INTEGER PRIMARY KEY);",
    )?;
    let mut insert = conn.prepare("INSERT INTO temp.position_matches(id) VALUES(?1)")?;
    let tx = conn.unchecked_transaction()?;
    for id in games.iter() {
        insert.execute([id])?;
    }
    tx.commit()?;
    Ok(())
}

/// Whether a stored game has what `filter` looks for on the board.
fn matches(blob: &[u8], start_fen: Option<&str>, filter: &GameFilter) -> bool {
    let mut position_found = filter.position.is_none();
    let mut material_found = filter.material.is_none();
    let material_pieces = filter.material.as_ref().map_or(0, Material::pieces);
    // How many positions in a row had the material.
    let mut held = 0;
    codec::walk(blob, start_fen, |position, next| {
        let pieces = position.board().occupied().count();
        if let Some(target) = filter.position.as_ref().filter(|_| !position_found) {
            position_found = target.is(position);
        }
        if let Some(material) = filter.material.as_ref().filter(|_| !material_found) {
            if pieces == material_pieces && material.is_on(position.board()) {
                held += 1;
            } else {
                held = 0;
            }
            // In the middle of an exchange does not count.
            material_found = held > HELD_FOR || (held > 0 && next.is_none());
        }
        let position_possible = || {
            filter
                .position
                .as_ref()
                .is_some_and(|target| target.can_follow(position.board()))
        };
        // Pieces never come back, so the rest of the game may not match.
        let possible = (position_found || position_possible())
            && (material_found || pieces >= material_pieces);
        possible && !(position_found && material_found)
    });
    position_found && material_found
}

/// The half-moves some material must stay on the board to count.
const HELD_FOR: usize = 2;

/// What was played in `target` in the games on which `where_sql` holds. Each
/// game counts once, however it reached the position. `None` when `cancel` was
/// set before the end.
pub fn explore(
    conn: &Connection,
    target: &PositionTarget,
    where_sql: &str,
    values: Vec<Value>,
    cancel: &AtomicBool,
) -> Result<Option<Explored>, DbError> {
    let elo = match target.turn {
        Color::White => "g.white_elo",
        Color::Black => "g.black_elo",
    };
    let sql =
        format!("SELECT g.pgn, g.start_fen, g.result, {elo}, g.date_key FROM games g {where_sql}");
    let mut total = MoveCount::default();
    // The position is needed to write the moves down.
    let mut moves: HashMap<Move, (MoveCount, String)> = HashMap::new();
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(rusqlite::params_from_iter(values))?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut chunk: Vec<ExploredGame> = Vec::new();
        while chunk.len() < CHUNK {
            let Some(row) = rows.next()? else { break };
            chunk.push(ExploredGame {
                blob: row.get(0)?,
                start_fen: row.get(1)?,
                result: row.get(2)?,
                elo: row.get(3)?,
                date_key: row.get(4)?,
            });
        }
        if chunk.is_empty() {
            break;
        }
        let found = parallel::map(&chunk, |game| {
            let mut found: Option<Option<(Move, String)>> = None;
            codec::walk(&game.blob, game.start_fen.as_deref(), |position, next| {
                if target.is(position) {
                    found = Some(next.map(|m| {
                        let san = SanPlus::from_move(position.clone(), m);
                        (m, san.to_string())
                    }));
                }
                found.is_none() && target.can_follow(position.board())
            });
            found
        });
        for (game, found) in chunk.iter().zip(found) {
            let Some(next) = found else { continue };
            total.add(game.result, game.elo, game.date_key);
            if let Some((m, san)) = next {
                let (count, _) = moves
                    .entry(m)
                    .or_insert_with(|| (MoveCount::default(), san));
                count.add(game.result, game.elo, game.date_key);
            }
        }
    }
    let mut moves: Vec<ExploredMove> = moves
        .into_iter()
        .map(|(m, (count, san))| ExploredMove { m, san, count })
        .collect();
    moves.sort_by(|a, b| (b.count.games, &a.san).cmp(&(a.count.games, &b.san)));
    Ok(Some(Explored { total, moves }))
}

/// What [`explore`] needs of a game.
struct ExploredGame {
    blob: Vec<u8>,
    start_fen: Option<String>,
    result: i64,
    elo: Option<i64>,
    date_key: i64,
}
