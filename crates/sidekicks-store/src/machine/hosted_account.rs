//! This machine's hosted sign-in as the daemon keeps it outside the credential store: the relay it
//! signs in to, the account it is signed in as, and why the relay signed it out. The relay's
//! origin is also the passkey check's relying party, so it is set once when the machine first has
//! a relay and never changed.

use std::borrow::Cow;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::account::sign_in::AccountSignOutCause;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::wire::id::IdError;

use crate::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool, ReadLength};
use crate::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use crate::database::stored_column::closed_word;
use crate::database::writer::{DatabaseWriter, WriteError};

const SELECT_HOSTED_ACCOUNT_SQL: &str =
    "SELECT relay_origin, user_id, signed_out_cause FROM hosted_account WHERE singleton = 1";

const INSERT_HOSTED_RELAY_ORIGIN_SQL: &str =
    "INSERT INTO hosted_account (singleton, relay_origin) VALUES (1, @relayOrigin)";

const UPDATE_HOSTED_SIGN_IN_SQL: &str =
    "UPDATE hosted_account SET user_id = @userId, signed_out_cause = NULL WHERE singleton = 1";

const UPDATE_HOSTED_SIGN_OUT_SQL: &str =
    "UPDATE hosted_account SET user_id = NULL, signed_out_cause = @cause WHERE singleton = 1";

/// This machine's hosted sign-in record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedAccount {
    /// The relay's web origin, whose host is the passkey check's relying party.
    pub relay_origin: SiteOrigin,
    /// The account this machine is signed in as; `None` while signed out.
    pub user_id: Option<UserId>,
    /// Why the relay signed this machine out, kept until the next sign-in.
    pub signed_out_cause: Option<AccountSignOutCause>,
}

/// Why the hosted sign-in record could not be read.
#[derive(Debug, thiserror::Error)]
pub enum HostedAccountError {
    /// SQLite refused the read.
    #[error("the hosted sign-in record could not be read")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's task did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The stored relay origin is no web origin.
    #[error("the stored relay origin is not a web origin")]
    StoredRelayOrigin,
    /// The stored account id is no user id.
    #[error("the stored account id is not a user id")]
    StoredUserId(#[source] IdError),
    /// The stored sign-out cause names no cause.
    #[error("the stored sign-out cause is not a sign-out cause")]
    StoredSignOutCause(#[source] serde_json::Error),
}

/// The hosted sign-in record, or `None` before this machine first had a relay. Fails with
/// [`HostedAccountError`] when the read fails or a stored value does not parse.
pub async fn read_hosted_account(
    reads: &DatabaseReadPool,
) -> Result<Option<HostedAccount>, HostedAccountError> {
    let stored = reads
        .read(ReadLength::Short, |connection| {
            Ok::<_, HostedAccountError>(
                connection
                    .prepare(SELECT_HOSTED_ACCOUNT_SQL)?
                    .query_row([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    })
                    .optional()?,
            )
        })
        .await?;
    let Some((relay_origin, user_id, signed_out_cause)) = stored else {
        return Ok(None);
    };
    Ok(Some(HostedAccount {
        relay_origin: SiteOrigin::new(relay_origin).ok_or(HostedAccountError::StoredRelayOrigin)?,
        user_id: user_id
            .map(|user_id| UserId::new(&user_id))
            .transpose()
            .map_err(HostedAccountError::StoredUserId)?,
        signed_out_cause: signed_out_cause
            .map(closed_word::<AccountSignOutCause>)
            .transpose()
            .map_err(HostedAccountError::StoredSignOutCause)?,
    }))
}

/// Records `relay_origin` as the relay this machine signs in to, set once when the machine first
/// has a relay and never changed. Fails as the write does, and when a relay is already recorded.
pub async fn record_hosted_relay_origin(
    writer: &DatabaseWriter,
    relay_origin: &SiteOrigin,
) -> Result<(), WriteError> {
    write_one(
        writer,
        INSERT_HOSTED_RELAY_ORIGIN_SQL,
        vec![text_binding("@relayOrigin", relay_origin.as_str())],
        Some(1),
    )
    .await
}

/// Records this machine as signed in as `user_id`, clearing any sign-out cause. Fails as the
/// write does, and when no relay was recorded first.
pub async fn record_hosted_sign_in(
    writer: &DatabaseWriter,
    user_id: &UserId,
) -> Result<(), WriteError> {
    write_one(
        writer,
        UPDATE_HOSTED_SIGN_IN_SQL,
        vec![text_binding("@userId", user_id.text().as_str())],
        Some(1),
    )
    .await
}

/// Records this machine as signed out, with the relay's `cause` kept until the next sign-in, or
/// none for the person's own sign-out; the relay stays. Fails as the write does, and when no relay
/// was recorded first.
pub async fn record_hosted_sign_out(
    writer: &DatabaseWriter,
    cause: Option<AccountSignOutCause>,
) -> Result<(), WriteError> {
    let cause =
        cause.map(|cause| serde_json::to_value(cause).expect("a sign-out cause writes as JSON"));
    let cause = cause
        .as_ref()
        .map(|cause| cause.as_str().expect("a sign-out cause writes as one word"));
    write_one(
        writer,
        UPDATE_HOSTED_SIGN_OUT_SQL,
        vec![nullable_text_binding("@cause", cause)],
        Some(1),
    )
    .await
}

// Runs `sql` with its named `bindings` as one write through the writer.
async fn write_one(
    writer: &DatabaseWriter,
    sql: &'static str,
    bindings: Vec<(Cow<'static, str>, rusqlite::types::Value)>,
    expected_row_count: Option<usize>,
) -> Result<(), WriteError> {
    writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(bindings),
            expected_row_count,
        }])
        .await?;
    Ok(())
}
