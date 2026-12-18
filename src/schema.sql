CREATE TABLE account (id INTEGER PRIMARY KEY CHECK (id = 1), account TEXT NOT NULL) STRICT;
CREATE TABLE entry (
  seq INTEGER PRIMARY KEY,
  event_key TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('credit','hold','deny','pending','settle','release','correct')),
  hold_seq INTEGER REFERENCES entry(seq),
  monthly_available INTEGER NOT NULL,
  monthly_held INTEGER NOT NULL,
  wallet_available INTEGER NOT NULL,
  wallet_held INTEGER NOT NULL,
  recorded_at_ms INTEGER NOT NULL,
  receipt TEXT,
  CHECK ((kind IN ('pending','settle','release','correct')) = (hold_seq IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX entry_event_key ON entry(event_key);
CREATE UNIQUE INDEX entry_one_resolution_per_hold ON entry(hold_seq) WHERE kind IN ('settle','release');
CREATE UNIQUE INDEX entry_one_pending_per_hold ON entry(hold_seq) WHERE kind = 'pending';
