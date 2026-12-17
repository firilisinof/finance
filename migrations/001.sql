CREATE TABLE IF NOT EXISTS refresh (
    source TEXT PRIMARY KEY, refreshed TEXT NOT NULL, since_date TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS account (
    id TEXT PRIMARY KEY, source TEXT NOT NULL, body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS movement (
    account TEXT NOT NULL REFERENCES account(id), id TEXT NOT NULL,
    posted TEXT NOT NULL, pending INTEGER NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(account,id)
);
CREATE TABLE IF NOT EXISTS bill (
    account TEXT NOT NULL REFERENCES account(id), due TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(account,due)
);
CREATE TABLE IF NOT EXISTS applied (
    account TEXT NOT NULL, id TEXT NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(account,id)
);
CREATE TABLE IF NOT EXISTS sync_state (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), ready INTEGER NOT NULL
);
