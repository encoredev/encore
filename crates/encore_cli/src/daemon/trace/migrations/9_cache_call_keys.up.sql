-- Every key a cache call was made on, as a JSON array of strings, beside the
-- first in `key`. Empty for calls stored before, and for those whose runtime
-- recorded no keys.
ALTER TABLE cache_calls ADD COLUMN keys TEXT NOT NULL DEFAULT '';
