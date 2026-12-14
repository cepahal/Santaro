CREATE TABLE IF NOT EXISTS baton_feed (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    attempt_id INTEGER,
    kind TEXT NOT NULL,
    model TEXT,
    status TEXT,
    reason TEXT,
    exit_code INTEGER,
    output BLOB,
    at INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE INDEX IF NOT EXISTS baton_feed_task ON baton_feed(task_id, id);

CREATE TRIGGER IF NOT EXISTS baton_task_created AFTER INSERT ON tasks BEGIN
    INSERT INTO baton_feed(task_id, kind, status, at)
    VALUES (NEW.id, 'task', NEW.status, NEW.created);
END;
CREATE TRIGGER IF NOT EXISTS baton_task_updated AFTER UPDATE OF status ON tasks BEGIN
    INSERT INTO baton_feed(task_id, kind, status, reason)
    VALUES (NEW.id, 'task', NEW.status, NEW.reason);
END;
CREATE TRIGGER IF NOT EXISTS baton_attempt_created AFTER INSERT ON attempts BEGIN
    INSERT INTO baton_feed(task_id, attempt_id, kind, model, status)
    VALUES (NEW.task_id, NEW.id, 'attempt', NEW.model, NEW.status);
END;
CREATE TRIGGER IF NOT EXISTS baton_attempt_updated AFTER UPDATE OF status ON attempts BEGIN
    INSERT INTO baton_feed(task_id, attempt_id, kind, model, status, reason, exit_code)
    VALUES (NEW.task_id, NEW.id, 'attempt', NEW.model, NEW.status, NEW.reason, NEW.exit_code);
END;

-- Keep historical state and existing output tails on first upgrade.
INSERT INTO baton_feed(task_id, attempt_id, kind, model, status, reason, exit_code, at)
SELECT a.task_id, a.id, 'attempt', a.model, a.status, a.reason, a.exit_code, t.created
FROM attempts a JOIN tasks t ON t.id = a.task_id;
INSERT INTO baton_feed(task_id, attempt_id, kind, model, output, at)
SELECT a.task_id, a.id, 'stdout', a.model, a.stdout, t.created
FROM attempts a JOIN tasks t ON t.id = a.task_id WHERE length(a.stdout) > 0;
INSERT INTO baton_feed(task_id, attempt_id, kind, model, output, at)
SELECT a.task_id, a.id, 'stderr', a.model, a.stderr, t.created
FROM attempts a JOIN tasks t ON t.id = a.task_id WHERE length(a.stderr) > 0;
INSERT INTO baton_feed(task_id, kind, status, reason, at)
SELECT id, 'task', status, reason, coalesce(finished, created) FROM tasks;

CREATE VIEW IF NOT EXISTS baton_feed_v1 AS
SELECT f.id, f.task_id, f.attempt_id, f.kind, f.model, f.status, f.reason, f.exit_code,
       hex(f.output) AS output, f.at, t.category, t.working_dir
FROM baton_feed f JOIN tasks t ON t.id = f.task_id;
