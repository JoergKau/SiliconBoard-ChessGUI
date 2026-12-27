//! SQL for the game table: filtered pages, counts, stats and maintenance.
//!
//! Every user value is a bound parameter — the SQL text itself is assembled
//! only from fixed fragments, so no search field can change the statement's
//! shape or inject SQL. The `WHERE` builder produces one predicate per active
//! filter, which keeps the query readable and lets SQLite use the index that
//! matches the most selective column (`games_white`/`games_black` for a player
//! search, `games_date` for a year range and so on).
//!
//! Paging is `LIMIT/OFFSET` because the browser shows numbered pages; a deep
//! page on an 11 M-row database costs one indexed scan, which the performance
//! budget allows. Counting is a separate query so the table can appear while
//! the total is still being computed.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension};

use crate::chess::pgn;

use super::codec::{result_text, StoredGame, STORED_COLUMNS, STORED_TABLES};
use super::import::normalize_player;
use super::model::{
    DbStats, Explored, GameFilter, GamePage, GameRow, PositionTarget, ResultMask, SideFilter,
    SortDir, SortKey,
};
use super::store::DbError;
use super::{parallel, positions};

/// One page of the table is this many rows unless a caller says otherwise.
pub const DEFAULT_PAGE_SIZE: usize = 100;

/// `%text%` with LIKE's wildcards escaped, so a player called `A_B` is found
/// literally.
fn like_contains(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

/// `text%` with LIKE's wildcards escaped, for relevance ranking.
fn like_prefix(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("{escaped}%")
}

/// Build the `WHERE …` clause and its bound values for a filter.
///
/// The `g` alias is the games table; sub-selects reach `players` and `events`
/// by name. `1=1` is the always-true seed, so appending conditions never needs
/// a special case.
///
/// The player and Elo fields are coupled:
///
/// * with a player name, the Elo range is that player's rating on whichever
///   side they played (`Carlsen, both sides, 2800–2900` = Carlsen games where
///   *he* was rated that high);
/// * without a player name, `Both sides` (the `Either` variant) requires **both**
///   ratings in the window — a 2058–1600 game is not a match for `max 1800`;
///   `White`/`Black` restrict it to that one side's rating.
fn build_where(filter: &GameFilter) -> (String, Vec<Value>) {
    let mut parts: Vec<String> = vec!["1=1".to_string()];
    let mut values: Vec<Value> = Vec::new();

    if !filter.include_deleted {
        parts.push("(g.flags & 1) = 0".to_string());
    }

    let player_norm = normalize_player(&filter.player);
    let player = (!player_norm.is_empty()).then(|| {
        if filter.player_exact {
            player_norm
        } else {
            like_contains(&player_norm)
        }
    });
    let elo = (filter.elo_min.is_some() || filter.elo_max.is_some()).then(|| {
        (
            i64::from(filter.elo_min.unwrap_or(0)),
            i64::from(filter.elo_max.unwrap_or(u16::MAX)),
        )
    });

    let (white, white_values) = side_condition(
        "g.white_id",
        "g.white_elo",
        &player,
        filter.player_exact,
        elo,
    );
    let (black, black_values) = side_condition(
        "g.black_id",
        "g.black_elo",
        &player,
        filter.player_exact,
        elo,
    );
    match filter.side {
        SideFilter::Either => {
            if player.is_some() {
                // A named player: the range is that player's own rating, on
                // whichever side they had it.
                match (white.is_empty(), black.is_empty()) {
                    (true, true) => {}
                    (false, true) => {
                        parts.push(white);
                        values.extend(white_values);
                    }
                    (true, false) => {
                        parts.push(black);
                        values.extend(black_values);
                    }
                    (false, false) => {
                        parts.push(format!("(({white}) OR ({black}))"));
                        values.extend(white_values);
                        values.extend(black_values);
                    }
                }
            } else if let Some((min, max)) = elo {
                // No player named: "both sides" means both ratings must fall
                // inside the window. A game rated 2058–1600 is *not* a match
                // for "max 1800", even though one of its players is.
                parts.push(
                    "(g.white_elo IS NOT NULL AND g.white_elo BETWEEN ? AND ?
                      AND g.black_elo IS NOT NULL AND g.black_elo BETWEEN ? AND ?)"
                        .to_string(),
                );
                values.extend([
                    Value::Integer(min),
                    Value::Integer(max),
                    Value::Integer(min),
                    Value::Integer(max),
                ]);
            }
        }
        SideFilter::White => {
            if !white.is_empty() {
                parts.push(white);
                values.extend(white_values);
            }
        }
        SideFilter::Black => {
            if !black.is_empty() {
                parts.push(black);
                values.extend(black_values);
            }
        }
    }

    let event = filter.event.trim();
    if !event.is_empty() {
        parts.push(
            "g.event_id IN (SELECT id FROM events WHERE name LIKE ? ESCAPE '\\')".to_string(),
        );
        values.push(Value::Text(like_contains(event)));
    }

    if !filter.results.any() {
        // No result ticked: match nothing, which is what the checkboxes mean.
        parts.push("0=1".to_string());
    } else if filter.results != ResultMask::default() {
        let codes = filter.results.codes();
        let placeholders = vec!["?"; codes.len()].join(", ");
        parts.push(format!("g.result IN ({placeholders})"));
        values.extend(codes.into_iter().map(Value::Integer));
    }

    if let Some(from) = filter.year_from {
        parts.push("g.date_key >= ?".to_string());
        values.push(Value::Integer(i64::from(from) * 10_000 + 101));
    }
    if let Some(to) = filter.year_to {
        // 0 means that the year is unknown, not that it was long ago.
        parts.push("g.date_key BETWEEN 1 AND ?".to_string());
        values.push(Value::Integer(i64::from(to) * 10_000 + 1231));
    }

    if let Some((from, to)) = &filter.eco {
        parts.push("g.eco BETWEEN ? AND ?".to_string());
        values.extend([Value::Text(from.clone()), Value::Text(to.clone())]);
    }
    // Black's last move may be missing.
    if let Some(moves) = filter.moves_min {
        parts.push("g.ply_count >= ?".to_string());
        values.push(Value::Integer(i64::from(moves) * 2 - 1));
    }
    if let Some(moves) = filter.moves_max {
        parts.push("g.ply_count <= ?".to_string());
        values.push(Value::Integer(i64::from(moves) * 2));
    }
    let annotator = filter.annotator.trim();
    if !annotator.is_empty() {
        parts.push("g.annotator LIKE ? ESCAPE '\\'".to_string());
        values.push(Value::Text(like_contains(annotator)));
    }

    (format!("WHERE {}", parts.join(" AND ")), values)
}

/// One side's player/Elo condition, appending its bound values in the order
/// the placeholders appear in the returned fragment.
fn side_condition(
    player_column: &str,
    elo_column: &str,
    player: &Option<String>,
    exact: bool,
    elo: Option<(i64, i64)>,
) -> (String, Vec<Value>) {
    let mut conditions: Vec<String> = Vec::new();
    let mut values: Vec<Value> = Vec::new();
    if let Some(pattern) = player {
        if exact {
            conditions.push(format!(
                "{player_column} IN (SELECT id FROM players WHERE norm = ?)"
            ));
        } else {
            conditions.push(format!(
                "{player_column} IN (SELECT id FROM players WHERE norm LIKE ? ESCAPE '\\')"
            ));
        }
        values.push(Value::Text(pattern.clone()));
    }
    if let Some((min, max)) = elo {
        conditions.push(format!(
            "({elo_column} IS NOT NULL AND {elo_column} BETWEEN ? AND ?)"
        ));
        values.push(Value::Integer(min));
        values.push(Value::Integer(max));
    }
    (conditions.join(" AND "), values)
}

/// The SQL column a [`SortKey`] sorts by.
fn sort_column(key: SortKey) -> &'static str {
    match key {
        SortKey::Id => "g.id",
        SortKey::Date => "g.date_key",
        SortKey::WhiteElo => "g.white_elo",
        SortKey::BlackElo => "g.black_elo",
        SortKey::PlyCount => "g.ply_count",
        SortKey::Eco => "g.eco",
        SortKey::WhiteName => "w.name",
        SortKey::BlackName => "b.name",
    }
}

/// Build the `WHERE` clause of a filter for a query on this connection.
///
/// Positions and material cannot be expressed in SQL. The games that have them
/// are looked up here and end up in a temporary table of the connection.
fn prepare_where(conn: &Connection, filter: &GameFilter) -> Result<(String, Vec<Value>), DbError> {
    let (mut where_sql, values) = build_where(filter);
    if positions::needed(filter) {
        positions::prepare(conn, filter, &where_sql, values.clone())?;
        where_sql.push_str(" AND ");
        where_sql.push_str(positions::CONDITION);
    }
    Ok((where_sql, values))
}

/// One filtered page of the game table.
///
/// `page` is zero-based. One extra row is fetched so the caller knows whether
/// another page follows without a second count.
pub fn page(
    conn: &Connection,
    filter: &GameFilter,
    sort: SortKey,
    direction: SortDir,
    page: usize,
    page_size: usize,
) -> Result<GamePage, DbError> {
    let (where_sql, values) = prepare_where(conn, filter)?;
    let sql = format!(
        "SELECT g.id, w.name, b.name, g.date_key, g.result, COALESCE(e.name, ''),
                g.white_elo, g.black_elo, g.ply_count, g.flags, COALESCE(g.eco, '')
         FROM games g
         JOIN players w ON w.id = g.white_id
         JOIN players b ON b.id = g.black_id
         LEFT JOIN events e ON e.id = g.event_id
         {where_sql}
         ORDER BY {column} {dir}, g.id {dir}
         LIMIT ? OFFSET ?",
        column = sort_column(sort),
        dir = direction.sql()
    );
    let mut all = values;
    all.push(Value::Integer(page_size as i64 + 1));
    all.push(Value::Integer((page * page_size) as i64));

    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(all), |row| {
        Ok(GameRow {
            id: row.get(0)?,
            white: row.get(1)?,
            black: row.get(2)?,
            date_key: row.get(3)?,
            result: result_text(row.get(4)?).to_string(),
            event: row.get(5)?,
            white_elo: row.get(6)?,
            black_elo: row.get(7)?,
            ply_count: row.get(8)?,
            flags: row.get(9)?,
            eco: row.get(10)?,
        })
    })?;
    let mut collected: Vec<GameRow> = rows.collect::<Result<_, _>>()?;
    let has_more = collected.len() > page_size;
    collected.truncate(page_size);
    Ok(GamePage {
        rows: collected,
        has_more,
    })
}

/// How many games the filter matches. Run as its own job: on a large database
/// this takes seconds and must not hold up the first page.
pub fn count(conn: &Connection, filter: &GameFilter) -> Result<u64, DbError> {
    let (where_sql, values) = prepare_where(conn, filter)?;
    let sql = format!("SELECT COUNT(*) FROM games g {where_sql}");
    let total: i64 = conn.query_row(&sql, rusqlite::params_from_iter(values), |row| row.get(0))?;
    Ok(total.max(0) as u64)
}

/// What was played in a position, in the games of `filter`. Its own position
/// and material are left out. `None` when `cancel` was set.
pub fn explore(
    conn: &Connection,
    filter: &GameFilter,
    target: &PositionTarget,
    cancel: &AtomicBool,
) -> Result<Option<Explored>, DbError> {
    let (where_sql, values) = build_where(filter);
    positions::explore(conn, target, &where_sql, values, cancel)
}

/// Stored player names matching every token the user has typed so far.
///
/// The browser's Player field uses this for its autocomplete list. Matching is
/// the same folded form the search uses (`normalize_player`), but one
/// condition per token, so the tokens may be typed in any order and may be
/// fragments: `magnus carl` finds `Carlsen, Magnus` before the word is
/// complete.
///
/// Relevance matters more than alphabetical order: a short exact name such as
/// `NN` would otherwise sit behind hundreds of names that merely contain `nn`
/// (`EveAnn`, `Schoenemann`, …) and never make a short popup. Exact display
/// names come first, then names that start with what was typed, then the rest
/// (shortest first). `limit` keeps the popup short.
pub fn player_suggestions(
    conn: &Connection,
    fragment: &str,
    limit: usize,
) -> Result<Vec<String>, DbError> {
    let norm = normalize_player(fragment);
    let typed = fragment.trim();
    if norm.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let patterns: Vec<String> = norm.split_whitespace().map(like_contains).collect();
    let conditions = vec!["norm LIKE ? ESCAPE '\\'"; patterns.len()].join(" AND ");
    let sql = format!(
        "SELECT name FROM players
         WHERE {conditions}
         ORDER BY
             (name = ? COLLATE NOCASE) DESC,
             (name LIKE ? ESCAPE '\\') DESC,
             length(name),
             name COLLATE NOCASE
         LIMIT ?"
    );
    // Placeholders bind in SQL text order: the WHERE patterns first, then the
    // two ORDER BY keys, then the limit.
    let mut values: Vec<Value> = patterns.into_iter().map(Value::Text).collect();
    values.push(Value::Text(typed.to_string()));
    values.push(Value::Text(like_prefix(typed)));
    values.push(Value::Integer(limit as i64));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(values), |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The counts the overview screen shows.
pub fn stats(conn: &Connection) -> Result<DbStats, DbError> {
    let games: i64 = conn.query_row(
        "SELECT COUNT(*) FROM games WHERE (flags & 1) = 0",
        [],
        |row| row.get(0),
    )?;
    // Players and events are the name tables: every name ever imported. That
    // is the number the user expects to see and it is a single COUNT.
    let players: i64 = conn.query_row("SELECT COUNT(*) FROM players", [], |row| row.get(0))?;
    let events: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
    Ok(DbStats {
        games: games.max(0) as u64,
        players: players.max(0) as u64,
        events: events.max(0) as u64,
    })
}

/// The PGN text of one game.
pub fn load_game(conn: &Connection, id: i64) -> Result<Option<Vec<u8>>, DbError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {STORED_COLUMNS} FROM {STORED_TABLES} WHERE g.id = ?1"
    ))?;
    let mut rows = statement.query([id])?;
    match rows.next()? {
        Some(row) => Ok(Some(StoredGame::from_row(row, 0)?.text()?)),
        None => Ok(None),
    }
}

/// The later copies of every game that is stored more than once, in id order.
///
/// The import dedupe key already stops identical games; this finds the same
/// game imported from two sources that write it differently. Pairing, date,
/// result and move count only narrow the search down: two blitz games of one
/// evening easily share all of them. A copy counts only when the starting
/// position and every move are the same as well. Games without moves have
/// nothing to compare and are never listed.
///
/// `None` means `cancel` was set before the search was complete.
pub fn duplicate_ids(conn: &Connection, cancel: &AtomicBool) -> Result<Option<Vec<i64>>, DbError> {
    let mut candidates = conn.prepare(
        "SELECT g.id, g.white_id, g.black_id, g.date_key, g.result, g.ply_count
         FROM games g JOIN (
             SELECT white_id, black_id, date_key, result, ply_count FROM games
             WHERE ply_count > 0
             GROUP BY white_id, black_id, date_key, result, ply_count
             HAVING COUNT(*) > 1
         ) c ON g.white_id = c.white_id AND g.black_id = c.black_id
            AND g.date_key = c.date_key AND g.result = c.result
            AND g.ply_count = c.ply_count
         ORDER BY g.white_id, g.black_id, g.date_key, g.result, g.ply_count, g.id",
    )?;
    let mut rows = candidates.query([])?;
    let mut group: Option<[i64; 5]> = None;
    let mut seen: HashSet<String> = HashSet::new();
    let mut duplicates = Vec::new();
    while let Some(row) = rows.next()? {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let id: i64 = row.get(0)?;
        let key = [
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
        ];
        if group != Some(key) {
            group = Some(key);
            seen.clear();
        }
        if let Some(line) = comparable_game(conn, id)? {
            if !seen.insert(line) {
                duplicates.push(id);
            }
        }
    }
    duplicates.sort_unstable();
    Ok(Some(duplicates))
}

/// Starting position and mainline of a stored game in one comparable string,
/// or `None` when it has no readable moves.
fn comparable_game(conn: &Connection, id: i64) -> Result<Option<String>, DbError> {
    let Some(stored) = load_game(conn, id)? else {
        return Ok(None);
    };
    let text = String::from_utf8_lossy(&stored);
    let (tags, movetext) = pgn::scan_game_text(&text);
    let moves = pgn::comparable_moves(&movetext);
    if moves.is_empty() {
        return Ok(None);
    }
    let start = tags
        .iter()
        .find(|(name, _)| name == "FEN")
        .map_or("", |(_, value)| value.trim());
    Ok(Some(format!("{start}\n{moves}")))
}

/// The stored PGN texts of the games `ids`, in that order. The housekeeping
/// action writes these to a PGN file before the rows go, so the user can check
/// what was removed.
pub fn stored_pgns(conn: &Connection, ids: &[i64]) -> Result<Vec<Vec<u8>>, DbError> {
    let mut games = Vec::with_capacity(ids.len());
    for id in ids {
        games.extend(load_game(conn, *id)?);
    }
    Ok(games)
}

/// Delete the games `ids` in one transaction. Returns how many there were.
pub fn delete_games(conn: &Connection, ids: &[i64]) -> Result<u64, DbError> {
    let tx = conn.unchecked_transaction()?;
    let mut removed = 0;
    {
        let mut statement = tx.prepare("DELETE FROM games WHERE id = ?1")?;
        for id in ids {
            removed += statement.execute([id])?;
        }
    }
    tx.commit()?;
    Ok(removed as u64)
}

/// Delete game `id` with the names that no other game uses. Returns when it was
/// added, or `None` when there is no such game.
pub fn take_game(conn: &Connection, id: i64) -> Result<Option<i64>, DbError> {
    let row: Option<(i64, [Option<i64>; 4])> = conn
        .query_row(
            "SELECT added_at, white_id, black_id, event_id, site_id FROM games WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    [row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?],
                ))
            },
        )
        .optional()?;
    let Some((added_at, [white, black, event, site])) = row else {
        return Ok(None);
    };
    conn.execute("DELETE FROM games WHERE id = ?1", [id])?;
    for player in [white, black] {
        conn.execute(
            "DELETE FROM players WHERE id = ?1
             AND NOT EXISTS (SELECT 1 FROM games WHERE white_id = ?1)
             AND NOT EXISTS (SELECT 1 FROM games WHERE black_id = ?1)",
            [player],
        )?;
    }
    for (table, column, name) in [("events", "event_id", event), ("sites", "site_id", site)] {
        conn.execute(
            &format!(
                "DELETE FROM {table} WHERE id = ?1
                 AND NOT EXISTS (SELECT 1 FROM games WHERE {column} = ?1)"
            ),
            [name],
        )?;
    }
    Ok(Some(added_at))
}

/// Delete games that have no moves at all.
///
/// The rows go in batches so the overview's progress strip can move on a
/// multi-million-game database instead of sitting at 0 %. `progress` receives
/// `(removed_so_far, total)`; `cancel` is checked between batches, and the
/// games removed so far are committed before returning.
pub fn remove_empty_games(
    conn: &Connection,
    progress: &mut dyn FnMut(u64, u64),
    cancel: &AtomicBool,
) -> Result<(u64, bool), DbError> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM games WHERE ply_count = 0",
        [],
        |row| row.get(0),
    )?;
    let total = total.max(0) as u64;
    progress(0, total);
    if total == 0 {
        return Ok((0, false));
    }

    // One transaction keeps the batch deletes atomic from the reader's point
    // of view; a cancel still commits the batches that already happened, the
    // same way a cancelled import keeps the games it stored.
    let tx = conn.unchecked_transaction()?;
    let mut removed = 0u64;
    let mut cancelled = false;
    while removed < total {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let batch = tx.execute(
            "DELETE FROM games WHERE id IN (
                 SELECT id FROM games WHERE ply_count = 0 LIMIT 5000
             )",
            [],
        )?;
        if batch == 0 {
            break;
        }
        removed += batch as u64;
        progress(removed, total);
    }
    tx.commit()?;
    Ok((removed, cancelled))
}

/// Write the games the filter matches as one PGN file.
///
/// The ids are collected first, so that the last games are found as fast as
/// the first ones. The texts are read in chunks: a whole-database export never
/// holds more than a few thousand at a time. Returns the number written.
pub fn export_pgn(
    conn: &Connection,
    filter: &GameFilter,
    sort: SortKey,
    direction: SortDir,
    target: &std::path::Path,
    progress: &mut dyn FnMut(u64),
    cancel: &AtomicBool,
) -> Result<u64, DbError> {
    use std::io::Write;

    const CHUNK: usize = 2_000;
    let failed = |source| DbError::Io {
        path: target.to_path_buf(),
        source,
    };
    let (where_sql, values) = prepare_where(conn, filter)?;
    let ids: Vec<i64> = conn
        .prepare(&format!(
            "SELECT g.id FROM games g
             JOIN players w ON w.id = g.white_id
             JOIN players b ON b.id = g.black_id
             {where_sql}
             ORDER BY {column} {dir}, g.id {dir}",
            column = sort_column(sort),
            dir = direction.sql()
        ))?
        .query_map(rusqlite::params_from_iter(values), |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut select = conn.prepare(&format!(
        "SELECT {STORED_COLUMNS} FROM {STORED_TABLES} WHERE g.id = ?1"
    ))?;
    let file = std::fs::File::create(target).map_err(failed)?;
    let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
    let mut written = 0u64;
    for chunk in ids.chunks(CHUNK) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let games: Vec<StoredGame> = chunk
            .iter()
            .map(|id| select.query_row([id], |row| StoredGame::from_row(row, 0)))
            .collect::<Result<_, _>>()?;
        for text in parallel::map(&games, StoredGame::text) {
            writer
                .write_all(&text?)
                .and_then(|()| writer.write_all(b"\n\n"))
                .map_err(failed)?;
            written += 1;
        }
        progress(written);
    }
    writer.flush().map_err(failed)?;
    progress(written);
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::model::{ImportOptions, PositionTarget};
    use crate::database::{import, store};
    use std::sync::atomic::AtomicBool;

    /// Build a database with three games and return its path in a temp dir.
    fn sample_db(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let db = dir.path().join("games.sbd");
        let pgn = dir.path().join("games.pgn");
        std::fs::write(
            &pgn,
            "[Event \"Alpha\"]\n[White \"Carlsen, Magnus\"]\n[Black \"Nepomniachtchi, Ian\"]\n[Date \"2021.12.03\"]\n[Result \"1/2-1/2\"]\n[WhiteElo \"2855\"]\n[BlackElo \"2782\"]\n[ECO \"C88\"]\n\n1. e4 e5 2. Nf3 Nc6 1/2-1/2\n\n\
             [Event \"Beta\"]\n[White \"Ding, Liren\"]\n[Black \"Carlsen, Magnus\"]\n[Date \"2023.04.30\"]\n[Result \"0-1\"]\n[WhiteElo \"2788\"]\n[BlackElo \"2853\"]\n[ECO \"D02\"]\n\n1. d4 d5 2. c4 e6 0-1\n\n\
             [Event \"Gamma\"]\n[White \"Caruana, Fabiano\"]\n[Black \"Ding, Liren\"]\n[Date \"2024.??.??\"]\n[Result \"1-0\"]\n\n1. e4 c5 2. Nf3 d6 1-0\n",
        )
        .unwrap();
        store::create(&db, "Test", "").unwrap();
        import::import_pgn(
            &db,
            &pgn,
            &ImportOptions::default(),
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        db
    }

    fn load(db: &std::path::Path) -> Connection {
        store::connection(db).unwrap()
    }

    /// What the housekeeping action would delete now.
    fn duplicate_pgns(conn: &Connection) -> Result<Vec<Vec<u8>>, DbError> {
        let ids = duplicate_ids(conn, &AtomicBool::new(false))?.unwrap();
        stored_pgns(conn, &ids)
    }

    /// Find the duplicates and delete them.
    fn remove_duplicates(conn: &Connection) -> Result<u64, DbError> {
        let ids = duplicate_ids(conn, &AtomicBool::new(false))?.unwrap();
        delete_games(conn, &ids)
    }

    #[test]
    fn only_games_with_the_same_moves_are_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("blitz.sbd");
        store::create(&db, "T", "").unwrap();
        let source = dir.path().join("games.pgn");
        // Same players, day, result and length throughout.
        let game = |tags: &str, moves: &str| {
            format!("[White \"A\"]\n[Black \"B\"]\n[Date \"2024.05.01\"]\n[Result \"1-0\"]\n{tags}\n{moves} 1-0\n\n")
        };
        let fen = "[SetUp \"1\"]\n[FEN \"4k3/4p3/8/8/8/8/4P3/4K3 w - - 0 1\"]\n";
        std::fs::write(
            &source,
            [
                game("[Round \"1\"]\n", "1. e4 e5 2. Bc4 Nc6 3. Qh5 Nf6 4. Qxf7#"),
                game("[Round \"2\"]\n", "1. d4 d5 2. c4 e6 3. Nc3 Nf6 4. Bg5"),
                game(
                    "",
                    "1.e4 {again} e5 2.Bc4 Nc6 (2... Nf6) 3.Qh5 $1 Nf6 4.Qxf7",
                ),
                game("", "1. e4 e5"),
                game(fen, "1. e4 e5"),
                game("", ""),
                game("", ""),
            ]
            .concat(),
        )
        .unwrap();
        import::import_pgn(
            &db,
            &source,
            &ImportOptions::default(),
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let conn = load(&db);
        assert_eq!(
            duplicate_ids(&conn, &AtomicBool::new(false)).unwrap(),
            Some(vec![3]),
            "only the annotated copy of game 1 repeats another game"
        );
        assert_eq!(duplicate_ids(&conn, &AtomicBool::new(true)).unwrap(), None);
    }

    #[test]
    fn the_stats_count_games_players_and_events() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        assert_eq!(
            stats(&conn).unwrap(),
            DbStats {
                games: 3,
                players: 4,
                events: 3
            }
        );
    }

    #[test]
    fn a_player_search_matches_either_colour_and_a_name_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        let all = GameFilter::default();
        let mut filter = all.clone();
        filter.player = "carlsen".to_string();
        assert_eq!(count(&conn, &filter).unwrap(), 2);
        filter.side = SideFilter::White;
        assert_eq!(count(&conn, &filter).unwrap(), 1);
        filter.side = SideFilter::Black;
        assert_eq!(count(&conn, &filter).unwrap(), 1);

        // "Magnus Carlsen" works even though the file writes "Carlsen, Magnus".
        let mut filter = all.clone();
        filter.player = "Magnus Carlsen".to_string();
        assert_eq!(count(&conn, &filter).unwrap(), 2);
    }

    #[test]
    fn player_suggestions_match_each_typed_token_in_any_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        assert_eq!(
            player_suggestions(&conn, "carl", 10).unwrap(),
            vec!["Carlsen, Magnus".to_string()]
        );
        assert_eq!(
            player_suggestions(&conn, "magnus carl", 10).unwrap(),
            vec!["Carlsen, Magnus".to_string()],
            "the tokens may be typed in either order and as fragments"
        );
        assert_eq!(
            player_suggestions(&conn, "ding", 10).unwrap(),
            vec!["Ding, Liren".to_string()]
        );
        assert!(player_suggestions(&conn, "   ", 10).unwrap().is_empty());
        assert!(player_suggestions(&conn, "carl", 0).unwrap().is_empty());
    }

    #[test]
    fn an_exact_player_filter_does_not_match_longer_names() {
        // Picking `NN` in the autocomplete must not also return `EveAnn`.
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        conn.execute("INSERT INTO players(name, norm) VALUES('NN', 'nn')", [])
            .unwrap();
        conn.execute(
            "INSERT INTO players(name, norm) VALUES('EveAnn', 'eveann')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO games(white_id, black_id, ply_count, flags, pgn, dedupe, added_at)
             VALUES(5, 1, 1, 0, X'00', randomblob(8), 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO games(white_id, black_id, ply_count, flags, pgn, dedupe, added_at)
             VALUES(6, 1, 1, 0, X'00', randomblob(8), 0)",
            [],
        )
        .unwrap();

        let fragment = GameFilter {
            player: "NN".to_string(),
            ..GameFilter::default()
        };
        assert_eq!(
            count(&conn, &fragment).unwrap(),
            2,
            "a typed fragment matches NN and EveAnn"
        );
        let exact = GameFilter {
            player_exact: true,
            ..fragment
        };
        assert_eq!(
            count(&conn, &exact).unwrap(),
            1,
            "the exact filter matches only the stored NN"
        );
    }
    #[test]
    fn an_exact_short_player_name_beats_alphabetical_noise() {
        // Regression: a database can contain a player literally named `NN`
        // (82k games in the real CCRL import). Hundreds of other names contain
        // `nn` and sort before it, so an alphabetical LIMIT 12 never offered
        // it in the Player autocomplete. Exact matches must come first.
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        for index in 0..20 {
            conn.execute(
                "INSERT INTO players(name, norm) VALUES(?1, ?2)",
                rusqlite::params![format!("Ann{index:02}"), format!("ann{index:02}")],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO players(name, norm) VALUES('NN', 'nn')", [])
            .unwrap();
        let names = player_suggestions(&conn, "NN", 5).unwrap();
        assert_eq!(names.first().map(String::as_str), Some("NN"));
        assert!(names.len() <= 5, "the popup limit still applies: {names:?}");
    }

    #[test]
    fn a_player_filter_couples_the_elo_range_to_that_player() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);

        // Carlsen is 2855 as White and 2853 as Black in the fixture.
        let carlsen = |elo_min, elo_max| GameFilter {
            player: "carlsen".to_string(),
            side: SideFilter::Either,
            elo_min: Some(elo_min),
            elo_max: Some(elo_max),
            ..GameFilter::default()
        };
        assert_eq!(count(&conn, &carlsen(2850, 2900)).unwrap(), 2);
        // His opponents were 2782 and 2788 — not in this window, and the
        // range is about *his* rating, not theirs.
        assert_eq!(count(&conn, &carlsen(2770, 2790)).unwrap(), 0);
        // Without a player name, both ratings must be inside the window; the
        // 2855–2782 and 2788–2853 games do not fit 2770–2790.
        let both = GameFilter {
            elo_min: Some(2770),
            elo_max: Some(2790),
            ..GameFilter::default()
        };
        assert_eq!(count(&conn, &both).unwrap(), 0);
        let both = GameFilter {
            elo_min: Some(2780),
            elo_max: Some(2860),
            ..GameFilter::default()
        };
        assert_eq!(count(&conn, &both).unwrap(), 2);
    }

    #[test]
    fn elo_event_result_and_year_filters_combine() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        let base = GameFilter::default();

        // With no player name, "both sides" means *both* ratings in the
        // window: 2855–2782 and 2788–2853 both fit 2780–2860.
        let mut filter = base.clone();
        filter.elo_min = Some(2780);
        filter.elo_max = Some(2860);
        assert_eq!(count(&conn, &filter).unwrap(), 2, "both ratings in range");

        // One side only: 2855 (White of game 1) and 2853 (Black of game 2).
        let mut filter = base.clone();
        filter.side = SideFilter::White;
        filter.elo_min = Some(2850);
        filter.elo_max = Some(2860);
        assert_eq!(count(&conn, &filter).unwrap(), 1);
        filter.side = SideFilter::Black;
        assert_eq!(count(&conn, &filter).unwrap(), 1);

        let mut filter = base.clone();
        filter.event = "beta".to_string();
        assert_eq!(count(&conn, &filter).unwrap(), 1);

        let mut filter = base.clone();
        filter.results = ResultMask {
            white: true,
            draw: false,
            black: false,
        };
        assert_eq!(count(&conn, &filter).unwrap(), 1);

        let mut filter = base.clone();
        filter.year_from = Some(2024);
        filter.year_to = Some(2024);
        assert_eq!(
            count(&conn, &filter).unwrap(),
            1,
            "the unknown month/day still matches its year"
        );
    }

    #[test]
    fn a_page_marks_that_more_rows_follow() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        let filter = GameFilter::default();
        let first = page(&conn, &filter, SortKey::Date, SortDir::Desc, 0, 2).unwrap();
        assert_eq!(first.rows.len(), 2);
        assert!(first.has_more);
        assert_eq!(first.rows[0].date_key, 20_240_101);
        let second = page(&conn, &filter, SortKey::Date, SortDir::Desc, 1, 2).unwrap();
        assert_eq!(second.rows.len(), 1);
        assert!(!second.has_more);
    }

    #[test]
    fn loading_a_game_returns_the_stored_text() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        let page = page(
            &conn,
            &GameFilter::default(),
            SortKey::Id,
            SortDir::Asc,
            0,
            10,
        )
        .unwrap();
        let text = load_game(&conn, page.rows[0].id).unwrap().unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("[White \"Carlsen, Magnus\"]"));
    }

    #[test]
    fn removing_duplicates_keeps_the_first_copy() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        // Insert a second copy of game one with different move text but the
        // same pairing, date, result and ply count.
        conn.execute(
            "INSERT INTO games(white_id, black_id, event_id, date_key, result,
                ply_count, flags, pgn, dedupe, added_at)
             SELECT white_id, black_id, event_id, date_key, result, ply_count, flags,
                    pgn, randomblob(8), added_at FROM games WHERE id = 1",
            [],
        )
        .unwrap();
        assert_eq!(remove_duplicates(&conn).unwrap(), 1);
        assert_eq!(stats(&conn).unwrap().games, 3);
    }

    #[test]
    fn duplicate_pgns_lists_what_remove_duplicates_will_delete() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        conn.execute(
            "INSERT INTO games(white_id, black_id, event_id, date_key, result,
                ply_count, flags, pgn, dedupe, added_at)
             SELECT white_id, black_id, event_id, date_key, result, ply_count, flags,
                    pgn, randomblob(8), added_at FROM games WHERE id = 1",
            [],
        )
        .unwrap();
        let texts = duplicate_pgns(&conn).unwrap();
        assert_eq!(texts.len(), 1);
        assert!(String::from_utf8(texts[0].clone())
            .unwrap()
            .contains("[White \"Carlsen, Magnus\"]"));
        assert_eq!(remove_duplicates(&conn).unwrap(), 1);
        assert!(duplicate_pgns(&conn).unwrap().is_empty());
    }

    #[test]
    fn empty_games_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        conn.execute(
            "INSERT INTO games(white_id, black_id, ply_count, flags, pgn, dedupe, added_at)
             VALUES(1, 1, 0, 0, X'00', randomblob(8), 0)",
            [],
        )
        .unwrap();
        assert_eq!(
            remove_empty_games(&conn, &mut |_, _| {}, &AtomicBool::new(false))
                .unwrap()
                .0,
            1
        );
    }

    #[test]
    fn empty_game_removal_reports_progress_and_honours_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        for _ in 0..2 {
            conn.execute(
                "INSERT INTO games(white_id, black_id, ply_count, flags, pgn, dedupe, added_at)
                 VALUES(1, 1, 0, 0, X'00', randomblob(8), 0)",
                [],
            )
            .unwrap();
        }
        let mut seen = Vec::new();
        let cancel = AtomicBool::new(true);
        let (removed, cancelled) =
            remove_empty_games(&conn, &mut |done, total| seen.push((done, total)), &cancel)
                .unwrap();
        assert_eq!(
            (removed, cancelled),
            (0, true),
            "a pre-set cancel removes nothing"
        );
        assert_eq!(
            seen.first().copied(),
            Some((0, 2)),
            "the total is reported before the first batch"
        );
        assert_eq!(stats(&conn).unwrap().games, 5);
    }

    #[test]
    fn the_position_filter_finds_every_game_with_the_position() {
        let dir = tempfile::tempdir().unwrap();
        let conn = load(&sample_db(&dir));
        let filter = |moves: &str| GameFilter {
            position: Some(PositionTarget::from(&pgn::parse_pgn(moves).unwrap())),
            ..GameFilter::default()
        };
        assert_eq!(count(&conn, &filter("*")).unwrap(), 3);
        assert_eq!(count(&conn, &filter("1. e4 *")).unwrap(), 2);
        assert_eq!(count(&conn, &filter("1. a4 *")).unwrap(), 0);
        // Together with another condition, and as a page.
        let ding = GameFilter {
            player: "ding".to_string(),
            ..filter("1. e4 *")
        };
        let rows = page(&conn, &ding, SortKey::Id, SortDir::Asc, 0, 10)
            .unwrap()
            .rows;
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), [3]);

        // The result of a search is not used for a changed database.
        assert_eq!(delete_games(&conn, &[1]).unwrap(), 1);
        assert_eq!(count(&conn, &filter("1. e4 *")).unwrap(), 1);
    }

    #[test]
    fn games_without_a_year_are_not_old_games() {
        let dir = tempfile::tempdir().unwrap();
        let conn = load(&sample_db(&dir));
        conn.execute("UPDATE games SET date_key = 0 WHERE id = 1", [])
            .unwrap();
        let until = GameFilter {
            year_to: Some(2023),
            ..GameFilter::default()
        };
        assert_eq!(count(&conn, &until).unwrap(), 1);
    }

    #[test]
    fn exporting_writes_every_matching_game() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        let conn = load(&db);
        let target = dir.path().join("out.pgn");
        let written = export_pgn(
            &conn,
            &GameFilter::default(),
            SortKey::Id,
            SortDir::Asc,
            &target,
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(written, 3);
        let text = std::fs::read_to_string(&target).unwrap();
        assert_eq!(text.matches("[Event ").count(), 3);
    }

    #[test]
    fn games_are_found_by_opening_length_annotator_and_material() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        for text in [
            "[White \"X\"]\n[Annotator \"Müller, K\"]\n\n1. e4 {!} e5 2. Nf3 Nc6 3. Bb5 *\n",
            "[White \"Y\"]\n[SetUp \"1\"]\n[FEN \"4k3/8/8/8/8/8/r3P3/R3K3 w - - 0 1\"]\n\n\
             1. Kf1 Rxa1+ 2. Kg2 Kd7 *\n",
        ] {
            import::save_game(&db, None, text).unwrap();
        }
        let conn = load(&db);
        let ids = |filter: GameFilter| -> Vec<i64> {
            let page = page(&conn, &filter, SortKey::Id, SortDir::Asc, 0, 100).unwrap();
            assert_eq!(count(&conn, &filter).unwrap(), page.rows.len() as u64);
            page.rows.iter().map(|row| row.id).collect()
        };
        let eco = |text: &str| GameFilter {
            eco: crate::database::parse_eco_range(text),
            ..GameFilter::default()
        };
        // Game 3 has no ECO tag, only the moves of B50.
        assert_eq!(ids(eco("B")), [3]);
        assert_eq!(ids(eco("C60-C99")), [1, 4]);
        assert_eq!(ids(eco("D02")), [2]);
        let moves = |min: Option<u32>, max: Option<u32>| GameFilter {
            moves_min: min,
            moves_max: max,
            ..GameFilter::default()
        };
        assert_eq!(ids(moves(Some(3), None)), [4]);
        assert_eq!(ids(moves(Some(2), Some(2))), [1, 2, 3, 5]);
        let annotator = GameFilter {
            annotator: "müller".to_string(),
            ..GameFilter::default()
        };
        assert_eq!(ids(annotator), [4]);
        let material = |text: &str| GameFilter {
            material: crate::database::Material::parse(text),
            ..GameFilter::default()
        };
        assert_eq!(ids(material("KP-KR")), [5]);
        assert_eq!(
            ids(material("RP-R")),
            Vec::<i64>::new(),
            "only in an exchange"
        );
        let both = GameFilter {
            position: Some(PositionTarget::from(
                &crate::chess::GameState::from_fen("4k3/8/8/8/8/8/r3P3/R3K3 w - - 0 1").unwrap(),
            )),
            ..material("R-P")
        };
        assert_eq!(ids(both), [5]);
    }

    #[test]
    fn the_explorer_counts_the_moves_of_a_position() {
        let dir = tempfile::tempdir().unwrap();
        let db = sample_db(&dir);
        // The same position by another way, and a game that ends in it.
        for text in [
            "[Result \"0-1\"]\n[Date \"2020.01.01\"]\n\n1. Nf3 e5 2. e4 Nf6 0-1\n",
            "[Result \"*\"]\n\n1. e4 e5 2. Nf3 *\n",
        ] {
            import::save_game(&db, None, text).unwrap();
        }
        let conn = load(&db);
        let look = |moves: &str, filter: &GameFilter| {
            let target = PositionTarget::from(&crate::chess::pgn::parse_pgn(moves).unwrap());
            explore(&conn, filter, &target, &AtomicBool::new(false))
                .unwrap()
                .unwrap()
        };
        let all = GameFilter::default();
        let found = look("1. e4 e5 2. Nf3 *", &all);
        assert_eq!(found.total.games, 3);
        assert_eq!(found.total.white_score(), Some(25.0));
        let moves: Vec<(&str, u64)> = found
            .moves
            .iter()
            .map(|m| (m.san.as_str(), m.count.games))
            .collect();
        assert_eq!(moves, [("Nc6", 1), ("Nf6", 1)]);
        assert_eq!(found.moves[0].count.average_elo(), Some(2_782));
        assert_eq!(found.moves[1].count.last_year, 2_020);

        let start = look("*", &all);
        assert_eq!((start.total.games, start.moves[0].san.as_str()), (5, "e4"));
        assert_eq!(start.moves[0].count.games, 3);
        let carlsen = GameFilter {
            player: "carlsen".to_string(),
            ..GameFilter::default()
        };
        assert_eq!(look("*", &carlsen).total.games, 2);

        let target = PositionTarget::from(&crate::chess::GameState::new());
        let stopped = explore(&conn, &all, &target, &AtomicBool::new(true)).unwrap();
        assert_eq!(stopped, None);
    }
}
