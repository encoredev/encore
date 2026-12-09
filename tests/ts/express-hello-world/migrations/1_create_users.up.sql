CREATE TABLE users (
    id   SERIAL PRIMARY KEY,
    name TEXT NOT NULL
);

-- Seed a row so GET / returns a greeting on a fresh database.
INSERT INTO users (name) VALUES ('Encore');
