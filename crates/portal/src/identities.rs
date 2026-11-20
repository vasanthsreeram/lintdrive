//! Which personal account a WorkOS sign-in opens.
//!
//! An identity is one user in one WorkOS environment (its directory). An account
//! keeps its files and devices when it gains an identity in another directory, so
//! LintDrive can move to the shared Lint Labs environment without new accounts.

use axum::http::StatusCode;
use deadpool_postgres::Pool;
use sha2::{Digest, Sha256};

use crate::{ApiError, ApiResult};

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "personal_storage_unavailable",
    )
}

/// The account ID LintDrive derived for an identity before identities were
/// recorded. New accounts still use it, so a rollback finds them by the same rule.
pub fn derived_account_id(directory: &str, subject: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(directory.as_bytes());
    hasher.update([0]);
    hasher.update(subject.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Returns the account for a user whose email the directory has verified.
///
/// 1. A recorded identity opens its account.
/// 2. An account created for this identity before identities were recorded opens.
/// 3. Otherwise the one account with this email that has no identity in this
///    directory gains the identity. Two such accounts are a conflict, never a guess.
/// 4. Otherwise a new account is created.
///
/// An account already linked in this directory is never reassigned by email.
pub async fn link(db: &Pool, directory: &str, subject: &str, email: &str) -> ApiResult<String> {
    let email = email.to_ascii_lowercase();
    let mut client = db.get().await.map_err(|_| unavailable())?;
    let tx = client.transaction().await.map_err(|_| unavailable())?;
    // Sign-ins for one email take turns, so two first sign-ins cannot both
    // claim or both create an account.
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&email],
    )
    .await
    .map_err(|_| unavailable())?;
    let known = tx
        .query_opt(
            "SELECT account_id FROM lintdrive_identities WHERE directory = $1 AND subject = $2",
            &[&directory, &subject],
        )
        .await
        .map_err(|_| unavailable())?;
    let account_id = if let Some(row) = known {
        row.get(0)
    } else {
        let derived = derived_account_id(directory, subject);
        let existing = tx
            .query_opt(
                "SELECT 1 FROM lintdrive_accounts WHERE id = $1",
                &[&derived],
            )
            .await
            .map_err(|_| unavailable())?
            .is_some();
        let account_id = if existing {
            derived
        } else {
            let claimable = tx
                .query(
                    "SELECT a.id FROM lintdrive_accounts a
                     WHERE lower(a.email) = $1 AND NOT EXISTS (
                         SELECT 1 FROM lintdrive_identities i
                         WHERE i.account_id = a.id AND i.directory = $2)
                     LIMIT 2",
                    &[&email, &directory],
                )
                .await
                .map_err(|_| unavailable())?;
            match claimable.as_slice() {
                [] => {
                    tx.execute(
                        "INSERT INTO lintdrive_accounts (id, email) VALUES ($1, $2)",
                        &[&derived, &email],
                    )
                    .await
                    .map_err(|_| unavailable())?;
                    derived
                }
                [account] => account.get(0),
                _ => {
                    return Err(ApiError::new(StatusCode::CONFLICT, "account_link_conflict"));
                }
            }
        };
        tx.execute(
            "INSERT INTO lintdrive_identities (directory, subject, account_id) VALUES ($1, $2, $3)",
            &[&directory, &subject, &account_id],
        )
        .await
        .map_err(|_| ApiError::new(StatusCode::CONFLICT, "account_link_conflict"))?;
        account_id
    };
    tx.execute(
        "UPDATE lintdrive_accounts SET email = $2
         WHERE id = $1 AND email IS DISTINCT FROM $2",
        &[&account_id, &email],
    )
    .await
    .map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(account_id)
}

#[cfg(test)]
#[path = "identities_tests.rs"]
mod tests;
