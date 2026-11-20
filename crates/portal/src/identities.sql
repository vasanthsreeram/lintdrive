-- A sign-in identity: one user in one WorkOS environment. The directory is the
-- client ID of that environment's default application, which every application
-- in the environment shares as its token issuer. An account can hold one
-- identity per directory, so moving LintDrive to the shared Lint Labs
-- environment keeps each person's files under their existing account.
CREATE TABLE IF NOT EXISTS lintdrive_identities (
    directory text NOT NULL,
    subject text NOT NULL,
    account_id text NOT NULL REFERENCES lintdrive_accounts(id),
    linked_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (directory, subject),
    UNIQUE (account_id, directory)
);
