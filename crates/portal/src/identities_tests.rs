use std::{
    path::{Path, PathBuf},
    process::Command,
};

use deadpool_postgres::{Manager, Pool, Runtime};
use tokio_postgres::{Config, NoTls};

use super::*;

const OLD: &str = "client_01OLDLINTDRIVE";
const SHARED: &str = "client_01LINTLABS";

/// A throwaway PostgreSQL cluster that listens only on a socket in its own directory.
struct Cluster {
    bin: PathBuf,
    dir: tempfile::TempDir,
}

impl Cluster {
    fn start() -> Self {
        let bin = std::env::var_os("LINTDRIVE_TEST_PG_BIN")
            .map(PathBuf::from)
            .or_else(|| {
                let mut found: Vec<_> = std::fs::read_dir("/usr/lib/postgresql")
                    .ok()?
                    .filter_map(|entry| Some(entry.ok()?.path().join("bin")))
                    .filter(|bin| bin.join("initdb").exists())
                    .collect();
                found.sort();
                found.pop()
            })
            .expect("set LINTDRIVE_TEST_PG_BIN to a PostgreSQL bin directory");
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let run = |program: &str, args: &[&std::ffi::OsStr]| {
            let status = Command::new(bin.join(program))
                .args(args)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "{program} failed");
        };
        run(
            "initdb",
            &[
                "-D".as_ref(),
                data.as_os_str(),
                "--auth=trust".as_ref(),
                "--username=lintdrive".as_ref(),
                "--no-sync".as_ref(),
            ],
        );
        let options = format!("-k {} -c listen_addresses= -p 5499", dir.path().display());
        run(
            "pg_ctl",
            &[
                "-D".as_ref(),
                data.as_os_str(),
                "-o".as_ref(),
                options.as_ref(),
                "-l".as_ref(),
                dir.path().join("log").as_os_str(),
                "-w".as_ref(),
                "start".as_ref(),
            ],
        );
        Self { bin, dir }
    }

    async fn pool(&self) -> Pool {
        let mut config = Config::new();
        config
            .host_path(self.dir.path())
            .port(5499)
            .user("lintdrive")
            .dbname("postgres");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(8)
            .runtime(Runtime::Tokio1)
            .build()
            .unwrap();
        pool.get()
            .await
            .unwrap()
            .batch_execute(concat!(
                include_str!("tenants.sql"),
                include_str!("identities.sql")
            ))
            .await
            .unwrap();
        pool
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = Command::new(self.bin.join("pg_ctl"))
            .arg("-D")
            .arg(Path::new(self.dir.path()).join("data"))
            .args(["-m", "immediate", "stop"])
            .stdout(std::process::Stdio::null())
            .status();
    }
}

async fn accounts(db: &Pool) -> i64 {
    db.get()
        .await
        .unwrap()
        .query_one("SELECT count(*) FROM lintdrive_accounts", &[])
        .await
        .unwrap()
        .get(0)
}

/// Stores a file the way personal storage does, so a test can see it survive.
async fn put_file(db: &Pool, account: &str, name: &str) {
    db.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO lintdrive_objects (account_id, name, blob_id, size_bytes, state)
             VALUES ($1, $2, md5(random()::text), 5, 'ready')",
            &[&account, &name],
        )
        .await
        .unwrap();
}

async fn files(db: &Pool, account: &str) -> Vec<String> {
    db.get()
        .await
        .unwrap()
        .query(
            "SELECT name FROM lintdrive_objects WHERE account_id = $1 ORDER BY name",
            &[&account],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

#[tokio::test]
#[ignore = "starts a throwaway PostgreSQL cluster with initdb"]
async fn moving_to_the_shared_directory_keeps_accounts_and_files() {
    let cluster = Cluster::start();
    let db = cluster.pool().await;

    // An account created before identities were recorded, by the old rule.
    let legacy = derived_account_id(OLD, "user_old_ada");
    db.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO lintdrive_accounts (id, email) VALUES ($1, 'ada@example.test')",
            &[&legacy],
        )
        .await
        .unwrap();
    put_file(&db, &legacy, "notes.txt").await;

    // Before the switch, the old sign-in still opens the same account.
    assert_eq!(
        link(&db, OLD, "user_old_ada", "ada@example.test")
            .await
            .unwrap(),
        legacy
    );
    // After the switch, Ada's Lint Labs identity (verified, same email, any case)
    // opens her existing account and files instead of a new empty one.
    assert_eq!(
        link(&db, SHARED, "user_ll_ada", "Ada@Example.test")
            .await
            .unwrap(),
        legacy
    );
    assert_eq!(files(&db, &legacy).await, ["notes.txt"]);
    assert_eq!(accounts(&db).await, 1);
    // Rolling back to the old directory still opens it.
    assert_eq!(
        link(&db, OLD, "user_old_ada", "ada@example.test")
            .await
            .unwrap(),
        legacy
    );

    // A second Lint Labs user cannot claim Ada's account by taking her old email
    // later: it is already linked in this directory.
    let other = link(&db, SHARED, "user_ll_mallory", "ada@example.test")
        .await
        .unwrap();
    assert_ne!(other, legacy);
    assert!(files(&db, &other).await.is_empty());

    // An email change in WorkOS follows the identity, not the address.
    assert_eq!(
        link(&db, SHARED, "user_ll_ada", "ada@new.example.test")
            .await
            .unwrap(),
        legacy
    );

    // A new person gets a new account, and keeps it on the next sign-in.
    let grace = link(&db, SHARED, "user_ll_grace", "grace@example.test")
        .await
        .unwrap();
    assert_eq!(grace, derived_account_id(SHARED, "user_ll_grace"));
    assert_eq!(
        link(&db, SHARED, "user_ll_grace", "grace@example.test")
            .await
            .unwrap(),
        grace
    );
}

#[tokio::test]
#[ignore = "starts a throwaway PostgreSQL cluster with initdb"]
async fn an_ambiguous_email_is_refused_rather_than_guessed() {
    let cluster = Cluster::start();
    let db = cluster.pool().await;
    for subject in ["user_old_one", "user_old_two"] {
        db.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO lintdrive_accounts (id, email) VALUES ($1, 'twice@example.test')",
                &[&derived_account_id(OLD, subject)],
            )
            .await
            .unwrap();
    }
    let error = link(&db, SHARED, "user_ll_twice", "twice@example.test")
        .await
        .unwrap_err();
    assert_eq!(error.0, axum::http::StatusCode::CONFLICT);
    assert_eq!(error.1, "account_link_conflict");
    assert_eq!(accounts(&db).await, 2);
}

#[tokio::test]
#[ignore = "starts a throwaway PostgreSQL cluster with initdb"]
async fn concurrent_first_sign_ins_open_one_account() {
    let cluster = Cluster::start();
    let db = cluster.pool().await;
    let attempts: Vec<_> = (0..8)
        .map(|_| {
            let db = db.clone();
            tokio::spawn(async move { link(&db, SHARED, "user_ll_new", "new@example.test").await })
        })
        .collect();
    let mut ids = Vec::new();
    for attempt in attempts {
        ids.push(attempt.await.unwrap().unwrap());
    }
    ids.dedup();
    assert_eq!(ids.len(), 1);
    assert_eq!(accounts(&db).await, 1);
}
