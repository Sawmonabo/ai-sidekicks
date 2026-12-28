//! Post a provider's lower-credit suggestion once, after its lead turn has settled.

use std::borrow::Cow;
use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::methods::ProviderUsageAccount;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::credential_guard;
use sidekicks_provider::port::run_host::{
    LowerCreditModel, LowerCreditModelOffer, RunHostError, UsageLead,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, run_statement, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use super::RunEngine;
use super::turns::guards::{TURN_END_TYPES_SQL, no_open_turn_statement};
use crate::queue_store::{NO_NEWER_CURRENT_LEAD_RUN_SQL, no_live_lead_run_statement};
use crate::run::agent::{SessionLead, lead_binding_guard, read_lead_revision};
use crate::run::stored_leg::runtime_payer_guard;

impl RunEngine {
    /// Check eligibility before the provider's lookup and again in the notice write.
    /// A competing turn or offer wins silently. Read, lookup and append failures propagate.
    pub(super) async fn post_lower_credit_model(
        &self,
        offer: LowerCreditModelOffer,
    ) -> Result<(), RunHostError> {
        if self.live_settings.borrow().lower_credit_model_dismissed {
            return Ok(());
        }
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &offer.session_id, None);
        let source = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                OfferSource::read(&snapshot, offer, bound)
            })
            .await?;
        let Some(OfferSource {
            offer,
            guards,
            generation,
            source_digest,
        }) = source
        else {
            return Ok(());
        };
        let LowerCreditModelOffer {
            session_id,
            run_id,
            provider_account_id,
            banner,
            is_current,
            lookup,
            ..
        } = offer;
        if self.live_settings.borrow().lower_credit_model_dismissed || !is_current() {
            return Ok(());
        }
        let Some(target) = lookup.await? else {
            return Ok(());
        };
        if target.credential_generation != generation {
            return Ok(());
        }
        let notice = SessionNotice::LowerCreditModelOffered {
            session_id,
            run_id,
            model_id: target.model_id,
            display_name: target.display_name,
            default_effort: target.default_effort,
            source_digest,
            inherited_from_parent: None,
        };
        let draft = SessionEventDraft::of_session(
            session_id,
            &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
        )?;
        let hold = SESSION_APPEND_LOCK.acquire(session_id).await;
        let visible = self
            .pool
            .read(ReadLength::Short, move |reader| {
                can_show(
                    reader,
                    &session_id,
                    &ProviderUsageAccount {
                        account_id: provider_account_id,
                        credential_generation: generation,
                    },
                    banner.as_ref(),
                    bound,
                )
                .map_err(RunHostError::from)
            })
            .await?;
        if !visible || self.live_settings.borrow().lower_credit_model_dismissed || !is_current() {
            return Ok(());
        }
        let guard_count = guards.len();
        match self.append(draft, guards, Vec::new(), Some(&hold)).await {
            Ok(_) => Ok(()),
            Err(error)
                if error
                    .refused_statement_index()
                    .is_some_and(|index| index < guard_count) =>
            {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
}

struct OfferSource {
    offer: LowerCreditModelOffer,
    guards: Vec<WriteStatement>,
    generation: CredentialGeneration,
    source_digest: Sha256Hex,
}

impl OfferSource {
    fn read(
        snapshot: &Connection,
        offer: LowerCreditModelOffer,
        bound: i64,
    ) -> Result<Option<Self>, RunHostError> {
        let LowerCreditModelOffer {
            session_id,
            run_id,
            binding_id,
            provider_account_id,
            current_model,
            ..
        } = &offer;
        let Some((lead, sequence)) = read_lead_revision(snapshot, session_id, bound)? else {
            return Ok(None);
        };
        if &lead.binding.model_id != current_model
            || lead
                .binding
                .provider_account_id
                .as_ref()
                .is_some_and(|id| id != provider_account_id)
        {
            return Ok(None);
        }
        let mut guards = vec![
            offer_guard(
                session_id,
                run_id,
                &lead.agent_id,
                binding_id,
                sequence,
                bound,
            ),
            no_live_lead_run_statement(session_id),
            no_open_turn_statement(run_id),
            runtime_payer_guard(
                session_id,
                &lead,
                bound,
                false,
                Some((binding_id, provider_account_id)),
            ),
        ];
        for guard in &guards {
            if Some(run_statement(snapshot, guard)?.row_count) != guard.expected_row_count {
                return Ok(None);
            }
        }
        let Some(account) = query_registered_account(snapshot, provider_account_id)? else {
            return Ok(None);
        };
        if account.provider != lead.binding.provider_name {
            return Ok(None);
        }
        let generation = account.credential_generation;
        if !can_show(
            snapshot,
            session_id,
            &ProviderUsageAccount {
                account_id: provider_account_id.clone(),
                credential_generation: generation,
            },
            offer.banner.as_ref(),
            bound,
        )? {
            return Ok(None);
        }
        guards.push(lead_binding_guard(session_id, sequence, bound));
        // The provider verifies the live sign-in during lookup. Its cached health can lag.
        guards.push(credential_guard(provider_account_id, generation, false));
        // The runtime may be replaced on resume. Keep the durable source of this offer
        // comparable without putting the account or its login generation in the transcript.
        let source_digest = source_digest(
            session_id,
            run_id,
            &lead,
            sequence,
            provider_account_id,
            generation,
        )?;
        Ok(Some(Self {
            offer,
            guards,
            generation,
            source_digest,
        }))
    }
}

fn can_show(
    reader: &Connection,
    session: &SessionId,
    account: &ProviderUsageAccount,
    banner: Option<&Sha256Hex>,
    bound: i64,
) -> rusqlite::Result<bool> {
    let current = match super::usage_notice::latest(reader, session, bound)? {
        Some((
            _,
            SessionNotice::UsageNoticeChanged {
                notice,
                inherited_from_parent: None,
                ..
            },
        )) => Some(notice),
        _ => None,
    };
    Ok(sidekicks_provider::port::run_host::allows_lower_credit(
        current.as_deref(),
        account,
        banner,
    ))
}

fn source_digest(
    session_id: &SessionId,
    run_id: &RunId,
    lead: &SessionLead,
    sequence: i64,
    provider_account_id: &ProviderAccountId,
    generation: CredentialGeneration,
) -> Result<Sha256Hex, RunHostError> {
    Ok(digest_canonical_json(&serde_json::json!({
        "sessionId": session_id,
        "runId": run_id,
        "agentId": lead.agent_id,
        "leadSequence": sequence,
        "modelId": lead.binding.model_id,
        "accountId": provider_account_id,
        "credentialGeneration": generation,
    }))?)
}

/// Recover the exact unanswered suggestion, including after a resume has replaced its
/// runtime handle. A new lead, payer or credential can never authorize an older offer.
pub(super) fn unanswered(
    reader: &Connection,
    source: &UsageLead,
    lead: &SessionLead,
    sequence: i64,
    bound: i64,
) -> Result<Option<LowerCreditModel>, RunHostError> {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT notice.payload FROM session_events AS notice
         WHERE notice.session_id = @session AND notice.type = '{posted}' AND {readable}
           AND CASE WHEN json_valid(notice.payload) THEN
             json_extract(notice.payload, '$.kind') IN \
                 ('lowerCreditModelOffered','lowerCreditModelAnswered')
             AND json_extract(notice.payload, '$.inheritedFromParent') IS NULL END
           AND NOT EXISTS (SELECT 1 FROM session_events AS undone
             WHERE undone.session_id = notice.session_id AND undone.type = '{rolled_back}'
               AND undone.run_id = notice.run_id AND undone.sequence > notice.sequence
               AND {readable_rollback})
         ORDER BY notice.sequence DESC LIMIT 1",
            rolled_back = SessionEventType::AgentRunRolledBack.as_str(),
            readable_rollback = readable_event_sql("undone"),
            posted = SessionEventType::SessionNoticePosted.as_str(),
            readable = readable_event_sql("notice"),
        )
    });
    let notice: Option<SessionNotice> = reader
        .prepare_cached(&SQL)?
        .query_row(
            named_params! {
                "@session": source.session_id.text().as_str(),
                "@read_bound": bound,
            },
            |row| text_column(row, 0, |text| serde_json::from_str(&text)),
        )
        .optional()?;
    let Some(SessionNotice::LowerCreditModelOffered {
        session_id,
        run_id,
        model_id,
        display_name,
        default_effort,
        source_digest: original,
        ..
    }) = notice
    else {
        return Ok(None);
    };
    let generation = source.account.credential_generation;
    if session_id != source.session_id
        || source.offer.as_ref() != Some(&original)
        || source_digest(
            &session_id,
            &run_id,
            lead,
            sequence,
            &source.account.account_id,
            generation,
        )? != original
    {
        return Ok(None);
    }
    Ok(Some(LowerCreditModel {
        credential_generation: generation,
        model_id,
        display_name,
        default_effort,
    }))
}

// The latest turn must have a real provider end on this lead revision. A rollback, a move
// already in progress or an earlier offer in this session rules out posting the suggestion.
fn offer_guard(
    session_id: &SessionId,
    run_id: &RunId,
    agent_id: &AgentId,
    binding_id: &RuntimeBindingId,
    sequence: i64,
    bound: i64,
) -> WriteStatement {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT 1 FROM runs
               JOIN sessions AS session ON session.id = runs.session_id
               JOIN agents AS agent ON agent.session_id = session.id AND agent.id = @agent
               JOIN runtime_bindings AS leg ON leg.run_id = runs.run_id AND leg.id = @binding
              WHERE runs.session_id = @session_id AND runs.run_id = @run_id
                AND runs.parent_run_id IS NULL AND {current}
                AND session.state = '{active}' AND agent.pending_switch IS NULL
                AND (SELECT CASE WHEN json_valid(ended.payload) THEN
                            (runs.state = '{completed}' AND ended.type = '{turn_completed}')
                         OR (runs.state = '{failed}' AND ended.type = '{turn_failed}'
                             AND json_extract(ended.payload, '$.origin') = 'provider') END
                       FROM session_events AS ended
                      WHERE ended.session_id = @session_id AND ended.run_id = @run_id
                        AND ended.sequence >= @sequence AND {readable_end}
                        AND ended.type IN ({ends}, '{started}', '{rollback}')
                      ORDER BY ended.sequence DESC LIMIT 1)
                AND NOT EXISTS (
                    SELECT 1 FROM session_events AS prior
                     WHERE prior.session_id = @session_id AND prior.type = '{notice}'
                       AND {readable_notice}
                       AND CASE WHEN json_valid(prior.payload) THEN
                           json_extract(prior.payload, '$.kind') = 'lowerCreditModelOffered'
                           AND json_extract(prior.payload, '$.inheritedFromParent') IS NULL END)",
            current = *NO_NEWER_CURRENT_LEAD_RUN_SQL,
            completed = <&'static str>::from(RunState::Completed),
            failed = <&'static str>::from(RunState::Failed),
            active = <&'static str>::from(SessionState::Active),
            turn_completed = SessionEventType::AgentTurnCompleted.as_str(),
            turn_failed = SessionEventType::AgentTurnFailed.as_str(),
            readable_end = readable_event_sql("ended"),
            readable_notice = readable_event_sql("prior"),
            ends = *TURN_END_TYPES_SQL,
            started = SessionEventType::AgentTurnStarted.as_str(),
            rollback = SessionEventType::AgentRunRolledBack.as_str(),
            notice = SessionEventType::SessionNoticePosted.as_str(),
        )
    });
    WriteStatement {
        sql: Cow::Borrowed(&SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@session_id", session_id.text().as_str()),
            text_binding("@run_id", run_id.text().as_str()),
            text_binding("@agent", agent_id.text().as_str()),
            text_binding("@binding", binding_id.as_str()),
            ("@sequence".into(), sequence.into()),
            ("@read_bound".into(), bound.into()),
        ]),
        expected_row_count: Some(1),
    }
}
