//! A recovery brief is the first message of a fresh lead conversation. Its original question
//! identifies that one physical send through interruption, refusal and a lost provider reply.

use std::error::Error;

use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::control::RunRecoveryChoice;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::left_conversations::{
    ConversationStore, LeftConversation, compose_left_conversation_insert,
};
use sidekicks_provider::runtime_binding::store::{
    CreateRuntimeBindingInput, RuntimeBinding, RuntimeBindingStoreError, StoredBindingIdInvalid,
    compose_binding_insert, read_binding,
};
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::read::RunStateReader;
use sidekicks_session::run::recovery::RecoveryRequest;
use sidekicks_session::run::stored_leg::runtime_payer_guard;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::appender::SessionEventLinkage;

use super::ProviderSessions;
use super::errors::ProviderSessionError;
use crate::agent_switch::opening_received;

type Failure = Box<dyn Error + Send + Sync>;

/// The held request and the original, pre-interruption leg from which the brief was read.
#[derive(Clone)]
pub struct RecoveryHandOver {
    /// The question that the person answered.
    pub request: RecoveryRequest,
    /// The exact answer and device.
    pub digest: Sha256Hex,
    /// The original conversation. Never reopen it for the brief.
    pub source: RuntimeBinding,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pending {
    request: RecoveryRequest,
    digest: Sha256Hex,
    source: RuntimeBindingId,
    // The runtime binding can be rebound in place. Such a replacement can never prove absence.
    conversations: Sha256Hex,
    sending: bool,
}

// Both native records are in the original session's fixed execution place.
// Bind their payer and actual store without adding paths or provider handles to the receipt.
fn conversations(source: &RuntimeBinding, target: &RuntimeBinding) -> Result<Sha256Hex, Failure> {
    let identity = |leg: &RuntimeBinding| -> Result<_, Failure> {
        let account = &leg.spawn_config.provider_account_id;
        let home = match ConversationStore::read(account, &leg.runtime_metadata)? {
            ConversationStore::Named(home) => Some(home),
            ConversationStore::Account(_) => None,
        };
        let native = leg
            .resume_handle
            .as_ref()
            .ok_or("The conversation is missing.")?;
        Ok(serde_json::to_value((
            &leg.provider_name,
            account,
            home,
            native,
        ))?)
    };
    Ok(digest_canonical_json(&serde_json::Value::Array(vec![
        identity(source)?,
        identity(target)?,
    ]))?)
}

struct Destination {
    pending: Pending,
    leg: RuntimeBinding,
}

impl Destination {
    fn change(&self, next: Option<bool>) -> Result<WriteStatement, Failure> {
        let prior = serde_json::to_string(&self.pending)?;
        let replacement = next
            .map(|sending| {
                serde_json::to_string(&Pending {
                    sending,
                    ..self.pending.clone()
                })
            })
            .transpose()?;
        Ok(WriteStatement {
            sql: "UPDATE runtime_bindings SET recovery_hand_over=?
                    WHERE id=? AND resume_handle=? AND recovery_hand_over=?"
                .into(),
            bindings: StatementBindings::Positional(vec![
                replacement.into(),
                self.leg.id.as_str().to_owned().into(),
                self.leg.resume_handle.clone().into(),
                prior.into(),
            ]),
            expected_row_count: Some(1),
        })
    }

    fn guard(&self, lead: &SessionLead) -> WriteStatement {
        runtime_payer_guard(
            &self.pending.request.session_id,
            lead,
            i64::MAX,
            true,
            Some((&self.leg.id, &self.leg.spawn_config.provider_account_id)),
        )
    }
}

const PENDING: &str = "SELECT b.id, b.recovery_hand_over FROM runtime_bindings b
    JOIN runs r ON r.run_id=b.run_id
    WHERE b.recovery_hand_over IS NOT NULL AND r.session_id=?";

/// Also visit sessions whose new turn ended before the answer was committed.
pub fn pending_sessions(reader: &Connection) -> rusqlite::Result<Vec<SessionId>> {
    reader
        .prepare_cached(
            "SELECT DISTINCT r.session_id FROM runtime_bindings b
                           JOIN runs r ON r.run_id=b.run_id
                           WHERE b.recovery_hand_over IS NOT NULL",
        )?
        .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?
        .collect()
}

impl ProviderSessions {
    /// Save the unanswered question and the unused destination in the same write.
    pub(super) async fn record_recovery_destination(
        &self,
        session_id: SessionId,
        lead: &SessionLead,
        claim: &RecoveryHandOver,
        input: CreateRuntimeBindingInput,
    ) -> Result<(), ProviderSessionError> {
        let source = &claim.source;
        let (insert, leg) = compose_binding_insert(input)?;
        let account = &source.spawn_config.provider_account_id;
        if source.run_id != claim.request.run_id
            || claim.request.session_id != session_id
            || source.provider_name != leg.provider_name
            || account != &leg.spawn_config.provider_account_id
            || source.resume_handle.is_none()
            || source.resume_handle == leg.resume_handle
        {
            return Err(ProviderSessionError::NoConversation { session_id });
        }
        let pending = Pending {
            request: claim.request.clone(),
            digest: claim.digest.clone(),
            source: source.id.clone(),
            conversations: conversations(source, &leg).map_err(DriverError::Internal)?,
            sending: false,
        };
        let marker = serde_json::to_string(&pending)
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        self.deps
            .writer
            .write(vec![
                claim.request.guard(),
                runtime_payer_guard(
                    &session_id,
                    lead,
                    i64::MAX,
                    true,
                    Some((&source.id, account)),
                ),
                insert,
                WriteStatement {
                    sql: "UPDATE runtime_bindings SET recovery_hand_over=? WHERE id=?
                  AND NOT EXISTS (SELECT 1 FROM runtime_bindings b JOIN runs r ON r.run_id=b.run_id
                      WHERE b.recovery_hand_over IS NOT NULL AND r.session_id=?)
                  AND EXISTS (SELECT 1 FROM runtime_bindings WHERE id=? AND resume_handle=?)"
                        .into(),
                    bindings: StatementBindings::Positional(vec![
                        marker.into(),
                        leg.id.as_str().to_owned().into(),
                        session_id.text().as_str().to_owned().into(),
                        source.id.as_str().to_owned().into(),
                        source.resume_handle.clone().into(),
                    ]),
                    expected_row_count: Some(1),
                },
            ])
            .await
            .map_err(RuntimeBindingStoreError::from)?;
        Ok(())
    }

    /// No independent desktop continuation may take the unconfirmed leg.
    pub(super) async fn hand_over_pending(
        &self,
        session_id: SessionId,
    ) -> Result<bool, ProviderSessionError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                super::ownership::require_local(reader, session_id)?;
                Ok::<_, ProviderSessionError>(
                    reader
                        .prepare_cached(PENDING)?
                        .exists([session_id.text().as_str()])?,
                )
            })
            .await
    }

    async fn destination(&self, session_id: SessionId) -> Result<Option<Destination>, Failure> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some((id, pending)) = snapshot
                    .prepare_cached(PENDING)?
                    .query_row([session_id.text().as_str()], |row| {
                        Ok((
                            text_column(row, 0, |text| {
                                RuntimeBindingId::new(text).ok_or(StoredBindingIdInvalid)
                            })?,
                            text_column(row, 1, |text| serde_json::from_str::<Pending>(&text))?,
                        ))
                    })
                    .optional()?
                else {
                    return Ok(None);
                };
                let leg = read_binding(&snapshot, &id)?.ok_or("The destination is missing.")?;
                let source = read_binding(&snapshot, &pending.source)?
                    .ok_or("The original conversation is missing.")?;
                if pending.request.session_id != session_id
                    || pending.request.run_id != source.run_id
                    || leg.provider_name != source.provider_name
                    || conversations(&source, &leg)? != pending.conversations
                    || source.spawn_config.provider_account_id
                        != leg.spawn_config.provider_account_id
                    || source.resume_handle == leg.resume_handle
                {
                    return Err("The recovery conversation changed.".into());
                }
                Ok(Some(Destination { pending, leg }))
            })
            .await
    }

    async fn selected_destination(
        &self,
        request: &RecoveryRequest,
        binding: &RuntimeBindingId,
    ) -> Result<Destination, Failure> {
        self.destination(request.session_id)
            .await?
            .filter(|target| target.pending.request == *request && target.leg.id == *binding)
            .ok_or_else(|| "The session moved before the brief could be sent.".into())
    }

    // Selection and receipt reads share the session transition hold with change and close.
    async fn check_destination(
        &self,
        destination: &Destination,
        check_writer: bool,
    ) -> Result<SessionLead, Failure> {
        let session_id = destination.pending.request.session_id;
        let leg = &destination.leg;
        let (lead, current) = self
            .read_resume_source(session_id, None)
            .await?
            .ok_or("The destination is missing.")?;
        if current.id != leg.id
            || current.resume_handle != leg.resume_handle
            || current.spawn_config.provider_account_id != leg.spawn_config.provider_account_id
            || self
                .opened_provider(session_id)
                .is_some_and(|opened| opened != leg.provider_name)
        {
            return Err("The recovery destination changed.".into());
        }
        if check_writer {
            self.deps
                .providers
                .lookup(&leg.provider_name)?
                .require_leg_writer(session_id, &current, WriterRead::Current)
                .await?;
        }
        Ok(lead)
    }

    async fn received(&self, destination: &Destination) -> Result<bool, Failure> {
        let request = &destination.pending.request;
        let driver = self.deps.providers.lookup(&destination.leg.provider_name)?;
        Ok(opening_received(
            driver.as_ref(),
            request.session_id,
            destination.leg.run_id,
            request.message_id()?,
        )
        .await?)
    }

    /// Look up a lost reply against the same binding before the brief coordinator can retry.
    pub(crate) async fn hand_over_received(
        &self,
        request: &RecoveryRequest,
        binding: &RuntimeBindingId,
    ) -> Result<bool, Failure> {
        let session_id = request.session_id;
        let _hold = self.try_hold_existing(session_id).await?;
        self.refuse_stopping(session_id)?;
        let destination = self.selected_destination(request, binding).await?;
        self.check_destination(&destination, true).await?;
        self.received(&destination).await
    }

    /// Cross the dispatch boundary only for the exact fresh leg. Only a definite
    /// refusal can disarm it without a receipt read.
    pub(crate) async fn hand_over_dispatch(
        &self,
        request: &RecoveryRequest,
        binding: &RuntimeBindingId,
        sending: bool,
    ) -> Result<(), Failure> {
        let _hold = self.try_hold_existing(request.session_id).await?;
        if sending {
            self.refuse_stopping(request.session_id)?;
        }
        let destination = self.selected_destination(request, binding).await?;
        let lead = self.check_destination(&destination, sending).await?;
        self.deps
            .writer
            .write(vec![
                request.guard(),
                destination.guard(&lead),
                destination.change(Some(sending))?,
            ])
            .await?;
        Ok(())
    }

    /// Commit the answer only after acknowledgement of this message, or its exact native receipt.
    async fn accepted(&self, destination: &Destination) -> Result<(), Failure> {
        let request = &destination.pending.request;
        if !destination.pending.sending {
            return Err("The brief was never sent.".into());
        }
        self.deps
            .appender
            .append(
                request.resolved(RunRecoveryChoice::HandOver)?,
                SessionEventLinkage {
                    transactional_prelude: vec![request.guard(), destination.change(None)?],
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(())
    }

    /// The live driver acknowledged this request. Leave a failed write recoverable.
    pub async fn hand_over_sent(
        &self,
        request: &RecoveryRequest,
        digest: &Sha256Hex,
    ) -> Result<(), Failure> {
        let destination = self
            .destination(request.session_id)
            .await?
            .filter(|target| target.pending.request == *request && target.pending.digest == *digest)
            .ok_or("The recovery answer changed.")?;
        self.accepted(&destination).await
    }

    /// Check an interrupted opening before resending. An unknown answer leaves the question
    /// and destination untouched. Startup can settle a receipt but can never initiate a send.
    pub async fn reconcile_hand_over(
        &self,
        session_id: SessionId,
        retry: Option<(&RecoveryRequest, &Sha256Hex)>,
    ) -> Result<Option<RunId>, Failure> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        let Some(destination) = self.destination(session_id).await? else {
            return Ok(None);
        };
        self.refuse_stopping(session_id)?;
        self.refuse_ended(session_id).await?;
        let pending = &destination.pending;
        let request = &pending.request;
        if retry.is_some_and(|(position, digest)| request != position || pending.digest != *digest)
        {
            return Err("A different recovery answer is awaiting confirmation.".into());
        }
        let leg = &destination.leg;
        let lead = self.check_destination(&destination, true).await?;
        if pending.sending && self.received(&destination).await? {
            self.accepted(&destination).await?;
            return Ok(Some(request.run_id));
        }
        // Never switch back from another turn or infer its absence from a different binding.
        let run_id = leg.run_id;
        let ended = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, Failure>(
                    RunStateReader::new(reader)
                        .read_run(&run_id)?
                        .is_some_and(|run| run.session_id == session_id && run.state.is_terminal()),
                )
            })
            .await?;
        if !ended {
            return Err("The destination is still in use.".into());
        }
        if self.opened_provider(session_id).is_some() {
            self.close_moved_process(session_id, &leg.provider_name)
                .await?;
        }
        let stamp = WireInstant::now();
        let left = LeftConversation {
            session_id,
            provider_account_id: leg.spawn_config.provider_account_id.clone(),
            conversation_id: leg
                .resume_handle
                .clone()
                .ok_or("The destination is missing.")?,
            runtime_metadata: leg.runtime_metadata.clone(),
        };
        self.deps
            .writer
            .write(vec![
                request.guard(),
                destination.guard(&lead),
                destination.change(None)?,
                WriteStatement {
                    sql: "UPDATE runtime_bindings SET resume_handle=NULL,updated_at=?
                     WHERE id=? AND updated_at=? AND resume_handle=?"
                        .into(),
                    bindings: StatementBindings::Positional(vec![
                        stamp.as_str().to_owned().into(),
                        leg.id.as_str().to_owned().into(),
                        leg.updated_at.clone().into(),
                        leg.resume_handle.clone().into(),
                    ]),
                    expected_row_count: Some(1),
                },
                compose_left_conversation_insert(&leg.id, stamp.as_str(), &left),
            ])
            .await?;
        Ok(None)
    }
}
