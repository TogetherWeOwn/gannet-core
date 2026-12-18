CREATE TABLE journal (
  seq INTEGER PRIMARY KEY,
  at_ms INTEGER NOT NULL,
  actor TEXT NOT NULL,
  action TEXT NOT NULL,
  subject TEXT NOT NULL
) STRICT;
CREATE TABLE account (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  account TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('personal','team')),
  name TEXT NOT NULL,
  cap INTEGER CHECK (cap >= 0)
) STRICT;
CREATE TABLE member (
  user TEXT PRIMARY KEY,
  role TEXT NOT NULL CHECK (role IN ('owner','member')),
  active INTEGER NOT NULL CHECK (active IN (0,1)),
  generation INTEGER NOT NULL,
  cap INTEGER CHECK (cap >= 0)
) STRICT;
CREATE TABLE key (
  id TEXT PRIMARY KEY,
  user TEXT NOT NULL REFERENCES member(user),
  generation INTEGER NOT NULL,
  scope TEXT NOT NULL CHECK (scope IN ('all','models','machines')),
  secret_sha256 BLOB NOT NULL CHECK (length(secret_sha256) = 32),
  issued_seq INTEGER NOT NULL REFERENCES journal(seq),
  revoked_seq INTEGER REFERENCES journal(seq)
) STRICT;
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
CREATE TABLE checkpoint(id INTEGER PRIMARY KEY CHECK(id=1), stamp BLOB NOT NULL) STRICT;
INSERT INTO checkpoint VALUES(1,zeroblob(32));
