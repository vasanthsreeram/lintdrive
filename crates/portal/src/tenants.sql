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

-- A direct upload is sent to the bucket in parts of part_bytes each. Its
-- multipart upload_id is recorded once the bucket has accepted the upload.
ALTER TABLE lintdrive_objects ADD COLUMN IF NOT EXISTS upload_id text;
ALTER TABLE lintdrive_objects ADD COLUMN IF NOT EXISTS part_bytes bigint CHECK (part_bytes > 0);

-- When a file last became ready. Rows that predate this column read as the
-- time the column was added.
ALTER TABLE lintdrive_objects ADD COLUMN IF NOT EXISTS updated_at timestamptz NOT NULL DEFAULT now();

-- A file's name is its path in the drive, with folders separated by '/'. A
-- folder exists while a file lives under it; this table keeps folders that
-- someone created empty or emptied, so they stay visible.
CREATE TABLE IF NOT EXISTS lintdrive_folders (
    account_id text NOT NULL REFERENCES lintdrive_accounts(id),
    path text NOT NULL,
    PRIMARY KEY (account_id, path)
);
