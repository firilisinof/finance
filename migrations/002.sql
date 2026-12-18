-- a verified group is consumed once, even when it represents several bank entries
CREATE TABLE agent_link (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL
);
