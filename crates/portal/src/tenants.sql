CREATE TABLE IF NOT EXISTS lintdrive_accounts (
    id text PRIMARY KEY,
    email text NOT NULL,
    quota_bytes bigint NOT NULL DEFAULT 20000000000 CHECK (quota_bytes >= 0)
);

CREATE TABLE IF NOT EXISTS lintdrive_objects (
    account_id text NOT NULL REFERENCES lintdrive_accounts(id),
    name text NOT NULL,
    blob_id text PRIMARY KEY,
    size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
    state text NOT NULL CHECK (state IN ('uploading', 'ready', 'deleting')),
    expires_at timestamptz,
    CHECK ((state = 'ready') = (expires_at IS NULL))
);

CREATE UNIQUE INDEX IF NOT EXISTS lintdrive_objects_active_name
    ON lintdrive_objects (account_id, name) WHERE state <> 'deleting';

CREATE INDEX IF NOT EXISTS lintdrive_objects_cleanup
    ON lintdrive_objects (expires_at) WHERE state <> 'ready';
