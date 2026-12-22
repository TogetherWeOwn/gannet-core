-- Keeps the dashboard's work the same however long an account's history is. The first
-- dashboard runs this once and reads the history once. From then on the triggers keep the
-- table right, under an older Core too, so a rollback needs no repair.

-- The latest ledger entry of each request, and the member who made it.
CREATE TABLE web_history (
  opening INTEGER PRIMARY KEY,
  latest INTEGER NOT NULL,
  user TEXT
) STRICT;
INSERT INTO web_history
  SELECT h.seq, max(e.seq), s.user
  FROM entry e JOIN entry h ON h.seq = coalesce(e.hold_seq, e.seq) LEFT JOIN spend s ON s.request = h.event_key
  WHERE e.kind <> 'credit' GROUP BY h.seq;
CREATE INDEX web_history_latest ON web_history(latest);
CREATE INDEX web_history_user ON web_history(user, latest);

CREATE TRIGGER web_history_entry AFTER INSERT ON entry WHEN NEW.kind <> 'credit'
BEGIN
  INSERT INTO web_history VALUES (coalesce(NEW.hold_seq, NEW.seq), NEW.seq, NULL)
    ON CONFLICT (opening) DO UPDATE SET latest = excluded.latest;
END;
-- A request's spend row follows its first entry.
CREATE TRIGGER web_history_spend AFTER INSERT ON spend
BEGIN
  UPDATE web_history SET user = NEW.user WHERE opening = (SELECT seq FROM entry WHERE event_key = NEW.request);
END;

-- Every signed call drops the old nonces, and every dashboard lists the live keys.
CREATE INDEX web_nonce ON system_nonce(at_ms);
CREATE INDEX web_key ON key(user, generation) WHERE revoked_seq IS NULL;
