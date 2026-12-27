//! Converting databases of older builds.
//!
//! Version 1 (up to SiliconBoard 1.4.2) differs in three ways:
//!
//! * **Games** were stored as text and, when the user asked for it, with one
//!   `positions` row per half-move. Now every game is encoded as described in
//!   [`codec`], which is smaller and lets a position be found without an index.
//! * **Player names** lost every letter [`normalize_player`] did not know.
//!   `Šarić` became `ari`, and names in Cyrillic, Greek or Chinese became
//!   empty — so all of those players shared one row and were shown under
//!   whichever name came first. The text of a game still has the right names.
//! * **Results** of unfinished games could come from a comment.
//!
//! Version 2 was never released. It had no column for the annotator and left
//! the ECO code of games without that tag empty. Its games take the same way
//! as those of version 1.
//!
//! All of it happens in one transaction. When something fails, the file stays
//! as it was and can still be read, because [`codec`] knows the old form too.

use std::collections::HashMap;

use rusqlite::{Connection, TransactionBehavior};

use super::codec::{self, EncodedGame, StoredGame, STORED_COLUMNS, STORED_TABLES};
use super::dedupe::fingerprint;
use super::import::{describe_game, intern_player, normalize_player, NameCache};
use super::model::JobProgress;
use super::parallel;
use super::store::{self, DbError, SCHEMA_VERSION};

/// Games converted at once.
const CHUNK: i64 = 20_000;

/// Convert the database to the current version, if it is older.
pub fn run(conn: &mut Connection, progress: &mut dyn FnMut(JobProgress)) -> Result<(), DbError> {
    if version(conn)? >= SCHEMA_VERSION {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let from = version(&tx)?;
    if from >= SCHEMA_VERSION {
        // Another connection did it while this one waited for the lock.
        return Ok(());
    }
    store::drop_indexes(&tx)?;
    tx.execute_batch("DROP TABLE IF EXISTS positions;")?;
    let players = if from < 2 { repair_players(&tx)? } else { 0 };
    let annotator: i64 = tx.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('games') WHERE name = 'annotator'",
        [],
        |row| row.get(0),
    )?;
    if annotator == 0 {
        tx.execute_batch("ALTER TABLE games ADD COLUMN annotator TEXT;")?;
    }
    let games = encode_games(&tx, progress)?;
    tx.execute(
        "DELETE FROM db_info WHERE key IN ('game_count', 'name_norm_version')",
        [],
    )?;
    store::set_info(&tx, "schema_version", &SCHEMA_VERSION.to_string())?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    log::info!("database: converted {games} games and restored {players} player names");

    // Give the freed space back. Large files need a temporary copy for this,
    // which must not be in memory.
    if let Err(err) = conn.execute_batch("PRAGMA temp_store = FILE; VACUUM;") {
        log::warn!("database: the file could not be compacted: {err}");
    }
    store::create_indexes(conn)
}

/// The schema version of the file.
fn version(conn: &Connection) -> Result<i64, DbError> {
    Ok(conn.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

/// Encode every game and recompute what depends on how a game is read.
fn encode_games(conn: &Connection, progress: &mut dyn FnMut(JobProgress)) -> Result<u64, DbError> {
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM games", [], |row| row.get(0))?;
    let mut select = conn.prepare(&format!(
        "SELECT g.id, {STORED_COLUMNS} FROM {STORED_TABLES}
         WHERE g.id > ?1 ORDER BY g.id LIMIT ?2"
    ))?;
    let mut update = conn.prepare(
        "UPDATE games SET pgn = ?2, result = ?3, dedupe = ?4, eco = ?5, annotator = ?6
             WHERE id = ?1",
    )?;
    let mut last = i64::MIN;
    let mut done = 0u64;
    loop {
        progress(JobProgress {
            games: done,
            total_games: Some(total.max(0) as u64),
            bytes: 0,
            total_bytes: 0,
        });
        let games: Vec<(i64, StoredGame)> = select
            .query_map([last, CHUNK], |row| {
                Ok((row.get(0)?, StoredGame::from_row(row, 1)?))
            })?
            .collect::<Result<_, _>>()?;
        let Some((id, _)) = games.last() else {
            return Ok(done);
        };
        last = *id;
        done += games.len() as u64;
        let encoded = parallel::map(&games, |(_, game)| encode_again(game));
        for ((id, _), encoded) in games.iter().zip(encoded) {
            // A game that cannot be read stays as it is.
            if let Some(game) = encoded {
                update.execute(rusqlite::params![
                    id,
                    game.blob,
                    game.result,
                    &game.dedupe[..],
                    game.eco,
                    game.annotator
                ])?;
            }
        }
    }
}

/// The columns of a game that are written again.
struct Encoded {
    blob: Vec<u8>,
    result: i64,
    dedupe: [u8; 8],
    eco: Option<String>,
    annotator: Option<String>,
}

/// Read a stored game and encode it the way an import does now.
fn encode_again(game: &StoredGame) -> Option<Encoded> {
    let text = String::from_utf8(game.text().ok()?).ok()?;
    let description = describe_game(&text);
    let mut columns = game.columns.clone();
    columns.result = description.fields.result;
    let encoding = codec::encode(
        &text,
        &description.tags,
        &description.movetext,
        &description.scan,
    );
    columns.eco = description.eco(&encoding);
    // The columns must hold what the tags say, as they do after an import.
    let encoded = encoding.game;
    let compact = matches!(encoded, EncodedGame::Compact { .. });
    let mut blob = encoded.blob(&columns);
    let eco = columns.eco.clone();
    if compact {
        // The text is about to be given up, so read the game back first.
        let stored = StoredGame { blob, columns };
        let same = stored.text().is_ok_and(|bytes| same_game(&bytes, &text));
        blob = if same {
            stored.blob
        } else {
            store::encode_pgn(text.as_bytes())
        };
    }
    Some(Encoded {
        blob,
        result: description.fields.result,
        dedupe: fingerprint(&description.fields),
        eco,
        annotator: description.tag("Annotator").map(str::to_string),
    })
}

/// Whether two texts differ in spaces, line breaks and move numbers only.
fn same_game(written: &[u8], text: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        text.split_whitespace()
            .map(|word| {
                let digits = word.trim_start_matches(|c: char| c.is_ascii_digit());
                if digits.starts_with('.') {
                    digits.trim_start_matches('.').to_string()
                } else {
                    word.to_string()
                }
            })
            .filter(|word| !word.is_empty())
            .collect()
    };
    std::str::from_utf8(written).is_ok_and(|written| words(written) == words(text))
}

/// Give the players whose search form has changed their own rows again.
/// Returns how many there were.
fn repair_players(tx: &Connection) -> Result<usize, DbError> {
    // The unknown player `?` has an empty form too, and may have collected
    // the games of others.
    let mut changed: HashMap<i64, String> = HashMap::new();
    {
        let mut statement = tx.prepare("SELECT id, name, norm FROM players")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (id, name, norm): (i64, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
            if norm.is_empty() || norm != normalize_player(&name) {
                changed.insert(id, name);
            }
        }
    }

    // Free the old forms first, so that no new one runs into an old one.
    for id in changed.keys() {
        tx.execute(
            "UPDATE players SET norm = char(1) || id WHERE id = ?1",
            [id],
        )?;
    }
    for (id, name) in &changed {
        // A form that is taken already belongs to another row for the same
        // player. This row then loses its games below and is deleted.
        tx.execute(
            "UPDATE OR IGNORE players SET norm = ?2 WHERE id = ?1",
            rusqlite::params![id, normalize_player(name)],
        )?;
    }

    let games: Vec<(i64, i64, i64)> = tx
        .prepare("SELECT id, white_id, black_id FROM games ORDER BY id")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .filter(|game| match game {
            Ok((_, white, black)) => changed.contains_key(white) || changed.contains_key(black),
            Err(_) => true,
        })
        .collect::<Result<_, _>>()?;
    let mut cache = NameCache::default();
    for (id, white_id, black_id) in &games {
        let stored: Vec<u8> = tx
            .prepare_cached("SELECT pgn FROM games WHERE id = ?1")?
            .query_row([id], |row| row.get(0))?;
        let text = store::decode_pgn(&stored)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok());
        let game = text.as_deref().map(describe_game);
        let mut player = |old: &i64, white: bool| -> Result<i64, DbError> {
            let Some(stored_name) = changed.get(old) else {
                return Ok(*old);
            };
            // A game that cannot be read keeps the name its row had.
            let name = match &game {
                Some(game) if white => game.tag("White").unwrap_or("?"),
                Some(game) => game.tag("Black").unwrap_or("?"),
                None => stored_name.as_str(),
            };
            let norm = normalize_player(name);
            Ok(intern_player(tx, &mut cache, name, &norm)?.0)
        };
        let white = player(white_id, true)?;
        let black = player(black_id, false)?;
        tx.prepare_cached("UPDATE games SET white_id = ?2, black_id = ?3 WHERE id = ?1")?
            .execute([id, &white, &black])?;
    }
    tx.execute("DELETE FROM players WHERE norm = char(1) || id", [])?;
    Ok(changed.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::model::{GameFilter, ImportOptions, ImportSummary};
    use crate::database::{count, import_file, load_game, open, stats};
    use std::path::Path;
    use std::sync::atomic::AtomicBool;

    /// The tables of version 1.
    const SCHEMA_1: &str = "
        CREATE TABLE db_info (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE players (id INTEGER PRIMARY KEY, name TEXT NOT NULL, norm TEXT NOT NULL UNIQUE);
        CREATE TABLE events (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
        CREATE TABLE sites  (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
        CREATE TABLE games (
          id INTEGER PRIMARY KEY,
          white_id INTEGER NOT NULL REFERENCES players(id),
          black_id INTEGER NOT NULL REFERENCES players(id),
          event_id INTEGER REFERENCES events(id), site_id INTEGER REFERENCES sites(id),
          round TEXT, date_key INTEGER NOT NULL DEFAULT 0, result INTEGER NOT NULL DEFAULT 3,
          white_elo INTEGER, black_elo INTEGER, white_title TEXT, black_title TEXT, eco TEXT,
          ply_count INTEGER NOT NULL DEFAULT 0, start_fen TEXT, termination TEXT,
          time_control TEXT, flags INTEGER NOT NULL DEFAULT 0, pgn BLOB NOT NULL,
          dedupe BLOB NOT NULL, added_at INTEGER NOT NULL);
        CREATE INDEX games_white  ON games(white_id, date_key);
        CREATE INDEX games_eco    ON games(eco, date_key);
        CREATE UNIQUE INDEX games_dedupe ON games(dedupe);
        CREATE TABLE positions (
          game_id INTEGER NOT NULL REFERENCES games(id) ON DELETE CASCADE,
          hash INTEGER NOT NULL, ply INTEGER NOT NULL);
        CREATE INDEX positions_game ON positions(game_id, hash);
        INSERT INTO db_info VALUES('schema_version', '1'), ('title', 'Old'), ('game_count', '99');
        PRAGMA user_version = 1;";

    /// White, Black and the moves of the games in the test source.
    const GAMES: [(&str, &str, &str); 7] = [
        ("Иванов, Иван", "Carlsen, Magnus", "1. e4 1-0"),
        ("丁立人", "Šarić, Ivan", "1. d4 1-0"),
        ("?", "Петров, Пётр", "1. c4 {1-0?} *"),
        ("Saric, Ivan", "Polgár, Judit", "1. Nf3 1-0"),
        ("Émile, Zola", "Carlsen, Magnus", "1. g3 1-0"),
        ("Carlsen, Magnus", "Anand, Viswanathan", "1. b3 {!} e5 1-0"),
        ("Carlsen, Magnus", "Anand, Viswanathan", "1. e4 Ke5 1-0"),
    ];

    /// The PGN of a test game.
    fn text(index: usize) -> String {
        let (white, black, moves) = GAMES[index];
        let result = moves.rsplit(' ').next().unwrap();
        format!("[White \"{white}\"]\n[Black \"{black}\"]\n[Result \"{result}\"]\n\n{moves}\n")
    }

    /// The search form of a name in version 1, for the names used here.
    fn old_form(name: &str) -> String {
        let folded: String = name
            .to_ascii_lowercase()
            .chars()
            .map(|c| match c {
                'á' => 'a',
                'š' => 's',
                c if c.is_ascii_alphanumeric() => c,
                _ => ' ',
            })
            .collect();
        let mut words: Vec<&str> = folded.split_whitespace().collect();
        words.sort_unstable();
        words.join(" ")
    }

    /// Write [`GAMES`] into a database as SiliconBoard 1.4.2 did.
    fn old_database(path: &Path) {
        let conn = store::connection(path).unwrap();
        conn.execute_batch(SCHEMA_1).unwrap();
        for (index, (white, black, _)) in GAMES.iter().enumerate() {
            let ids = [white, black].map(|name| {
                let norm = old_form(name);
                conn.execute(
                    "INSERT OR IGNORE INTO players(name, norm) VALUES(?1, ?2)",
                    [*name, norm.as_str()],
                )
                .unwrap();
                conn.query_row("SELECT id FROM players WHERE norm = ?1", [norm], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
            });
            conn.execute(
                "INSERT INTO games(white_id, black_id, result, ply_count, pgn, dedupe, added_at)
                 VALUES(?1, ?2, 0, 1, ?3, randomblob(8), 0)",
                rusqlite::params![ids[0], ids[1], store::encode_pgn(text(index).as_bytes())],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO positions VALUES(?1, 42, 0)",
                [conn.last_insert_rowid()],
            )
            .unwrap();
        }
    }

    fn import(db: &Path, source: &Path) -> ImportSummary {
        import_file(
            db,
            source,
            &ImportOptions::default(),
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn an_old_database_is_converted_when_it_is_opened() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.sbd");
        old_database(&db);

        let info = open(&db).unwrap();
        assert_eq!((info.title.as_str(), info.game_count), ("Old", 7));
        for index in 0..GAMES.len() {
            assert_eq!(load_game(&db, index as i64 + 1).unwrap(), text(index));
        }
        let conn = store::connection(&db).unwrap();
        assert_eq!(version(&conn).unwrap(), SCHEMA_VERSION);
        let first_bytes: Vec<Vec<u8>> = conn
            .prepare("SELECT substr(pgn, 1, 1) FROM games ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(first_bytes.concat(), [1, 1, 2, 1, 1, 2, b'[']);
        let rest: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema
                 WHERE name IN ('positions', 'games_eco', 'games_dedupe')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rest, 0);
        let unfinished: i64 = conn
            .query_row("SELECT result FROM games WHERE id = 3", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(unfinished, 3);
    }

    #[test]
    fn an_old_database_gets_its_player_names_back() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.sbd");
        old_database(&db);
        open(&db).unwrap();

        let conn = store::connection(&db).unwrap();
        let names: Vec<(String, String)> = conn
            .prepare(
                "SELECT w.name, b.name FROM games g
                 JOIN players w ON w.id = g.white_id
                 JOIN players b ON b.id = g.black_id ORDER BY g.id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (index, (white, black)) in names.iter().enumerate() {
            let expected = (GAMES[index].0, GAMES[index].1);
            assert_eq!(normalize_player(white), normalize_player(expected.0));
            assert_eq!(normalize_player(black), normalize_player(expected.1));
        }
        assert_eq!(names[1].0, "丁立人");
        assert_eq!(names[2].0, "?");
        // Иванов, Carlsen, 丁, Šarić = Saric, ?, Петров, Polgár, Émile, Anand.
        assert_eq!(stats(&db).unwrap().players, 9);

        let filter = GameFilter {
            player: "иванов".to_string(),
            ..GameFilter::default()
        };
        assert_eq!(count(&db, &filter).unwrap(), 1);
    }

    #[test]
    fn importing_the_source_of_an_old_database_again_adds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.sbd");
        let source = dir.path().join("games.pgn");
        old_database(&db);
        let games: Vec<String> = (0..GAMES.len()).map(text).collect();
        std::fs::write(&source, games.join("\n")).unwrap();
        let summary = import(&db, &source);
        assert_eq!((summary.imported, summary.duplicates), (0, 7));
    }

    #[test]
    fn a_failed_conversion_leaves_the_old_file_readable() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.sbd");
        old_database(&db);
        let conn = store::connection(&db).unwrap();
        // The last step before the commit fails.
        conn.execute_batch(
            "CREATE TRIGGER stop BEFORE UPDATE ON db_info
             BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
        drop(conn);

        assert_eq!(open(&db).unwrap().game_count, 7);
        let conn = store::connection(&db).unwrap();
        assert_eq!(version(&conn).unwrap(), 1);
        assert_eq!(load_game(&db, 1).unwrap(), text(0));
        let source = dir.path().join("games.pgn");
        std::fs::write(&source, text(0)).unwrap();
        assert!(
            import_file(
                &db,
                &source,
                &ImportOptions::default(),
                &mut |_| {},
                &AtomicBool::new(false)
            )
            .is_err(),
            "no new games in a file that an old build still opens"
        );
    }

    #[test]
    fn a_version_2_database_gets_annotators_and_openings() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("two.sbd");
        store::create(&db, "Two", "").unwrap();
        let games = [
            "[White \"A\"]\n[Annotator \"Nunn\"]\n\n1. e4 c5 *\n",
            "[White \"B\"]\n[ECO \"C20\"]\n\n1. e4 {!} e5 *\n",
        ];
        for text in games {
            crate::database::save_game(&db, None, text).unwrap();
        }
        store::connection(&db)
            .unwrap()
            .execute_batch(
                "ALTER TABLE games DROP COLUMN annotator;
                 UPDATE games SET eco = NULL WHERE id = 1;
                 PRAGMA user_version = 2;",
            )
            .unwrap();

        open(&db).unwrap();
        let conn = store::connection(&db).unwrap();
        assert_eq!(version(&conn).unwrap(), SCHEMA_VERSION);
        let rows: Vec<(Option<String>, Option<String>)> = conn
            .prepare("SELECT eco, annotator FROM games ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let text = |text: &str| Some(text.to_string());
        assert_eq!(rows, [(text("B20"), text("Nunn")), (text("C20"), None)]);
        for (index, text) in games.iter().enumerate() {
            assert_eq!(&load_game(&db, index as i64 + 1).unwrap(), text);
        }
    }
}
