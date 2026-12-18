DROP INDEX spend_running;
ALTER TABLE spend DROP COLUMN ended;
ALTER TABLE member DROP COLUMN burst;
ALTER TABLE member DROP COLUMN jobs;
