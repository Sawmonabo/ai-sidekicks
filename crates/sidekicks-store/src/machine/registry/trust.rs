//! Each hosted account keeps its verified history across sign-outs. Read it in
//! insertion order for the shared signature check. Append only at the head the
//! check started from, in the same writer step as new pins or a new sign-in.

use std::borrow::Cow;

use rusqlite::OptionalExtension as _;
use rusqlite::types::Value;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::account::sign_in::AccountSelection;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::trust_statement::{
    TrustStatement, TrustStatementHash, TrustStatementKind,
};
use sidekicks_contracts::wire::id::UuidText;

use super::MachineRegistry;
use crate::database::connection::read_pool::{DatabaseReadError, ReadLength};
use crate::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use crate::database::stored_column::{closed_word, text_column};
use crate::database::writer::WriteError;
use crate::machine::identity_key::MachinePublicKeys;
use crate::machine::local::record_local_machine_rename;

/// The local history available after a successful sign-in.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedEnrollment {
    /// The account whose retained prefix contains the addition.
    pub account: AccountSelection,
    /// The exact signed addition, even if the computer was renamed.
    pub addition: TrustStatementHash,
}

/// The first link can have reached a peer without reaching this installation.
/// The service must still verify the original addition and removal before installing keys.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorEnrollment {
    /// Absent only when no history was retained.
    pub retained: Option<RetainedEnrollment>,
    /// The local machine named in the addition.
    pub machine_id: MachineId,
    /// Both halves of the installed pair.
    pub keys: MachinePublicKeys,
}

impl PriorEnrollment {
    /// Only the latest addition for this id can identify its installed keys.
    pub fn from_history(
        origin: &SiteOrigin,
        user: UserId,
        id: &MachineId,
        keys: &MachinePublicKeys,
        history: &[TrustStatement],
    ) -> Option<Self> {
        for statement in history.iter().rev() {
            if let TrustStatement::MachineAdded {
                machine_id,
                identity_key,
                channel_key,
                ..
            } = statement
                && machine_id == id
            {
                if identity_key != &keys.identity_key || channel_key != &keys.channel_key {
                    return None;
                }
                return Some(Self {
                    retained: Some(RetainedEnrollment {
                        account: AccountSelection {
                            expected_relay_origin: origin.clone(),
                            expected_user_id: user,
                        },
                        addition: statement_hash(statement),
                    }),
                    machine_id: id.clone(),
                    keys: keys.clone(),
                });
            }
        }
        None
    }
}

const INSERT_STATEMENT: &str = "INSERT INTO trust_statements
    (relay_origin, user_id, statement_hash, previous_hash, kind, statement)
    SELECT @origin, @user, @hash, @previous, @kind, @statement
    FROM hosted_account
    WHERE singleton = 1 AND relay_origin = @origin AND user_id IS @owner
      AND @previous IS (SELECT statement_hash FROM trust_statements
        WHERE relay_origin = @origin AND user_id = @user ORDER BY position DESC LIMIT 1)";

/// Why a saved history cannot be used for a sign-in or renewal.
#[derive(Debug, thiserror::Error)]
pub enum TrustReadError {
    /// The connection pool could not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// SQLite refused the read.
    #[error("the account's trust statements could not be read")]
    Database(#[from] rusqlite::Error),
    /// Stored statement bytes or their index disagree.
    #[error("the account's trust statements are inconsistent")]
    Inconsistent,
}

/// Only the statements the service has verified after the retained head.
pub struct TrustedSuffix {
    /// The previous head, absent for a new account on this machine.
    pub after: Option<TrustStatementHash>,
    /// The verified statements in chain order.
    pub statements: Vec<TrustStatement>,
}

impl TrustedSuffix {
    /// Append these changes to the caller's transaction. A different head or signed-in
    /// account makes the conditional insert affect no row, aborting the entire write.
    pub(in crate::machine) fn append_to(
        &self,
        writes: &mut Vec<WriteStatement>,
        origin: &SiteOrigin,
        user: UserId,
    ) {
        self.append(writes, origin, user, Some(user));
    }

    /// A rejoin selects pins before activating the account. The pin guard and this
    /// append require the same signed-out owner and exactly the retained head.
    pub(in crate::machine) fn append_rejoin(
        &mut self,
        writes: &mut Vec<WriteStatement>,
        account: &AccountSelection,
    ) {
        self.append(
            writes,
            &account.expected_relay_origin,
            account.expected_user_id,
            None,
        );
        if let Some(last) = self.statements.last() {
            self.after = Some(statement_hash(last));
            self.statements.clear();
        }
    }

    fn append(
        &self,
        writes: &mut Vec<WriteStatement>,
        origin: &SiteOrigin,
        user: UserId,
        owner: Option<UserId>,
    ) {
        let owner = owner.map(|id| id.text());
        let mut previous = self.after.clone();
        for statement in &self.statements {
            let hash = statement_hash(statement);
            let kind = serde_json::to_value(statement.kind())
                .expect("a statement kind serializes as text");
            let bytes =
                serde_json::to_vec(statement).expect("a verified statement serializes to JSON");
            writes.push(WriteStatement {
                sql: Cow::Borrowed(INSERT_STATEMENT),
                bindings: StatementBindings::Named(vec![
                    text_binding("@origin", origin.as_str()),
                    text_binding("@user", user.text().as_str()),
                    nullable_text_binding("@owner", owner.as_ref().map(UuidText::as_str)),
                    text_binding("@hash", hash.as_str()),
                    nullable_text_binding(
                        "@previous",
                        previous.as_ref().map(TrustStatementHash::as_str),
                    ),
                    text_binding("@kind", kind.as_str().expect("a statement kind is text")),
                    (Cow::Borrowed("@statement"), Value::Blob(bytes)),
                ]),
                expected_row_count: Some(1),
            });
            if let TrustStatement::MachineRenamed {
                machine_id, name, ..
            } = statement
            {
                writes.push(record_local_machine_rename(machine_id, name));
            }
            if let TrustStatement::DeviceRevoked { device_id, .. } = statement {
                writes.push(WriteStatement {
                    sql: Cow::Borrowed(
                        "DELETE FROM device_notification_settings
                           WHERE relay_origin = @origin AND user_id = @user AND device_id = @device",
                    ),
                    bindings: StatementBindings::Named(vec![
                        text_binding("@origin", origin.as_str()),
                        text_binding("@user", user.text().as_str()),
                        text_binding("@device", device_id.as_str()),
                    ]),
                    expected_row_count: None,
                });
            }
            previous = Some(hash);
        }
    }
}

impl MachineRegistry {
    /// A signed-out cause proves nothing. Only consider the latest retained account
    /// at the pinned issuer and its latest addition for this installation.
    pub async fn prior_enrollment(
        &self,
        origin: &SiteOrigin,
        keys: &MachinePublicKeys,
    ) -> Result<Option<PriorEnrollment>, TrustReadError> {
        let issuer = origin.clone();
        let retained = self
            .reads
            .read(ReadLength::Short, move |connection| {
                let user = connection
                    .query_row(
                        "SELECT t.user_id FROM trust_statements t JOIN hosted_account h
                         ON t.relay_origin = h.relay_origin
                         WHERE h.singleton = 1 AND h.user_id IS NULL
                         AND h.relay_origin = ?1 ORDER BY t.position DESC LIMIT 1",
                        [issuer.as_str()],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?;
                Ok::<_, TrustReadError>(user)
            })
            .await?;
        let Some(id) = retained else {
            return Ok(Some(PriorEnrollment {
                retained: None,
                machine_id: self.machine_id().clone(),
                keys: keys.clone(),
            }));
        };
        let user = UserId::new(&id).map_err(|_invalid| TrustReadError::Inconsistent)?;
        let history = self.read_trust(origin, user).await?;
        Ok(PriorEnrollment::from_history(
            origin,
            user,
            self.machine_id(),
            keys,
            &history,
        ))
    }

    /// Read only this account's retained statements, rejecting malformed rows or
    /// metadata. The service verifies the signatures together with any new suffix.
    pub async fn read_trust(
        &self,
        origin: &SiteOrigin,
        user: UserId,
    ) -> Result<Vec<TrustStatement>, TrustReadError> {
        let origin = origin.clone();
        self.reads
            .read(ReadLength::Long, move |connection| {
                let mut select = connection.prepare(
                    "SELECT statement_hash, previous_hash, kind, statement FROM trust_statements
                     WHERE relay_origin = ?1 AND user_id = ?2 ORDER BY position",
                )?;
                let mut rows = select.query([origin.as_str(), user.text().as_str()])?;
                let mut statements = Vec::new();
                let mut previous = None;
                while let Some(row) = rows.next()? {
                    let hash: String = row.get(0)?;
                    let link: Option<String> = row.get(1)?;
                    let kind: TrustStatementKind = text_column(row, 2, closed_word)?;
                    let bytes: Vec<u8> = row.get(3)?;
                    let statement: TrustStatement = serde_json::from_slice(&bytes)
                        .map_err(|_invalid| TrustReadError::Inconsistent)?;
                    if hash != statement_hash(&statement).as_str()
                        || previous != link
                        || statement.kind() != kind
                    {
                        return Err(TrustReadError::Inconsistent);
                    }
                    statements.push(statement);
                    previous = Some(hash);
                }
                Ok(statements)
            })
            .await
    }

    /// Keep a newly verified suffix on renewal. An intervening sign-out, changed
    /// account, changed head or storage failure refuses the write.
    pub async fn extend_trust(
        &self,
        origin: &SiteOrigin,
        user: UserId,
        trust: TrustedSuffix,
    ) -> Result<(), WriteError> {
        let mut writes = Vec::new();
        trust.append_to(&mut writes, origin, user);
        if !writes.is_empty() {
            self.writer.write(writes).await?;
        }
        Ok(())
    }
}
