-- JuiceFS Transactional KV schema for Cloudflare D1.
-- Keys are uppercase hex strings (exact lexicographical byte-order isomorphism).
-- Values are Base64 strings (avoids D1 BLOB -> JS number[] marshalling overhead).
-- WITHOUT ROWID clusters rows by key in the primary B-tree and halves billed rows written.

CREATE TABLE IF NOT EXISTS jfs_kv (
  k TEXT PRIMARY KEY,
  v TEXT NOT NULL,
  ver INTEGER NOT NULL DEFAULT 1
) WITHOUT ROWID;

-- Guard table used to abort and roll back a D1 session.batch() atomically on OCC conflict.
CREATE TABLE IF NOT EXISTS jfs_occ (
  id INTEGER PRIMARY KEY CHECK (id = 0)
);
