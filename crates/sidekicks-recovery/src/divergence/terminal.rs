//! A finished lead can return with more history but has no live turn to
//! interrupt or finalize. Its original binding owns the comparison and answer.

use std::sync::Arc;

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_HANDLE_MAX_LEN;
use sidekicks_contracts::run::control::{
    AgentRunRecoveryRequestedPayload, AgentRunRecoveryStepsAddedPayload, RunRecoveryChoice,
    RunRecoveryQuestion, TerminalHistory,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::import::{ReturnRead, ReturnedConversation};
use sidekicks_provider::driver::record_reading::ConversationAnchor;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_session::create::import::ImportedLead;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::conversation_anchors::{
    ConversationRuns, RecoveryPrefix, read_conversation_anchors,
};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_session::run::stored_leg::{read_lead_binding_on, runtime_payer_guard};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::read::SessionEventReads;

use super::outcome::{append_unseen, unseen_ranges};
use super::{
    OpenQuestion, RecoveryDecisionError as Error, RecoveryDecisions, link_import, record_guard,
};

fn terminal_handle(value: String) -> Result<FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>, Error> {
    FreeFormText::new(value).map_err(|error| {
        tracing::debug!(
            error = &error as &(dyn std::error::Error + 'static),
            "the terminal history has an invalid tip or revision"
        );
        Error::Stale
    })
}

struct Desktop {
    session_id: SessionId,
    lead: SessionLead,
    leg: RuntimeBinding,
    anchors: Vec<ConversationAnchor>,
    prefix: RecoveryPrefix,
    head: i64,
}

impl Desktop {
    fn guard(&self) -> Vec<WriteStatement> {
        vec![
            runtime_payer_guard(
                &self.session_id,
                &self.lead,
                i64::MAX,
                true,
                Some((&self.leg.id, &self.leg.spawn_config.provider_account_id)),
            ),
            record_guard(self.session_id, &self.leg, self.head),
        ]
    }

    async fn compare(&self, driver: &dyn ProviderDriver) -> Result<ReturnedConversation, Error> {
        let history = driver
            .conversation_reader()
            .and_then(|reader| reader.returned_history())
            .ok_or(Error::Stale)?;
        let record = history
            .read_return(ReturnRead {
                session_id: self.session_id,
                binding: &self.leg,
                anchors: &self.anchors,
                previous: self.prefix.terminal_tip(),
            })
            .await?;
        if !matches!(
            driver.session_process_state(&self.session_id),
            SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop
        ) || driver
            .conversation_writer(self.session_id, &self.leg, WriterRead::Current)
            .await
            != ConversationWriter::Available
        {
            return Err(Error::Stale);
        }
        Ok(record)
    }

    fn question(record: &ReturnedConversation) -> Result<RunRecoveryQuestion, Error> {
        Ok(RunRecoveryQuestion::TerminalChanged {
            terminal_tip: terminal_handle(record.tip.clone())?,
            revision: terminal_handle(record.revision.clone())?,
            terminal_turns: SafeInt::new(record.turns.len() as u64).ok_or(Error::Stale)?,
        })
    }
}

impl RecoveryDecisions {
    async fn desktop_record(
        &self,
        session_id: SessionId,
        leg: RuntimeBinding,
        driver: Arc<dyn ProviderDriver>,
    ) -> Result<Option<Desktop>, Error> {
        let status = Arc::clone(&self.status);
        self.reads
            .read(ReadLength::Long, move |reader| {
                if status.read_damaged_from_sequence(&session_id).is_some() {
                    return Err(Error::Stale);
                }
                let snapshot = reader.unchecked_transaction()?;
                let reader = &snapshot;
                let events = SessionEventReads::new(reader, |_| None);
                let head = events.read_head(&session_id)?.ok_or(Error::Stale)?;
                let selected = read_lead_binding_on(
                    reader,
                    &session_id,
                    i64::MAX,
                    Some(&leg.provider_name),
                    true,
                )?
                .filter(|source| source.binding.as_ref() == Some(&leg))
                .ok_or(Error::Stale)?;
                let run = RunStateReader::new(reader)
                    .read_run(&leg.run_id)?
                    .filter(|run| run.session_id == session_id)
                    .ok_or(Error::Stale)?;
                if !run.state.is_terminal() {
                    // Live turns have the normal recovery path, including receipts and approvals.
                    return Ok(None);
                }
                driver.conversation_home(&leg).ok_or(Error::Stale)?;
                let owners = ConversationRuns::lead(reader, session_id, &leg.id, head)?;
                let (anchors, prefix) =
                    read_conversation_anchors(reader, &session_id, head, &owners, None)?;
                let mut lead = selected.lead;
                lead.binding.provider_name = leg.provider_name.clone();
                Ok(Some(Desktop {
                    session_id,
                    lead,
                    leg,
                    anchors,
                    prefix,
                    head,
                }))
            })
            .await
    }

    /// Called after the writer check, never by terminal discovery or a directory lookup.
    pub(crate) async fn return_history(
        &self,
        session_id: SessionId,
        leg: &RuntimeBinding,
        driver: Arc<dyn ProviderDriver>,
    ) -> Result<ConversationWriter, Error> {
        let run_id = leg.run_id;
        let _hold = match self.runs.try_acquire(run_id) {
            Ok(hold) => hold,
            // A recovery answer may be delivering its new brief. It can need
            // the caller's session hold and must not wait on itself.
            Err(wait) => {
                if self.open_question(session_id, run_id).await?.is_some() {
                    return Ok(ConversationWriter::Diverged);
                }
                wait.await
            }
        };
        let Some(desktop) = self
            .desktop_record(session_id, leg.clone(), Arc::clone(&driver))
            .await?
        else {
            return Ok(ConversationWriter::Available);
        };
        let pending = self.open_question(session_id, run_id).await?;
        if pending.as_ref().is_some_and(|question| {
            !matches!(
                question.payload.question,
                RunRecoveryQuestion::TerminalChanged { .. }
            )
        }) {
            return Ok(ConversationWriter::Diverged);
        }
        let record = desktop.compare(driver.as_ref()).await?;
        if pending.is_some()
            || !record.kept_previous
            || record.through != desktop.anchors.len()
            || (desktop.anchors.is_empty()
                && desktop.prefix.terminal_tip().is_none()
                && !record.turns.is_empty())
        {
            let question = Desktop::question(&record)?;
            if pending
                .as_ref()
                .is_none_or(|open| open.payload.question != question)
            {
                self.ask_terminal(&desktop, question).await?;
            }
            return Ok(ConversationWriter::Diverged);
        }
        self.import_turns(desktop, record, RunWriteCompanions::default())
            .await?;
        Ok(ConversationWriter::Available)
    }

    async fn ask_terminal(
        &self,
        desktop: &Desktop,
        question: RunRecoveryQuestion,
    ) -> Result<(), Error> {
        let session_id = desktop.session_id;
        let event = SessionEventDraft::of_session(
            session_id,
            &SessionEvent::AgentRunRecoveryRequested(AgentRunRecoveryRequestedPayload {
                session_id,
                run_id: desktop.leg.run_id,
                provider: desktop.leg.provider_name.clone(),
                subagent_id: None,
                undo_unavailable: None,
                question,
            }),
        )?;
        self.appender
            .append(
                event,
                SessionEventLinkage {
                    transactional_prelude: desktop.guard(),
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(())
    }

    /// Re-read both histories while the answer holds the original run. Neither
    /// choice changes a completed run or performs the terminal's actions again.
    pub(super) async fn resolve_terminal(
        &self,
        providers: &ProviderRegistry,
        open: &OpenQuestion,
        choice: RunRecoveryChoice,
        write: RunWriteCompanions,
    ) -> Result<(), Error> {
        let session_id = open.payload.session_id;
        let provider = open.payload.provider.clone();
        let driver = providers
            .lookup(&provider)
            .map_err(|error| Error::Provider(Box::new(error)))?;
        let run_id = open.payload.run_id;
        let leg = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let selected =
                    read_lead_binding_on(reader, &session_id, i64::MAX, Some(&provider), true)?;
                selected
                    .and_then(|source| source.binding)
                    .filter(|leg| leg.run_id == run_id)
                    .ok_or(Error::Stale)
            })
            .await?;
        if driver
            .conversation_writer(session_id, &leg, WriterRead::Current)
            .await
            != ConversationWriter::Available
        {
            return Err(Error::Stale);
        }
        let desktop = self
            .desktop_record(session_id, leg, Arc::clone(&driver))
            .await?
            .ok_or(Error::Stale)?;
        let record = desktop.compare(driver.as_ref()).await?;
        let question = Desktop::question(&record)?;
        if question != open.payload.question {
            self.ask_terminal(&desktop, question).await?;
            return Err(Error::Stale);
        }
        if choice == RunRecoveryChoice::ContinueProvider {
            self.import_turns(desktop, record, write).await?;
        }
        // A fresh hand-over is settled only after its own delivery receipt.
        Ok(())
    }

    async fn import_turns(
        &self,
        desktop: Desktop,
        record: ReturnedConversation,
        mut write: RunWriteCompanions,
    ) -> Result<(), Error> {
        let session_id = desktop.session_id;
        let run_id = desktop.leg.run_id;
        let provider = &desktop.leg.provider_name;
        let resolved = write.preceding_events.pop();
        let outside = desktop.anchors.get(record.through..).ok_or(Error::Stale)?;
        append_unseen(
            session_id,
            provider,
            &unseen_ranges(outside, &desktop.prefix),
            &mut write,
        )?;
        let mut appends: Vec<_> = write
            .preceding_events
            .into_iter()
            .map(|row| (row, SessionEventLinkage::default()))
            .collect();
        let lead = ImportedLead {
            session_id,
            agent_id: desktop.lead.agent_id,
            account: &desktop.leg.spawn_config.provider_account_id,
        };
        let start = appends.len();
        let count = record.turns.len();
        for turn in record.turns {
            lead.append_turn(turn, &mut appends)?;
        }
        if let Some(count) = SafeInt::<1>::new(count as u64) {
            let marker = SessionEventDraft::of_session(
                session_id,
                &SessionEvent::AgentRunRecoveryStepsAdded(AgentRunRecoveryStepsAddedPayload {
                    session_id,
                    run_id,
                    provider: provider.clone(),
                    count,
                    terminal: Some(TerminalHistory {
                        tip: terminal_handle(record.tip)?,
                        input: record.usage.input.and_then(SafeInt::new),
                        cache_read: record.usage.cached_input.and_then(SafeInt::new),
                        cache_write: record.usage.cache_write_input.and_then(SafeInt::new),
                        output: record.usage.output.and_then(SafeInt::new),
                    }),
                }),
            )?;
            appends.push((marker, SessionEventLinkage::default()));
            link_import(appends[start..].iter_mut().map(|(draft, _)| draft), None);
        }
        if let Some(answer) = resolved {
            appends.push((answer, SessionEventLinkage::default()));
        }
        if let Some((_, first)) = appends.first_mut() {
            let mut guards = desktop.guard();
            guards.extend(write.statements);
            guards.append(&mut first.transactional_prelude);
            first.transactional_prelude = guards;
            self.appender.append_together(appends).await?;
        }
        Ok(())
    }
}
