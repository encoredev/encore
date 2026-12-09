-- The database a cache call was made on, as its span records it
-- (encore.cache.database). Empty for calls stored before, and for those whose
-- runtime recorded none: their database is told from their key's prefix.
ALTER TABLE cache_calls ADD COLUMN database TEXT NOT NULL DEFAULT '';
