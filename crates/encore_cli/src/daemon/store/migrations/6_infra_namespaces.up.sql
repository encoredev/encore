-- The infra namespaces of each app this daemon has made, and what each was
-- forked from. See `daemon/namespaces.rs`. Without the record, a namespace
-- emptied on purpose could not be told from a new one, and would be forked
-- again the next time it is used. Times are Unix milliseconds.
CREATE TABLE IF NOT EXISTS infra_namespace (
    app_key    TEXT    NOT NULL,  -- the app's storage key (app_registry.key)
    name       TEXT    NOT NULL,
    parent     TEXT,              -- the namespace it was forked from; NULL if it wasn't
    state      TEXT    NOT NULL,  -- 'seeding' while it is being forked, then 'ready'
    created_at INTEGER NOT NULL,
    forked_at  INTEGER,           -- when its fork was made; NULL if it wasn't
    PRIMARY KEY (app_key, name)
);
