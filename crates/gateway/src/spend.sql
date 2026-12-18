CREATE TABLE spend (
  request TEXT PRIMARY KEY,
  user TEXT NOT NULL REFERENCES member(user),
  key TEXT NOT NULL REFERENCES key(id),
  period TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  exposure INTEGER NOT NULL CHECK (exposure >= 0),
  state TEXT NOT NULL CHECK (state IN ('reserved','open','closed')),
  seq INTEGER NOT NULL REFERENCES journal(seq)
) STRICT;
CREATE INDEX spend_period_user ON spend(period, user);
CREATE INDEX spend_unsettled ON spend(state) WHERE state != 'closed';
