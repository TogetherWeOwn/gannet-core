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
