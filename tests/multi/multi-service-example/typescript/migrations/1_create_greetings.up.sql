CREATE TABLE greetings (
    id      SERIAL PRIMARY KEY,
    message TEXT NOT NULL
);

-- Seed the greeting returned by GET /.
INSERT INTO greetings (message) VALUES ('Hello from the TypeScript service!');
