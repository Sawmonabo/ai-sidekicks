//! A disconnected send may already have reached the provider. Reserve its key before
//! dispatch and attach the receipt to the same commit as the person's message.

use std::borrow::Cow;

use rusqlite::OptionalExtension as _;
use serde_json::json;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::cloud::{CloudTaskId, CloudTaskStartRequest, CloudTaskStartResponse};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::resolver::{credential_guard, current_account_guard};
use sidekicks_provider::cloud::store::CloudReadError;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::run::agent::lead_binding_guard;
use sidekicks_session::run::stored_leg::runtime_payer_guard;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column};
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::events::session::read::session_read_bound;

use super::{CloudMethods, changed_destination, internal};

/// Only a digest of the original request and caller is stored before a task exists.
pub(super) struct Submission {
    session: SessionId,
    key: ClientUuid,
    digest: String,
}

impl Submission {
    pub(super) fn new(
        request: &CloudTaskStartRequest,
        device: &DeviceId,
    ) -> Result<Self, HandlerError> {
        let digest = digest_canonical_json(&json!((device, request))).map_err(internal)?;
        Ok(Self {
            session: request.session_id,
            key: request.client_idempotency_key.clone(),
            digest: digest.as_str().to_owned(),
        })
    }

    /// Before reading today's account or installation, reconcile a reply lost after commit.
    pub(super) async fn prior(
        &self,
        methods: &CloudMethods,
    ) -> Result<Option<CloudTaskStartResponse>, HandlerError> {
        let session = self.session;
        let key = self.key.clone();
        let row = methods
            .poller
            .store
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, CloudReadError>(
                    reader
                        .prepare_cached(
                            "SELECT request_digest,task_id FROM cloud_submissions
                 WHERE session_id=? AND client_idempotency_key=?",
                        )?
                        .query_row([session.text().as_str(), key.as_str()], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                optional_text_column(row, 1, closed_word::<CloudTaskId>)?,
                            ))
                        })
                        .optional()?,
                )
            })
            .await
            .map_err(internal)?;
        let Some((original, task_id)) = row else {
            return Ok(None);
        };
        if original != self.digest {
            return Err(DomainError::new(
                "This send key belongs to another cloud message.",
                RefusalCode::ProviderUnavailable,
            )
            .into());
        }
        Ok(Some(CloudTaskStartResponse {
            task_id: task_id.ok_or_else(uncertain)?,
        }))
    }

    /// Only the first writer may dispatch. An overlapping caller can recover a committed
    /// receipt or learns that the outcome is still uncertain.
    pub(super) async fn reserve(
        &self,
        methods: &CloudMethods,
        payer: &RegisteredAccount,
    ) -> Result<Option<CloudTaskStartResponse>, HandlerError> {
        // Git and environment reads can outlast a move. Pin the selected account in the
        // same transaction as the claim, leaving the key unused when the payer changed.
        let lead = methods
            .matching_payer(self.session, payer)
            .await?
            .ok_or_else(changed_destination)?;
        if (methods.read_bound)(&self.session).is_some() {
            return Err(changed_destination());
        }
        let bound = session_read_bound(&*methods.read_bound, &self.session, None);
        let mut statements = vec![
            session_exists_statement(&self.session),
            lead_binding_guard(&self.session, lead.sequence, bound),
            runtime_payer_guard(
                &self.session,
                &lead.lead,
                bound,
                true,
                lead.binding
                    .as_ref()
                    .map(|leg| (&leg.id, &payer.account_id)),
            ),
            credential_guard(&payer.account_id, payer.credential_generation, false),
        ];
        if lead.payer().is_none() {
            statements.push(current_account_guard(&payer.account_id, &payer.provider));
        }
        statements.push(WriteStatement {
            sql: Cow::Borrowed(
                "INSERT INTO cloud_submissions (session_id,client_idempotency_key,request_digest)
                        VALUES (@session,@key,@digest)
                        ON CONFLICT (session_id,client_idempotency_key) DO NOTHING",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@session", self.session.text().as_str()),
                text_binding("@key", self.key.as_str()),
                text_binding("@digest", &self.digest),
            ]),
            expected_row_count: Some(1),
        });
        match methods.writer.write(statements).await {
            Ok(_) => Ok(None),
            Err(WriteError::Refused { .. }) => {
                let receipt = self.prior(methods).await?.ok_or_else(changed_destination)?;
                Ok(Some(receipt))
            }
            Err(error) => Err(internal(error)),
        }
    }

    /// The message and its reply always commit together.
    pub(super) fn receipt(&self, task: &CloudTaskId) -> WriteStatement {
        WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE cloud_submissions SET task_id=@task
                WHERE session_id=@session AND client_idempotency_key=@key
                  AND request_digest=@digest AND task_id IS NULL",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@task", task.as_str()),
                text_binding("@session", self.session.text().as_str()),
                text_binding("@key", self.key.as_str()),
                text_binding("@digest", &self.digest),
            ]),
            expected_row_count: Some(1),
        }
    }
}

fn uncertain() -> DomainError {
    DomainError::new(
        "The previous send is unconfirmed. Check the provider before starting a new cloud message.",
        RefusalCode::ProviderUnavailable,
    )
}
