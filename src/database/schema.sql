-- SiliconBoard database schema, version 3.
--
-- One `.sbd` file is one SQLite database holding many chess games. The columns
-- of `games` exist for filtering and for the game table; `pgn` holds the rest
-- of the game (see `codec.rs`), so comments, variations, NAGs and unknown tags
-- survive.
--
-- Column notes:
--   * `date_key` is `yyyymmdd` with unknown month/day filled as 01/01 and
--     `0` when the year itself is unknown, so a year range can be compared as
--     plain integers.
--   * `result` is 0 white wins, 1 black wins, 2 draw, 3 unknown.
--   * `flags` is a bit set: 1 deleted, 2 has variations, 4 has comments,
--     8 has NAGs, 16 starts from a FEN position.
--   * `pgn` refers to the other columns of the row. Changing one of them, or a
--     name it points to, changes the PGN of the game.
--   * `annotator` is only there to search for; the PGN has its own copy.
--   * `dedupe` is an 8-byte fingerprint (see `dedupe.rs`). A source file may
--     contain the same game twice, and the importer keeps both so the
--     housekeeping action can show what it removes. A repeated import is still
--     a no-op, because the importer compares against the games that were there
--     before it started.
--
-- The search indexes are in `indexes.sql`: a large import creates them last.
-- Version 1 stored the text of every game and had a `positions` table with one
-- row per half-move. Version 2 had no `annotator`, and no `eco` for games
-- without that tag. `upgrade.rs` converts such files.

CREATE TABLE db_info (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE players (
  id   INTEGER PRIMARY KEY,
  name TEXT NOT NULL,             -- as written: "Carlsen, Magnus"
  norm TEXT NOT NULL UNIQUE       -- search form: "carlsen magnus"
);

CREATE TABLE events (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE sites  (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);

CREATE TABLE games (
  id          INTEGER PRIMARY KEY,             -- insertion order, 1-based
  white_id    INTEGER NOT NULL REFERENCES players(id),
  black_id    INTEGER NOT NULL REFERENCES players(id),
  event_id    INTEGER          REFERENCES events(id),
  site_id     INTEGER          REFERENCES sites(id),
  round       TEXT,
  date_key    INTEGER NOT NULL DEFAULT 0,      -- yyyymmdd, 0 = unknown
  result      INTEGER NOT NULL DEFAULT 3,      -- 0 white, 1 black, 2 draw, 3 unknown
  white_elo   INTEGER,
  black_elo   INTEGER,
  white_title TEXT,
  black_title TEXT,
  eco         TEXT,                            -- "B90", from the moves without a tag
  ply_count   INTEGER NOT NULL DEFAULT 0,      -- mainline half-moves, not validated
  start_fen   TEXT,                            -- NULL = standard start
  termination TEXT,
  time_control TEXT,
  annotator   TEXT,
  flags       INTEGER NOT NULL DEFAULT 0,
  pgn         BLOB    NOT NULL,                -- the game (see codec.rs)
  dedupe      BLOB    NOT NULL,                -- 8-byte fingerprint
  added_at    INTEGER NOT NULL                 -- unix seconds
);
