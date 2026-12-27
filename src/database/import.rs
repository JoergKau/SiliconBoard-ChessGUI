//! PGN import: source file → `.sbd` rows.
//!
//! One thread splits the source into games, [`parallel::workers`] threads read
//! and encode them, and the calling thread writes the rows in the order of the
//! source. How a game is stored is described in [`codec`]; what the short
//! form cannot hold is kept as text. The one change to a text is encoding
//! repair: bytes that are not valid UTF-8 (legacy Windows-1252 annotations
//! such as `½-½`) are transcoded, so the stored game opens in a strict UTF-8
//! reader instead of being rejected.
//!
//! A game with an illegal move is stored too and reported when the user opens
//! it; the *Skip games with illegal moves* option turns the opposite behaviour
//! on for hand-kept files.
//!
//! Everything here runs inside a blocking task, one connection per job, and
//! posts progress through the closure the caller passes in. Cancelling is
//! cooperative: the games written up to that point are kept.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, PoisonError};
use std::time::Instant;

use rusqlite::Connection;

use crate::chess::pgn::{self, MovetextScan, PgnResult};

use super::codec::{self, EncodedGame, Encoding, GameColumns};
use super::dedupe::{fingerprint, FingerprintFields};
use super::model::{DbGame, ImportOptions, ImportSummary, JobProgress};
use super::pgn_stream::PgnStream;
use super::store::{self, DbError};
use super::{parallel, query, upgrade};

/// Games handed from thread to thread at once. Progress is reported and the
/// cancel flag checked after each batch.
const BATCH: usize = 256;
/// Batches per transaction. A crash loses at most one transaction.
const BATCHES_PER_COMMIT: usize = 40;
/// How many skip reasons the summary keeps for the dialog.
const MAX_REASONS: usize = 5;
/// Average size of a game in a PGN file, to judge how large an import is.
const TYPICAL_PGN_BYTES: u64 = 800;

/// Import a PGN file into an existing database.
///
/// The database must already exist ([`store::create`]); this writes game rows
/// into it, so the same function serves "new database from PGN", "add games"
/// and "re-import from source".
pub fn import_pgn(
    db_path: &Path,
    source: &Path,
    options: &ImportOptions,
    progress: &mut dyn FnMut(JobProgress),
    cancel: &AtomicBool,
) -> Result<ImportSummary, DbError> {
    let unreadable = |source_err| DbError::Io {
        path: source.to_path_buf(),
        source: source_err,
    };
    let total_bytes = std::fs::metadata(source)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let file = File::open(source).map_err(unreadable)?;
    let size = SourceSize {
        games: total_bytes / TYPICAL_PGN_BYTES,
        total_games: None,
        total_bytes,
    };
    run(db_path, options, size, progress, cancel, |feed| {
        let mut stream = PgnStream::new(BufReader::with_capacity(1 << 20, file));
        while let Some(game) = stream.next() {
            let text = game.map_err(unreadable)?;
            if !feed.push(Ok(text), stream.bytes_read()) {
                break;
            }
        }
        Ok(())
    })
}

/// Scid `.si4`/`.si5` import, behind the `scid` Cargo feature.
#[cfg(feature = "scid")]
pub fn import_scid(
    db_path: &Path,
    source: &Path,
    options: &ImportOptions,
    progress: &mut dyn FnMut(JobProgress),
    cancel: &AtomicBool,
) -> Result<ImportSummary, DbError> {
    use super::scid;

    let format = scid::detect(source).ok_or_else(|| DbError::NotADatabase {
        path: source.to_path_buf(),
    })?;
    let total_games = scid::game_count(source, format)? as u64;
    let size = SourceSize {
        games: total_games,
        total_games: Some(total_games),
        total_bytes: std::fs::metadata(source)
            .map(|meta| meta.len())
            .unwrap_or(0),
    };
    run(db_path, options, size, progress, cancel, |feed| {
        scid::for_each_game(source, format, |game| feed.push(game, 0))
    })
}

/// What is known about a source before it is read.
struct SourceSize {
    /// Games in it, roughly.
    games: u64,
    /// Games in it, when the format says so.
    total_games: Option<u64>,
    /// Its size.
    total_bytes: u64,
}

/// Games on their way from the source to the workers, or from there to the
/// database. `Err` holds the reason why a game cannot be stored.
struct Batch<T> {
    /// Position in the source, counted in batches.
    index: usize,
    games: Vec<Result<T, String>>,
    /// Source bytes read so far.
    bytes: u64,
}

/// Collects the games of the source into batches for the workers.
struct Feed {
    workers: mpsc::SyncSender<Batch<String>>,
    batch: Batch<String>,
}

impl Feed {
    /// Hand over the next game, or why it cannot be read. `false` means that
    /// the import has ended and no more games are wanted.
    fn push(&mut self, game: Result<String, String>, bytes: u64) -> bool {
        self.batch.games.push(game);
        self.batch.bytes = bytes;
        self.batch.games.len() < BATCH || self.flush()
    }

    /// Send what has been collected.
    fn flush(&mut self) -> bool {
        let next = Batch {
            index: self.batch.index + 1,
            games: Vec::with_capacity(BATCH),
            bytes: self.batch.bytes,
        };
        self.workers
            .send(std::mem::replace(&mut self.batch, next))
            .is_ok()
    }
}

/// Import the games `read` hands over.
fn run(
    db_path: &Path,
    options: &ImportOptions,
    size: SourceSize,
    progress: &mut dyn FnMut(JobProgress),
    cancel: &AtomicBool,
    read: impl FnOnce(&mut Feed) -> Result<(), DbError> + Send,
) -> Result<ImportSummary, DbError> {
    let started = Instant::now();
    let mut conn = store::connection(db_path)?;
    // Games in the new form must not get into a file that an older build
    // still opens.
    upgrade::run(&mut conn, progress)?;
    // A bulk import is one long write: fsync per commit only costs time and
    // the source file can always be imported again. WAL stays on, so a crash
    // of the app leaves the database readable up to the last commit.
    conn.execute_batch("PRAGMA synchronous = OFF; PRAGMA temp_store = FILE;")?;
    // Duplicates *inside* the source file are kept; only games that were
    // already in the database before this import are skipped. The housekeeping
    // action can then show and remove the source's own duplicates.
    let known = known_fingerprints(&conn)?;
    if size.games >= known.len() as u64 {
        store::drop_indexes(&conn)?;
    }

    let threads = parallel::workers();
    let (to_workers, from_reader) = mpsc::sync_channel::<Batch<String>>(threads * 2);
    let (to_writer, from_workers) = mpsc::sync_channel::<Batch<PreparedGame>>(threads * 2);
    let from_reader = Mutex::new(from_reader);
    let outcome = std::thread::scope(|scope| {
        // Moved in here, so that the threads notice when the writer stops.
        let (from_reader, from_workers) = (std::sync::Arc::new(from_reader), from_workers);
        let reader = scope.spawn(move || {
            let mut feed = Feed {
                workers: to_workers,
                batch: Batch {
                    index: 0,
                    games: Vec::with_capacity(BATCH),
                    bytes: 0,
                },
            };
            let outcome = read(&mut feed);
            feed.flush();
            outcome
        });
        for _ in 0..threads {
            let (from_reader, to_writer) = (from_reader.clone(), to_writer.clone());
            scope.spawn(move || loop {
                let batch = from_reader
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .recv();
                let Ok(batch) = batch else { break };
                let prepared = Batch {
                    index: batch.index,
                    games: batch
                        .games
                        .into_iter()
                        .map(|game| game.and_then(|text| prepare_game(&text, options)))
                        .collect(),
                    bytes: batch.bytes,
                };
                if to_writer.send(prepared).is_err() {
                    break;
                }
            });
        }
        drop((from_reader, to_writer));
        let summary = write_batches(&mut conn, from_workers, &known, &size, progress, cancel)?;
        match reader.join() {
            Ok(read) => read.map(|()| summary),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    });

    // Also after an error: the games that were written stay.
    store::create_indexes(&conn)?;
    let mut summary = outcome?;
    store::set_info(&conn, "last_import_at", &store::unix_now().to_string())?;
    conn.execute_batch("PRAGMA optimize;")?;
    summary.elapsed = started.elapsed();
    log::info!(
        "database import: {} imported, {} duplicates, {} skipped in {:.1}s",
        summary.imported,
        summary.duplicates,
        summary.skipped,
        summary.elapsed.as_secs_f64()
    );
    Ok(summary)
}

/// Write the batches in the order of the source until they end or the user
/// cancels.
fn write_batches(
    conn: &mut Connection,
    batches: mpsc::Receiver<Batch<PreparedGame>>,
    known: &[[u8; 8]],
    size: &SourceSize,
    progress: &mut dyn FnMut(JobProgress),
    cancel: &AtomicBool,
) -> Result<ImportSummary, DbError> {
    let mut summary = ImportSummary::default();
    let mut cache = NameCache::default();
    let mut early: BTreeMap<usize, Batch<PreparedGame>> = BTreeMap::new();
    let mut written = 0usize;
    let mut tx = conn.transaction()?;
    'batches: for batch in batches {
        early.insert(batch.index, batch);
        while let Some(batch) = early.remove(&written) {
            if cancel.load(Ordering::Relaxed) {
                summary.cancelled = true;
                break 'batches;
            }
            for game in batch.games {
                match game {
                    Ok(game) if known.binary_search(&game.fingerprint).is_ok() => {
                        summary.duplicates += 1;
                    }
                    Ok(game) => {
                        store_game(&tx, &mut cache, game, None)?;
                        summary.imported += 1;
                    }
                    Err(reason) => {
                        summary.skipped += 1;
                        if summary.reasons.len() < MAX_REASONS {
                            summary.reasons.push(reason);
                        }
                    }
                }
            }
            written += 1;
            progress(JobProgress {
                games: summary.imported + summary.duplicates + summary.skipped,
                total_games: size.total_games,
                bytes: batch.bytes,
                total_bytes: size.total_bytes,
            });
            if written.is_multiple_of(BATCHES_PER_COMMIT) {
                tx.commit()?;
                tx = conn.transaction()?;
            }
        }
    }
    tx.commit()?;
    Ok(summary)
}

/// The fingerprints of all games in the database, sorted.
fn known_fingerprints(conn: &Connection) -> Result<Vec<[u8; 8]>, DbError> {
    let mut statement = conn.prepare("SELECT dedupe FROM games")?;
    let mut known: Vec<[u8; 8]> = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    known.sort_unstable();
    Ok(known)
}

/// Ids of the names that already have a row, so a big import does not resolve
/// the same player or event through SQL again and again.
#[derive(Default)]
pub(super) struct NameCache {
    /// Search form → row and the spelling stored there.
    players: HashMap<String, (i64, String)>,
    events: HashMap<String, i64>,
    sites: HashMap<String, i64>,
}

/// What the PGN text of a game says about it.
pub(super) struct GameDescription {
    /// The tag pairs in their order.
    pub(super) tags: Vec<(String, String)>,
    /// The text after them.
    pub(super) movetext: String,
    /// What that text contains.
    pub(super) scan: MovetextScan,
    /// What the game's fingerprint is made of.
    pub(super) fields: FingerprintFields,
}

impl GameDescription {
    /// The value of a tag, unless it is missing, empty or `?`.
    pub(super) fn tag(&self, name: &str) -> Option<&str> {
        known_tag(&self.tags, name)
    }

    /// The ECO code of the game: the one it states, or that of its moves.
    pub(super) fn eco(&self, encoding: &Encoding) -> Option<String> {
        self.tag("ECO")
            .filter(|eco| eco.len() == 3)
            .or(encoding.eco)
            .map(str::to_string)
    }
}

/// The value of a tag, unless it is missing, empty or `?`.
fn known_tag<'a>(tags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    tags.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty() && *value != "?")
}

/// Read the tags and scan the moves of one game.
pub(super) fn describe_game(text: &str) -> GameDescription {
    let (tags, movetext) = pgn::scan_game_text(text);
    let scan = pgn::scan_movetext(&movetext);
    let tag = |name: &str| known_tag(&tags, name);
    let moves = &scan.tokens;
    let fields = FingerprintFields {
        white_norm: normalize_player(tag("White").unwrap_or("?")),
        black_norm: normalize_player(tag("Black").unwrap_or("?")),
        date_key: tag("Date").map_or(0, parse_date_key),
        result: tag("Result")
            .and_then(PgnResult::parse)
            .or_else(|| pgn::result_from_movetext(&movetext))
            .map_or(3, result_code),
        ply_count: moves.len() as i64,
        first_moves: moves.iter().take(8).cloned().collect(),
        last_moves: moves[moves.len().saturating_sub(8)..].to_vec(),
    };
    GameDescription {
        tags,
        movetext,
        scan,
        fields,
    }
}

/// A game that only needs its row.
struct PreparedGame {
    /// The columns, with the names as this game spells them.
    columns: GameColumns,
    white_norm: String,
    black_norm: String,
    annotator: Option<String>,
    flags: i64,
    fingerprint: [u8; 8],
    game: EncodedGame,
}

/// Read and encode one game, or say why it is not stored.
fn prepare_game(text: &str, options: &ImportOptions) -> Result<PreparedGame, String> {
    let game = describe_game(text);
    if game.fields.ply_count == 0 && game.tags.is_empty() {
        // A blank block between games is not a game. A header-only game *is*
        // stored with zero plies, so the overview's Remove Empty Games can
        // find and delete it (the importer used to drop it silently).
        return Err("empty".to_string());
    }
    let encoding = codec::encode(text, &game.tags, &game.movetext, &game.scan);
    if !encoding.legal && options.validate_moves {
        return Err(match pgn::parse_pgn_with_report(text) {
            Ok(_) => "a move cannot be read".to_string(),
            Err(err) => err.to_string(),
        });
    }
    let text_tag = |name: &str| game.tag(name).map(str::to_string);
    let columns = GameColumns {
        white: text_tag("White").unwrap_or_else(|| "?".to_string()),
        black: text_tag("Black").unwrap_or_else(|| "?".to_string()),
        event: text_tag("Event"),
        site: text_tag("Site"),
        round: text_tag("Round"),
        date_key: game.fields.date_key,
        result: game.fields.result,
        white_elo: game.tag("WhiteElo").and_then(parse_elo),
        black_elo: game.tag("BlackElo").and_then(parse_elo),
        white_title: text_tag("WhiteTitle"),
        black_title: text_tag("BlackTitle"),
        eco: game.eco(&encoding),
        ply_count: game.fields.ply_count,
        start_fen: text_tag("FEN"),
        termination: text_tag("Termination"),
        time_control: text_tag("TimeControl"),
    };
    Ok(PreparedGame {
        flags: flags(&game.scan, columns.start_fen.is_some()),
        annotator: text_tag("Annotator"),
        fingerprint: fingerprint(&game.fields),
        white_norm: game.fields.white_norm,
        black_norm: game.fields.black_norm,
        columns,
        game: encoding.game,
    })
}

/// Store one game. `place` is the id and the time of the game it stands in for,
/// whose row is gone already. Returns the id.
fn store_game(
    conn: &Connection,
    cache: &mut NameCache,
    game: PreparedGame,
    place: Option<(i64, i64)>,
) -> Result<i64, DbError> {
    let mut columns = game.columns;
    let (white_id, white) = intern_player(conn, cache, &columns.white, &game.white_norm)?;
    // The blob refers to the spelling that is in the database.
    columns.white = white;
    let (black_id, black) = intern_player(conn, cache, &columns.black, &game.black_norm)?;
    columns.black = black;
    let event_id = columns
        .event
        .as_deref()
        .map(|name| intern(conn, &mut cache.events, "events", name))
        .transpose()?;
    let site_id = columns
        .site
        .as_deref()
        .map(|name| intern(conn, &mut cache.sites, "sites", name))
        .transpose()?;
    let blob = game.game.blob(&columns);
    // `NULL` as id gives a new row.
    let mut insert = conn.prepare_cached(
        "INSERT INTO games(
            id, white_id, black_id, event_id, site_id, round, date_key, result,
            white_elo, black_elo, white_title, black_title, eco, ply_count,
            start_fen, termination, time_control, annotator, flags, pgn, dedupe, added_at
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                  ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
    )?;
    insert.execute(rusqlite::params![
        place.map(|(id, _)| id),
        white_id,
        black_id,
        event_id,
        site_id,
        columns.round,
        columns.date_key,
        columns.result,
        columns.white_elo,
        columns.black_elo,
        columns.white_title,
        columns.black_title,
        columns.eco,
        columns.ply_count,
        columns.start_fen,
        columns.termination,
        columns.time_control,
        game.annotator,
        game.flags,
        blob,
        &game.fingerprint[..],
        place.map_or_else(store::unix_now, |(_, added_at)| added_at),
    ])?;
    Ok(conn.last_insert_rowid())
}

/// Store the game in `text`: in place of `replace`, or as a new one. Returns
/// what is in the database now.
///
/// A game that is not there as it was read, because it was deleted or changed
/// in the meantime, is not replaced: the new one is added.
pub fn save_game(db_path: &Path, replace: Option<&DbGame>, text: &str) -> Result<DbGame, DbError> {
    let game = prepare_game(text, &ImportOptions::default()).map_err(DbError::NotStored)?;
    let mut conn = store::connection(db_path)?;
    upgrade::run(&mut conn, &mut |_| {})?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut place = None;
    if let Some(old) = replace {
        if query::load_game(&tx, old.id)?.is_some_and(|text| text == old.text.as_bytes()) {
            place = query::take_game(&tx, old.id)?.map(|added_at| (old.id, added_at));
        }
    }
    let id = store_game(&tx, &mut NameCache::default(), game, place)?;
    let stored = query::load_game(&tx, id)?.unwrap_or_default();
    tx.commit()?;
    Ok(DbGame {
        id,
        text: String::from_utf8_lossy(&stored).into_owned(),
    })
}

/// Delete one game. `false` when it was not there.
pub fn delete_game(db_path: &Path, id: i64) -> Result<bool, DbError> {
    let mut conn = store::connection(db_path)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let removed = query::take_game(&tx, id)?.is_some();
    tx.commit()?;
    Ok(removed)
}

/// The row of a player and the name stored there, which is the first spelling
/// that was imported. A new player gets a row.
pub(super) fn intern_player(
    conn: &Connection,
    cache: &mut NameCache,
    name: &str,
    norm: &str,
) -> Result<(i64, String), DbError> {
    if let Some(player) = cache.players.get(norm) {
        return Ok(player.clone());
    }
    conn.prepare_cached(
        "INSERT INTO players(name, norm) VALUES(?1, ?2) ON CONFLICT(norm) DO NOTHING",
    )?
    .execute([name, norm])?;
    let player: (i64, String) = conn
        .prepare_cached("SELECT id, name FROM players WHERE norm = ?1")?
        .query_row([norm], |row| Ok((row.get(0)?, row.get(1)?)))?;
    cache.players.insert(norm.to_string(), player.clone());
    Ok(player)
}

/// The row of an event or a site in `table`. A new name gets a row.
fn intern(
    conn: &Connection,
    cache: &mut HashMap<String, i64>,
    table: &str,
    name: &str,
) -> Result<i64, DbError> {
    if let Some(id) = cache.get(name) {
        return Ok(*id);
    }
    conn.prepare_cached(&format!(
        "INSERT INTO {table}(name) VALUES(?1) ON CONFLICT(name) DO NOTHING"
    ))?
    .execute([name])?;
    let id = conn
        .prepare_cached(&format!("SELECT id FROM {table} WHERE name = ?1"))?
        .query_row([name], |row| row.get(0))?;
    cache.insert(name.to_string(), id);
    Ok(id)
}

/// Bit set stored in `games.flags`.
fn flags(scan: &MovetextScan, from_fen: bool) -> i64 {
    let mut flags = 0;
    if scan.variations > 0 {
        flags |= 2;
    }
    if scan.comments {
        flags |= 4;
    }
    if scan.nags {
        flags |= 8;
    }
    if from_fen {
        flags |= 16;
    }
    flags
}

/// `games.result` code from a PGN result.
fn result_code(result: PgnResult) -> i64 {
    match result {
        PgnResult::WhiteWin => 0,
        PgnResult::BlackWin => 1,
        PgnResult::Draw => 2,
    }
}

/// `YYYY.MM.DD` → `yyyymmdd`, unknown month/day as `01`, unknown year as `0`.
///
/// Filling the unknown parts with `01` keeps a year search inclusive: a game
/// dated `2024.??.??` matches `2024` instead of falling outside the range.
pub fn parse_date_key(text: &str) -> i64 {
    let mut parts = text.trim().split('.');
    let year = parts
        .next()
        .and_then(|part| part.parse::<i64>().ok())
        .filter(|year| (1000..=9999).contains(year));
    let Some(year) = year else {
        return 0;
    };
    let month = parts
        .next()
        .and_then(|part| part.parse::<i32>().ok())
        .filter(|month| (1..=12).contains(month))
        .unwrap_or(1);
    let day = parts
        .next()
        .and_then(|part| part.parse::<i32>().ok())
        .filter(|day| (1..=31).contains(day))
        .unwrap_or(1);
    year * 10_000 + i64::from(month) * 100 + i64::from(day)
}

/// Parse a PGN rating; `?`, `-` and anything non-numeric is "unrated".
pub fn parse_elo(text: &str) -> Option<i64> {
    let text = text.trim();
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() || digits.len() > 5 {
        return None;
    }
    digits.parse::<i64>().ok().filter(|elo| *elo > 0)
}

/// Fold a player name into the searchable form stored in `players.norm`.
///
/// Lowercase, Latin diacritics folded to ASCII, everything that is not a
/// letter or digit turned into a space, and the remaining tokens sorted — so
/// `Carlsen, Magnus`, `Magnus Carlsen` and `CARLSEN M.` all contain
/// `carlsen` and `magnus`. Letters of other scripts are kept: a name in
/// Cyrillic or Chinese must not become empty, or all such players are one.
///
/// The result is stored in every database and part of the fingerprint. A
/// change here needs a new schema version and a step in [`upgrade`].
pub fn normalize_player(name: &str) -> String {
    let mut folded = String::with_capacity(name.len());
    for ch in name.chars().flat_map(char::to_lowercase) {
        match ch {
            'a'..='z' | '0'..='9' => folded.push(ch),
            // Accents written as characters of their own.
            '\u{300}'..='\u{36f}' => {}
            _ => match fold_letter(ch) {
                Some(ascii) => folded.push_str(ascii),
                None if ch.is_alphanumeric() => folded.push(ch),
                None => folded.push(' '),
            },
        }
    }
    let mut tokens: Vec<&str> = folded.split_whitespace().collect();
    tokens.sort_unstable();
    tokens.join(" ")
}

/// The plain form of a lowercase letter with a diacritic.
fn fold_letter(ch: char) -> Option<&'static str> {
    Some(match ch {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' | 'ǎ' | 'ạ' | 'ả' | 'ấ' | 'ầ' | 'ẩ'
        | 'ẫ' | 'ậ' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ẹ' | 'ẻ' | 'ẽ' | 'ế' | 'ề' | 'ể'
        | 'ễ' | 'ệ' | 'ə' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'ǧ' => "g",
        'ĥ' | 'ħ' => "h",
        'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ǐ' | 'ị' | 'ỉ' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ơ' | 'ǒ' | 'ọ' | 'ỏ' | 'ố' | 'ồ'
        | 'ổ' | 'ỗ' | 'ộ' | 'ớ' | 'ờ' | 'ở' | 'ỡ' | 'ợ' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' | 'ß' => "s",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'þ' => "th",
        'ú' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ư' | 'ǔ' | 'ụ' | 'ủ' | 'ứ'
        | 'ừ' | 'ử' | 'ữ' | 'ự' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' | 'ỳ' | 'ỵ' | 'ỷ' | 'ỹ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        // Also written without the dots or the breve.
        'ё' => "е",
        'й' => "и",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::model::ImportOptions;

    #[test]
    fn dates_fill_unknown_parts_so_a_year_search_matches() {
        assert_eq!(parse_date_key("2024.05.12"), 20_240_512);
        assert_eq!(parse_date_key("2024.??.??"), 20_240_101);
        assert_eq!(parse_date_key("????.??.??"), 0);
        assert_eq!(parse_date_key(""), 0);
    }

    #[test]
    fn ratings_are_optional_and_ignore_junk() {
        assert_eq!(parse_elo("2750"), Some(2750));
        assert_eq!(parse_elo("?"), None);
        assert_eq!(parse_elo(""), None);
        assert_eq!(parse_elo("-"), None);
        assert_eq!(parse_elo("123456"), None);
    }

    #[test]
    fn player_names_fold_and_sort() {
        assert_eq!(normalize_player("Carlsen, Magnus"), "carlsen magnus");
        assert_eq!(normalize_player("Magnus CARLSEN"), "carlsen magnus");
        assert_eq!(normalize_player("Polgár, Judit"), "judit polgar");
        assert_eq!(
            normalize_player("Nepomniachtchi, Ian"),
            "ian nepomniachtchi"
        );
        assert_eq!(normalize_player(""), "");
        assert_eq!(normalize_player("?"), "");
    }

    #[test]
    fn player_names_in_any_script_keep_their_letters() {
        assert_eq!(normalize_player("Šarić, Ivan"), "ivan saric");
        assert_eq!(normalize_player("ÉMILE"), normalize_player("Emile"));
        assert_eq!(normalize_player("Vachier-Lagrave, M"), "lagrave m vachier");
        assert_eq!(normalize_player("Erdoğan, İlker"), "erdogan ilker");
        assert_eq!(normalize_player("Du\u{308}rer"), "durer");
        assert_eq!(normalize_player("Иванов, Иван"), "иван иванов");
        assert_eq!(normalize_player("丁立人"), "丁立人");
        assert_ne!(
            normalize_player("Иванов, Иван"),
            normalize_player("Петров, Пётр")
        );
    }

    /// Import `text` into a new database in `dir`.
    fn imported(dir: &tempfile::TempDir, text: &str) -> (std::path::PathBuf, ImportSummary) {
        let db = dir.path().join("test.sbd");
        let source = dir.path().join("games.pgn");
        std::fs::write(&source, text).unwrap();
        if !db.exists() {
            store::create(&db, "T", "").unwrap();
        }
        let summary = import_pgn(
            &db,
            &source,
            &ImportOptions::default(),
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        (db, summary)
    }

    #[test]
    fn a_game_is_stored_with_its_metadata_and_a_repeat_is_a_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let text = "[Event \"World Championship\"]\n[Site \"Reykjavik\"]\n[Date \"1972.07.11\"]\n[White \"Spassky, Boris V\"]\n[Black \"Fischer, Robert James\"]\n[Result \"0-1\"]\n[WhiteElo \"2660\"]\n[BlackElo \"2785\"]\n[ECO \"D59\"]\n\n1. d4 Nf6 2. c4 e6 0-1\n";
        let (db, first) = imported(&dir, text);
        assert_eq!((first.imported, first.duplicates), (1, 0));
        let (_, second) = imported(&dir, text);
        assert_eq!((second.imported, second.duplicates), (0, 1));
        assert_eq!(crate::database::load_game(&db, 1).unwrap(), text);
        let conn = store::connection(&db).unwrap();

        let (white, black, date, result, eco): (String, String, i64, i64, String) = conn
            .query_row(
                "SELECT w.name, b.name, g.date_key, g.result, g.eco
                 FROM games g JOIN players w ON w.id = g.white_id
                 JOIN players b ON b.id = g.black_id",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(white, "Spassky, Boris V");
        assert_eq!(black, "Fischer, Robert James");
        assert_eq!(date, 19_720_711);
        assert_eq!(result, 1);
        assert_eq!(eco, "D59");
    }

    #[test]
    fn a_header_only_game_is_stored_so_it_can_be_removed_later() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sbd");
        let pgn = dir.path().join("games.pgn");
        std::fs::write(
            &pgn,
            "[Event \"Empty\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"*\"]\n\n\
             [Event \"Real\"]\n[White \"C\"]\n[Black \"D\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n",
        )
        .unwrap();
        super::super::store::create(&db, "T", "").unwrap();
        let cancel = AtomicBool::new(false);
        let summary =
            import_pgn(&db, &pgn, &ImportOptions::default(), &mut |_| {}, &cancel).unwrap();
        assert_eq!(summary.imported, 2, "the header-only game is stored too");
        let conn = super::super::store::connection(&db).unwrap();
        assert_eq!(
            super::super::query::remove_empty_games(&conn, &mut |_, _| {}, &AtomicBool::new(false))
                .unwrap()
                .0,
            1
        );
        assert_eq!(super::super::stats(&db).unwrap().games, 1);
    }

    #[test]
    fn wrapped_comment_annotations_do_not_affect_empty_game_cleanup() {
        // Regression for BUG-8-10 through the database path: the comment
        // continues on a line starting with `[%eval …]`. It must stay one
        // game, keep its move count, and leave only the header-only game for
        // Remove Empty Games to delete.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sbd");
        let pgn = dir.path().join("games.pgn");
        std::fs::write(
            &pgn,
            "[Event \"One\"]\n[White \"A\"]\n[Black \"B\"]\n[Result \"1-0\"]\n\n\
             1. e4 {+0.20/30\n[%eval #5,37] 11s} e5 2. Nf3 Nc6 1-0\n\n\
             [Event \"Empty\"]\n[White \"C\"]\n[Black \"D\"]\n[Result \"*\"]\n\n",
        )
        .unwrap();
        super::super::store::create(&db, "T", "").unwrap();
        let cancel = AtomicBool::new(false);
        let summary =
            import_pgn(&db, &pgn, &ImportOptions::default(), &mut |_| {}, &cancel).unwrap();
        assert_eq!(
            summary.imported, 2,
            "one real game and one header-only game"
        );
        assert_eq!(
            summary.skipped, 0,
            "the comment continuation must not become a phantom game"
        );
        let conn = super::super::store::connection(&db).unwrap();
        let (count, longest): (i64, i64) = conn
            .query_row("SELECT COUNT(*), MAX(ply_count) FROM games", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            longest, 4,
            "the wrapped annotation must not change the move count"
        );
        assert_eq!(
            super::super::query::remove_empty_games(&conn, &mut |_, _| {}, &AtomicBool::new(false))
                .unwrap()
                .0,
            1
        );
        assert_eq!(super::super::stats(&db).unwrap().games, 1);
    }

    #[test]
    fn a_repeated_game_with_wrapped_annotations_is_removed_once_and_saved() {
        // Remove Duplicates must see the wrapped comment as part of the game,
        // not as an extra game or as a reason to split the move count.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sbd");
        let pgn = dir.path().join("games.pgn");
        let game = "[Event \"A\"]\n[White \"One\"]\n[Black \"Two\"]\n[Result \"1-0\"]\n\n\
                    1. e4 {+0.2/30\n[%eval #5,37] 11s} e5 1-0\n\n";
        std::fs::write(&pgn, format!("{game}{game}")).unwrap();
        super::super::store::create(&db, "T", "").unwrap();
        let cancel = AtomicBool::new(false);
        let summary =
            import_pgn(&db, &pgn, &ImportOptions::default(), &mut |_| {}, &cancel).unwrap();
        assert_eq!(summary.imported, 2, "both copies are kept for cleanup");
        assert_eq!(summary.skipped, 0);

        let removal =
            super::super::remove_duplicates(&db, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(removal.removed, 1);
        let saved = std::fs::read_to_string(removal.saved.expect("removed copy is saved")).unwrap();
        assert!(saved.contains("[%eval #5,37]"), "saved PGN: {saved}");
        assert!(saved.contains("1. e4"), "saved PGN: {saved}");
        assert_eq!(super::super::stats(&db).unwrap().games, 1);
    }

    #[test]
    fn a_game_repeated_inside_the_source_is_stored_both_times() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sbd");
        let pgn = dir.path().join("games.pgn");
        // The same game twice, exactly as a user doubling a file produces.
        let game =
            "[Event \"A\"]\n[White \"One\"]\n[Black \"Two\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n\n";
        std::fs::write(&pgn, format!("{game}{game}")).unwrap();
        super::super::store::create(&db, "T", "").unwrap();
        let cancel = AtomicBool::new(false);
        let first = import_pgn(&db, &pgn, &ImportOptions::default(), &mut |_| {}, &cancel).unwrap();
        assert_eq!(first.imported, 2, "both copies are kept for cleanup");
        assert_eq!(first.duplicates, 0);
        let second =
            import_pgn(&db, &pgn, &ImportOptions::default(), &mut |_| {}, &cancel).unwrap();
        assert_eq!(second.imported, 0, "a repeat import still adds nothing");
        assert_eq!(second.duplicates, 2);
        assert_eq!(super::super::stats(&db).unwrap().games, 2);

        // And the housekeeping action finds the second copy and saves it.
        let removal =
            super::super::remove_duplicates(&db, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(removal.removed, 1);
        let saved = removal.saved.expect("the removed game is saved");
        assert!(std::fs::read_to_string(saved).unwrap().contains("1. e4 e5"));
        assert_eq!(super::super::stats(&db).unwrap().games, 1);
    }

    #[test]
    fn importing_a_two_game_file_counts_both_and_a_second_run_adds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sbd");
        let pgn = dir.path().join("games.pgn");
        std::fs::write(
            &pgn,
            "[Event \"A\"]\n[White \"One\"]\n[Black \"Two\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n\n[Event \"B\"]\n[White \"Three\"]\n[Black \"Four\"]\n[Result \"0-1\"]\n\n1. d4 d5 0-1\n",
        )
        .unwrap();
        super::super::store::create(&db, "T", "").unwrap();
        let cancel = AtomicBool::new(false);
        let first = import_pgn(&db, &pgn, &ImportOptions::default(), &mut |_| {}, &cancel).unwrap();
        assert_eq!(first.imported, 2);
        let second =
            import_pgn(&db, &pgn, &ImportOptions::default(), &mut |_| {}, &cancel).unwrap();
        assert_eq!(second.imported, 0);
        assert_eq!(second.duplicates, 2);
    }

    #[test]
    fn many_games_keep_their_order_and_their_text() {
        let dir = tempfile::tempdir().unwrap();
        let games: Vec<String> = (0..2_000)
            .map(|i| {
                let comment = if i % 7 == 0 { " {why?}" } else { "" };
                format!(
                    "[Event \"E{}\"]\n[White \"P, {}\"]\n[Black \"{} P\"]\n[Round \"{i}\"]\n\n1. e4{comment} e5 2. Nf3 *\n",
                    i % 3,
                    i % 11,
                    i % 13,
                )
            })
            .collect();
        let (db, summary) = imported(&dir, &games.join("\n"));
        assert_eq!(summary.imported, 2_000);
        for (index, text) in games.iter().enumerate() {
            let stored = crate::database::load_game(&db, index as i64 + 1).unwrap();
            assert_eq!(stored.trim_end(), text.trim_end());
        }
    }

    #[test]
    fn every_index_is_back_after_an_import() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = imported(&dir, "[White \"A\"]\n\n1. e4 *\n");
        let conn = store::connection(&db).unwrap();
        let indexes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name LIKE 'games_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 5);
    }

    #[test]
    fn a_cancelled_import_ends_and_keeps_what_it_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sbd");
        let source = dir.path().join("games.pgn");
        std::fs::write(&source, "[White \"A\"]\n\n1. e4 e5 *\n\n".repeat(50_000)).unwrap();
        store::create(&db, "T", "").unwrap();
        let cancel = AtomicBool::new(false);
        let summary = import_pgn(
            &db,
            &source,
            &ImportOptions::default(),
            &mut |progress| {
                if progress.games >= 1_000 {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        )
        .unwrap();
        assert!(summary.cancelled);
        assert!((1_000..50_000).contains(&summary.imported));
        assert_eq!(crate::database::stats(&db).unwrap().games, summary.imported);
    }

    #[test]
    fn a_result_in_a_comment_does_not_become_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = imported(
            &dir,
            "[White \"A\"]\n[Result \"*\"]\n\n1. e4 e5 {White hopes for 1-0} *\n",
        );
        let conn = store::connection(&db).unwrap();
        let result: i64 = conn
            .query_row("SELECT result FROM games", [], |row| row.get(0))
            .unwrap();
        assert_eq!(result, 3);
    }

    #[test]
    fn illegal_moves_are_stored_unless_the_option_skips_them() {
        let dir = tempfile::tempdir().unwrap();
        let text = "[White \"A\"]\n\n1. e4 Ke4 *\n";
        let (db, summary) = imported(&dir, text);
        assert_eq!(summary.imported, 1);
        assert_eq!(
            crate::database::load_game(&db, 1).unwrap().trim_end(),
            text.trim_end()
        );
        let strict = import_pgn(
            &db,
            &dir.path().join("games.pgn"),
            &ImportOptions {
                validate_moves: true,
            },
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!((strict.imported, strict.skipped), (0, 1));
        assert!(strict.reasons[0].contains("Ke4"), "{:?}", strict.reasons);
    }

    #[test]
    fn a_game_is_saved_changed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let (db, _) = imported(&dir, "[White \"A\"]\n[Black \"B\"]\n\n1. e4 *\n");
        let stats = || crate::database::stats(&db).unwrap();
        let first =
            "[Event \"Club\"]\n[White \"C\"]\n[Black \"B\"]\n[Result \"1-0\"]\n\n1. e4 c5 1-0\n";
        let saved = save_game(&db, None, first).unwrap();
        assert_eq!((saved.id, saved.text.as_str()), (2, first));
        assert_eq!((stats().games, stats().players, stats().events), (2, 3, 1));

        let second = first
            .replace("\"C\"", "\"c\"")
            .replace("Club", "Final")
            .replace("c5", "{best} e5");
        let changed = save_game(&db, Some(&saved), &second).unwrap();
        assert_eq!((changed.id, changed.text.as_str()), (2, second.as_str()));
        assert_eq!((stats().games, stats().players, stats().events), (2, 3, 1));
        let conn = store::connection(&db).unwrap();
        let row: (String, String) = conn
            .query_row(
                "SELECT w.name, g.eco FROM games g JOIN players w ON w.id = g.white_id
                 WHERE g.id = 2",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("c".to_string(), "C20".to_string()));

        // The game is not the one that was read any more.
        let other = save_game(&db, Some(&saved), first).unwrap();
        assert_eq!((other.id, stats().games), (3, 3));
        assert_eq!(crate::database::load_game(&db, 2).unwrap(), second);

        assert!(delete_game(&db, 2).unwrap());
        assert!(!delete_game(&db, 2).unwrap());
        assert_eq!((stats().games, stats().players, stats().events), (2, 3, 1));
        assert!(save_game(&db, None, "").is_err() || stats().games == 3);
    }
}
