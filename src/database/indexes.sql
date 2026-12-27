-- Search indexes of `games`. Every statement can run again, so a file whose
-- import was interrupted gets the missing ones when it is opened.
CREATE INDEX IF NOT EXISTS games_white ON games(white_id, date_key);
CREATE INDEX IF NOT EXISTS games_black ON games(black_id, date_key);
CREATE INDEX IF NOT EXISTS games_date  ON games(date_key);
CREATE INDEX IF NOT EXISTS games_welo  ON games(white_elo);
CREATE INDEX IF NOT EXISTS games_belo  ON games(black_elo);
