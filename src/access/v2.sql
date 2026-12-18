ALTER TABLE member ADD COLUMN jobs INTEGER CHECK (jobs >= 0);
ALTER TABLE member ADD COLUMN burst INTEGER NOT NULL DEFAULT 0 CHECK (burst IN (0, 1));
ALTER TABLE spend ADD COLUMN ended INTEGER NOT NULL DEFAULT 0 CHECK (ended IN (0, 1));
CREATE INDEX spend_running ON spend(user) WHERE state != 'closed' AND ended = 0;
