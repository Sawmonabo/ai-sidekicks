//! This machine's hosted sign-in as the daemon keeps it outside the credential store: the relay it
//! signs in to, the account it is signed in as, and why the relay signed it out. The relay's
//! origin is also the passkey check's relying party, so it is set once at the first successful
//! sign-in and never changed.

use std::borrow::Cow;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::account::methods::AccountReadResponse;
use sidekicks_contracts::account::sign_in::AccountSignOutCause;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::trust_statement::TrustStatementHash;
use sidekicks_contracts::wire::id::IdError;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};

use super::identity_key::OpeningPins;
use super::registry::MachineRegistry;
use super::registry::trust::TrustedSuffix;
use crate::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool, ReadLength};
use crate::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use crate::database::stored_column::closed_word;
use crate::database::writer::{DatabaseWriter, WriteError};

const SELECT_HOSTED_ACCOUNT_SQL: &str =
    "SELECT relay_origin, user_id, display_name, signed_out_cause, relay_spki, remote_cleanup_user
     FROM hosted_account WHERE singleton = 1";

const RECORD_HOSTED_SIGN_IN_SQL: &str =
    "INSERT INTO hosted_account (singleton, relay_origin, relay_spki, user_id, display_name)
     SELECT 1, @relayOrigin, @relaySpki, @userId, @displayName
     WHERE @head IS (SELECT statement_hash FROM trust_statements
         WHERE relay_origin = @relayOrigin AND user_id = @userId ORDER BY position DESC LIMIT 1)
     ON CONFLICT(singleton) DO UPDATE SET
       user_id = excluded.user_id, display_name = excluded.display_name, signed_out_cause = NULL
     WHERE relay_origin = excluded.relay_origin AND relay_spki IS excluded.relay_spki
       AND user_id IS NULL AND remote_cleanup_user IS NULL";

const UPDATE_HOSTED_SIGN_OUT_SQL: &str =
    "UPDATE hosted_account SET user_id = NULL, display_name = NULL, signed_out_cause = @cause,
       remote_cleanup_user = @removed
     WHERE singleton = 1 AND relay_origin = @origin AND user_id = @user";

const UPDATE_HOSTED_NAME_SQL: &str = "UPDATE hosted_account SET display_name = @displayName
     WHERE singleton = 1 AND relay_origin = @relayOrigin AND user_id = @userId";

/// This machine's hosted sign-in record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostedAccount {
    /// The relay's web origin, whose host is the passkey check's relying party.
    pub relay_origin: SiteOrigin,
    /// A private issuer's pinned key. Absence requires platform trust.
    pub relay_spki: Option<Sha256Hex>,
    /// The most recent verified hosted identity, separate from the local owner.
    pub user: Option<AccountReadResponse>,
    /// Why the relay signed this machine out, kept until the next sign-in.
    pub signed_out_cause: Option<AccountSignOutCause>,
    /// The removed registration whose settings still need clearing before another sign-in.
    pub remote_cleanup_user: Option<UserId>,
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
    /// The saved relay pin is not a SHA-256 digest.
    #[error("the stored relay pin is invalid")]
    StoredRelayPin,
    /// The stored account id is no user id.
    #[error("the stored account id is not a user id")]
    StoredUserId(#[source] IdError),
    /// The stored name is invalid.
    #[error("the signed-in account's display name is invalid")]
    StoredName(#[from] TextError),
    /// A signed-in account needs both the id and name with no sign-out cause.
    #[error("the hosted sign-in record is inconsistent")]
    Inconsistent,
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
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                        ))
                    })
                    .optional()?,
            )
        })
        .await?;
    let Some((relay_origin, user_id, display_name, signed_out_cause, relay_spki, removed)) = stored
    else {
        return Ok(None);
    };
    Ok(Some(HostedAccount {
        relay_origin: SiteOrigin::new(relay_origin)
            .filter(|origin| origin.as_str().starts_with("https://"))
            .ok_or(HostedAccountError::StoredRelayOrigin)?,
        relay_spki: relay_spki
            .map(|pin| Sha256Hex::new(pin).ok_or(HostedAccountError::StoredRelayPin))
            .transpose()?,
        user: match (user_id, display_name) {
            (Some(id), Some(name)) if signed_out_cause.is_none() && removed.is_none() => {
                Some(AccountReadResponse {
                    user_id: UserId::new(&id).map_err(HostedAccountError::StoredUserId)?,
                    display_name: FreeFormText::new(name)?,
                })
            }
            (None, None) => None,
            _ => return Err(HostedAccountError::Inconsistent),
        },
        signed_out_cause: signed_out_cause
            .map(closed_word::<AccountSignOutCause>)
            .transpose()
            .map_err(HostedAccountError::StoredSignOutCause)?,
        remote_cleanup_user: removed
            .as_deref()
            .map(UserId::new)
            .transpose()
            .map_err(HostedAccountError::StoredUserId)?,
    }))
}

/// Records the verified sign-in, new trust statements and local owner in one transaction.
/// A different issuer would change the relying party, so that write fails.
pub async fn record_hosted_sign_in(
    machines: &MachineRegistry,
    relay_origin: &SiteOrigin,
    relay_spki: Option<Sha256Hex>,
    user: AccountReadResponse,
    trust: TrustedSuffix,
    opening: Option<OpeningPins<'_>>,
) -> Result<HostedAccount, WriteError> {
    let mut bindings = identity_bindings(relay_origin, &user);
    bindings.push(nullable_text_binding(
        "@head",
        trust.after.as_ref().map(TrustStatementHash::as_str),
    ));
    bindings.push(nullable_text_binding(
        "@relaySpki",
        relay_spki.as_ref().map(Sha256Hex::as_str),
    ));
    let mut writes = vec![WriteStatement {
        sql: Cow::Borrowed(RECORD_HOSTED_SIGN_IN_SQL),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }];
    if let Some(pins) = &opening {
        writes.push(pins.write.clone());
    }
    trust.append_to(&mut writes, relay_origin, user.user_id);
    machines.register_local_owner(writes).await?;
    if let Some(pins) = opening {
        pins.finish().await;
    }
    Ok(HostedAccount {
        relay_origin: relay_origin.clone(),
        relay_spki,
        user: Some(user),
        signed_out_cause: None,
        remote_cleanup_user: None,
    })
}

/// Change just the linked private issuer's pin if this is still the key that was checked.
/// Refuse changed selections and propagate database write failures.
pub async fn replace_relay_pin(
    writer: &DatabaseWriter,
    origin: &SiteOrigin,
    current: &Sha256Hex,
    replacement: &Sha256Hex,
) -> Result<(), WriteError> {
    writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE hosted_account SET relay_spki = @replacement
                 WHERE singleton = 1 AND relay_origin = @origin AND relay_spki = @current",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@origin", origin.as_str()),
                text_binding("@current", current.as_str()),
                text_binding("@replacement", replacement.as_str()),
            ]),
            expected_row_count: Some(1),
        }])
        .await?;
    Ok(())
}

/// Cache only the verified account's new name. Fail if a different account now
/// occupies the slot or the write fails. The local machine owner never changes.
pub async fn record_hosted_name(
    writer: &DatabaseWriter,
    relay_origin: &SiteOrigin,
    user: &AccountReadResponse,
) -> Result<(), WriteError> {
    writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed(UPDATE_HOSTED_NAME_SQL),
            bindings: StatementBindings::Named(identity_bindings(relay_origin, user)),
            expected_row_count: Some(1),
        }])
        .await?;
    Ok(())
}

fn identity_bindings(
    relay_origin: &SiteOrigin,
    user: &AccountReadResponse,
) -> Vec<(Cow<'static, str>, rusqlite::types::Value)> {
    vec![
        text_binding("@relayOrigin", relay_origin.as_str()),
        text_binding("@userId", user.user_id.text().as_str()),
        text_binding("@displayName", user.display_name.as_str()),
    ]
}

/// End the selected sign-in in the transaction that also removes its shares, if required.
/// A changed account or head refuses the write. Only account deletion removes history.
pub fn hosted_sign_out_statements(
    record: &HostedAccount,
    user: UserId,
    account_deleted: bool,
    trust: Option<&TrustedSuffix>,
) -> Vec<WriteStatement> {
    let origin = &record.relay_origin;
    let cause = record
        .signed_out_cause
        .map(|cause| serde_json::to_value(cause).expect("a sign-out cause writes as JSON"));
    let cause = cause
        .as_ref()
        .map(|cause| cause.as_str().expect("a sign-out cause writes as one word"));
    let mut writes = Vec::new();
    if let Some(trust) = trust {
        trust.append_to(&mut writes, origin, user);
    }
    if account_deleted {
        writes.push(WriteStatement {
            sql: Cow::Borrowed(
                "DELETE FROM trust_statements
                WHERE (relay_origin, user_id) = (SELECT relay_origin, user_id
                    FROM hosted_account WHERE singleton = 1)",
            ),
            bindings: StatementBindings::None,
            expected_row_count: None,
        });
    }
    let user = user.text();
    writes.push(WriteStatement {
        sql: Cow::Borrowed(UPDATE_HOSTED_SIGN_OUT_SQL),
        bindings: StatementBindings::Named(vec![
            nullable_text_binding("@cause", cause),
            nullable_text_binding(
                "@removed",
                record
                    .remote_cleanup_user
                    .is_some()
                    .then_some(user.as_str()),
            ),
            text_binding("@origin", origin.as_str()),
            text_binding("@user", user.as_str()),
        ]),
        expected_row_count: Some(1),
    });
    writes
}

/// Acknowledge the settings write only for this signed-out owner. A changed selection or
/// database error refuses the acknowledgement. Repeating a completed write is harmless.
pub async fn finish_remote_cleanup(
    writer: &DatabaseWriter,
    origin: &SiteOrigin,
    user: UserId,
) -> Result<(), WriteError> {
    writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE hosted_account SET remote_cleanup_user = NULL
                 WHERE singleton = 1 AND relay_origin = @origin AND user_id IS NULL
                   AND (remote_cleanup_user = @user OR remote_cleanup_user IS NULL)",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@origin", origin.as_str()),
                text_binding("@user", user.text().as_str()),
            ]),
            expected_row_count: Some(1),
        }])
        .await?;
    Ok(())
}
