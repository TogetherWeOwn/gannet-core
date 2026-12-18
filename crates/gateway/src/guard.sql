-- The downgrade guard: triggers this build keeps on every account object, so that a
-- previous Worker serving the same storage can never pay for a burst it cannot police.
-- The account's paid consent lives in burst_allowance; the legacy plan columns that a
-- previous Worker reads stay 0, and its plan writes can only lower the consent. Its member
-- changes clear the grant, and it cannot start a job past a member's limit. One statement
-- per blank-line block; integers arrive as text.

CREATE TRIGGER plan_ins BEFORE INSERT ON plan
WHEN NOT EXISTS (SELECT 1 FROM plan WHERE id = NEW.id)
BEGIN
  UPDATE burst_allowance SET enabled = MIN(enabled, CAST(NEW.burst_enabled AS INTEGER)), cap = MIN(cap, CAST(NEW.burst_cap AS INTEGER));
  INSERT INTO plan (id, seat_price, members, purchased, burst_enabled, burst_cap)
    SELECT NEW.id, NEW.seat_price, NEW.members, NEW.purchased, 0, 0
    WHERE CAST(NEW.burst_enabled AS INTEGER) != 0 OR CAST(NEW.burst_cap AS INTEGER) != 0;
  SELECT RAISE(IGNORE) WHERE CAST(NEW.burst_enabled AS INTEGER) != 0 OR CAST(NEW.burst_cap AS INTEGER) != 0;
END

CREATE TRIGGER plan_upd BEFORE UPDATE ON plan
BEGIN
  UPDATE burst_allowance SET enabled = MIN(enabled, CAST(NEW.burst_enabled AS INTEGER)), cap = MIN(cap, CAST(NEW.burst_cap AS INTEGER));
  UPDATE plan SET seat_price = NEW.seat_price, members = NEW.members, purchased = NEW.purchased, burst_enabled = 0, burst_cap = 0
    WHERE id = NEW.id AND (CAST(NEW.burst_enabled AS INTEGER) != 0 OR CAST(NEW.burst_cap AS INTEGER) != 0);
  SELECT RAISE(IGNORE) WHERE CAST(NEW.burst_enabled AS INTEGER) != 0 OR CAST(NEW.burst_cap AS INTEGER) != 0;
END

CREATE TRIGGER plan_new AFTER INSERT ON plan
WHEN NEW.burst_enabled != 0 OR NEW.burst_cap != 0
BEGIN
  UPDATE burst_allowance SET enabled = 0, cap = 0;
  UPDATE plan SET burst_enabled = 0, burst_cap = 0 WHERE id = NEW.id;
END

CREATE TRIGGER member_gen AFTER UPDATE OF generation ON member
WHEN NEW.generation != OLD.generation
BEGIN
  UPDATE member SET burst = 0 WHERE user = NEW.user;
END

CREATE TRIGGER spend_jobs BEFORE INSERT ON spend
WHEN NEW.state != 'closed'
  AND (SELECT jobs FROM member WHERE user = NEW.user) IS NOT NULL
  AND (SELECT COUNT(*) FROM spend WHERE user = NEW.user AND state != 'closed' AND ended = 0)
    >= (SELECT jobs FROM member WHERE user = NEW.user)
BEGIN
  SELECT RAISE(ABORT, 'jobs');
END

CREATE TRIGGER request_streams BEFORE INSERT ON request
WHEN NEW.state = 'active'
  AND EXISTS (SELECT 1 FROM request WHERE state = 'pending')
  AND (SELECT COUNT(*) FROM request r WHERE r.state = 'active' OR
       (r.state = 'pending' AND NOT EXISTS (SELECT 1 FROM spend s WHERE s.request = r.request AND s.ended = 1)))
    >= COALESCE((
      SELECT CASE WHEN t.ceiling IS NULL THEN t.streams * MAX(p.members, p.purchased)
                  ELSE MIN(t.ceiling, t.streams * (MAX(p.members, p.purchased) + 4) / 5) END
      FROM plan p JOIN stream_tier t ON t.price = p.seat_price WHERE p.id = 1
    ), (SELECT MIN(streams) FROM stream_tier), 0)
BEGIN
  SELECT RAISE(ABORT, 'streams');
END
