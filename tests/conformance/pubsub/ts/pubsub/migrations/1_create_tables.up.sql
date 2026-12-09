CREATE TABLE events (
    id TEXT PRIMARY KEY,
    kind TEXT
);

CREATE TABLE flaky (
    id TEXT PRIMARY KEY,
    attempt INT NOT NULL
);

CREATE TABLE ordered (
    seq SERIAL PRIMARY KEY,
    n INT NOT NULL UNIQUE
);

CREATE TABLE orders (
    id TEXT PRIMARY KEY
);

CREATE TABLE notes (
    id TEXT PRIMARY KEY,
    text TEXT NOT NULL,
    tags JSONB NOT NULL
);
