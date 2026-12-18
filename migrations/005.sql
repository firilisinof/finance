-- a v4 request needs its original verifier before changing the fingerprint format
CREATE TABLE pending_by_month (
    month TEXT PRIMARY KEY NOT NULL,
    body TEXT NOT NULL
);
DROP TABLE pending_batch;
ALTER TABLE pending_by_month RENAME TO pending_batch;
