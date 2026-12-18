-- keep the approved evidence until the verified sheet and local history agree
CREATE TABLE pending_batch (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    body TEXT NOT NULL
);

-- preserve the history without treating a missing booking as fresh evidence
ALTER TABLE movement ADD COLUMN omitted INTEGER NOT NULL DEFAULT 0 CHECK (omitted IN (0,1));
