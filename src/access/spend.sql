CREATE TABLE spend (
  request TEXT PRIMARY KEY,
  user TEXT REFERENCES member(user),
  key TEXT REFERENCES key(id),
  period TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  exposure INTEGER NOT NULL CHECK (exposure >= 0),
  state TEXT NOT NULL CHECK (state IN ('reserved','open','closed')),
  ledger_seq INTEGER CHECK ((ledger_seq IS NULL) = (state = 'reserved')),
  seq INTEGER NOT NULL REFERENCES journal(seq),
  CHECK ((user IS NULL) = (key IS NULL) AND (user IS NOT NULL OR state != 'reserved'))
) STRICT;
CREATE INDEX spend_period_user ON spend(period, user);
