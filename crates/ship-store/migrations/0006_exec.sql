-- Migration 0006: `ship exec` (feat-0002).
--
-- One row per `exec` operation that got as far as running its command: the
-- service it ran in, and the command's exit code once it exited. NULL
-- until then, and for good when it never exited (killed at the timeout,
-- the daemon stopped). The command itself is not stored here: its words go
-- to the audit event, redacted, and nowhere else.

CREATE TABLE exec (
    operation_id TEXT    NOT NULL PRIMARY KEY REFERENCES operation (id),
    service_id   TEXT    NOT NULL REFERENCES service (id),
    exit_code    INTEGER CHECK (exit_code IS NULL OR exit_code BETWEEN 0 AND 255)
) STRICT;

CREATE TRIGGER exec_insert BEFORE INSERT ON exec
BEGIN
    SELECT RAISE(ABORT, 'invalid exec: a new exec has no exit code')
     WHERE NEW.exit_code IS NOT NULL;
    -- Unknown ids are left to the foreign keys.
    SELECT RAISE(ABORT, 'invalid exec: its service belongs to another environment')
     WHERE EXISTS (SELECT 1 FROM operation o, service s
                    WHERE o.id = NEW.operation_id AND s.id = NEW.service_id
                      AND o.environment_id IS NOT s.environment_id);
END;

CREATE TRIGGER exec_update BEFORE UPDATE ON exec
BEGIN
    SELECT RAISE(ABORT, 'illegal exec change: identity fields are fixed')
     WHERE NEW.operation_id IS NOT OLD.operation_id OR NEW.service_id IS NOT OLD.service_id;
    SELECT RAISE(ABORT, 'illegal exec change: the exit code is set once')
     WHERE OLD.exit_code IS NOT NULL;
END;

CREATE TRIGGER exec_delete BEFORE DELETE ON exec
BEGIN
    SELECT RAISE(ABORT, 'illegal exec change: an exec is never deleted');
END;
