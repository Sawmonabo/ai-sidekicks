//! Keep the session's temporary model and its card on the same log as the lead selection.
//! A provider request never holds the session append lock.

use std::borrow::Cow;
use std::sync::LazyLock;

use crate::run::read::RunStateReader;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::machine::settings::LastLeadModel;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::usage::{LowerCreditChoice, UsagePhase};
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::resolver::credential_guard;
use sidekicks_provider::port::run_host::{RunHostError, UsageLead, UsageReading, UsageWrite};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, run_statement, text_binding,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_store::events::session::appender::SessionEventDraft;
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};

use super::RunEngine;
use super::errors::RunEngineError;
use crate::budget::spend::unpriced_permission_checks;
use crate::queue_store::no_live_lead_run_statement;
use crate::run::agent::{SessionLead, lead_binding_guard, read_lead_revision};
use crate::run::stored_leg::runtime_payer_guard;

impl RunEngine {
    /// Two processes can lose the same session's cost feed. Record only the first
    /// notice, even when a process is replaced or the session is reopened.
    pub(crate) async fn record_unpriced_checks(
        &self,
        session: SessionId,
    ) -> Result<FreeFormText<EVENT_FIELD_MAX_LEN>, RunEngineError> {
        let hold = SESSION_APPEND_LOCK.acquire(session).await;
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session, None);
        let previous = self
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, RunEngineError>(unpriced_permission_checks(reader, session, bound)?)
            })
            .await?;
        if let Some(id) = previous {
            return Ok(id);
        }
        let draft = notice_draft(
            session,
            SessionNotice::UnpricedPermissionChecks {
                session_id: session,
            },
        )?;
        Ok(self
            .append(draft, Vec::new(), Vec::new(), Some(&hold))
            .await?
            .id)
    }

    /// Read the notice for this payer and idle runtime. Publish only against that exact
    /// snapshot. The actor keeps its send and payer holds through the resulting append.
    pub(super) async fn session_usage_notice(
        &self,
        source: UsageLead,
        change: Option<UsageWrite>,
    ) -> Result<Option<UsageReading>, RunHostError> {
        let session = source.session_id;
        let offer = source.offer.clone();
        let hold = if change.is_some() {
            Some(SESSION_APPEND_LOCK.acquire(session).await)
        } else {
            None
        };
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session, None);
        let account = source.account.clone();
        let current = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                Current::read(&snapshot, &source, bound)
            })
            .await?;
        let Some(Current {
            lead,
            mut state,
            guards,
        }) = current
        else {
            return Ok(None);
        };
        if offer.is_some() && self.live_settings.borrow().lower_credit_model_dismissed {
            return Ok(None);
        }
        let mut preceding = Vec::new();
        let updates_notice = matches!(&change, Some(UsageWrite::Notice { .. }));
        let mut moved = false;
        let draft = match change {
            None => return Ok(Some(state)),
            Some(UsageWrite::Keep { never_again }) => {
                let Some(source_digest) = offer else {
                    return Ok(None);
                };
                state.offer = None;
                notice_draft(
                    session,
                    SessionNotice::LowerCreditModelAnswered {
                        session_id: session,
                        source_digest,
                        choice: if never_again {
                            LowerCreditChoice::Never
                        } else {
                            LowerCreditChoice::Keep
                        },
                    },
                )?
            }
            Some(UsageWrite::Notice {
                lead_revision,
                notice_revision,
                notice,
                switched,
            }) => {
                if state.lead_revision != lead_revision
                    || state.notice_revision != notice_revision
                    || account != notice.account
                {
                    return Ok(None);
                }
                if let Some((target, receipt)) = switched {
                    if target.provider_name != lead.binding.provider_name {
                        return Ok(None);
                    }
                    let event = lead.provider_selection_change(
                        session,
                        account.account_id,
                        self.machine_device_id.clone(),
                        &target,
                    );
                    let settled = if state
                        .notice
                        .as_ref()
                        .and_then(|prior| prior.route.as_ref())
                        .is_some_and(|route| route.phase == UsagePhase::Accepting)
                    {
                        SessionNotice::LowerCreditModelAnswered {
                            session_id: session,
                            source_digest: notice.occurrence.clone(),
                            choice: LowerCreditChoice::Switch,
                        }
                    } else {
                        SessionNotice::UsageModelSwitched {
                            session_id: session,
                            switched: receipt,
                        }
                    };
                    preceding.push(notice_draft(session, settled)?);
                    preceding.push(SessionEventDraft::of_session(session, &event)?);
                    state.selected = target;
                    moved = true;
                }
                state.notice = Some(*notice.clone());
                notice_draft(
                    session,
                    SessionNotice::UsageNoticeChanged {
                        session_id: session,
                        notice,
                        inherited_from_parent: None,
                    },
                )?
            }
        };
        let guard_count = guards.len();
        let receipt = match self.append(draft, guards, preceding, hold.as_ref()).await {
            Ok(receipt) => receipt,
            Err(error)
                if error
                    .refused_statement_index()
                    .is_some_and(|index| index < guard_count) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let sequence = i64::try_from(receipt.sequence.get())?;
        if moved {
            state.lead_revision = sequence - 1;
        }
        if updates_notice {
            state.notice_revision = Some(sequence);
        }
        Ok(Some(state))
    }
}

fn notice_draft(
    session: SessionId,
    notice: SessionNotice,
) -> Result<SessionEventDraft, RunEngineError> {
    Ok(SessionEventDraft::of_session(
        session,
        &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
    )?)
}

struct Current {
    lead: SessionLead,
    state: UsageReading,
    guards: Vec<WriteStatement>,
}

impl Current {
    fn read(
        reader: &Connection,
        source: &UsageLead,
        bound: i64,
    ) -> Result<Option<Self>, RunHostError> {
        let session = &source.session_id;
        let account = &source.account;
        let Some((lead, sequence)) = read_lead_revision(reader, session, bound)? else {
            return Ok(None);
        };
        if lead
            .binding
            .provider_account_id
            .as_ref()
            .is_some_and(|pinned| pinned != &account.account_id)
        {
            return Ok(None);
        }
        let guards = vec![
            eligible(source, &lead),
            lead_binding_guard(session, sequence, bound),
            no_live_lead_run_statement(session),
            credential_guard(&account.account_id, account.credential_generation, false),
            runtime_payer_guard(
                session,
                &lead,
                bound,
                false,
                Some((&source.binding_id, &account.account_id)),
            ),
        ];
        for guard in &guards {
            if Some(run_statement(reader, guard)?.row_count) != guard.expected_row_count {
                return Ok(None);
            }
        }
        let row = latest(reader, session, bound)?;
        let mut state = UsageReading {
            selected: LastLeadModel::from(&lead.binding),
            lead_revision: sequence,
            notice: None,
            notice_revision: None,
            offer: None,
        };
        if let Some((revision, payload)) = row {
            let SessionNotice::UsageNoticeChanged {
                mut notice,
                inherited_from_parent,
                ..
            } = payload
            else {
                return Ok(None);
            };
            if inherited_from_parent.is_some() {
                // A copied card can never authorize an action. Only an already installed
                // route on this same login and selected model can keep its return target.
                notice.card = None;
                notice.route = notice.route.take().filter(|route| {
                    route.phase == UsagePhase::Temporary
                        && notice.account == *account
                        && route.temporary.model_id == state.selected.model_id
                });
            }
            if inherited_from_parent.is_none() || notice.route.is_some() {
                state.notice = Some(*notice);
                state.notice_revision = Some(revision);
            }
        }
        if source.offer.is_some() {
            if state.notice.as_ref().is_some_and(|notice| {
                notice.account == *account && (notice.card.is_some() || notice.route.is_some())
            }) {
                return Ok(None);
            }
            let Some(offer) =
                super::lower_credit::unanswered(reader, source, &lead, sequence, bound)?
            else {
                return Ok(None);
            };
            state.offer = Some(offer);
        }
        Ok(Some(Self {
            lead,
            state,
            guards,
        }))
    }
}

pub(super) fn latest(
    reader: &Connection,
    session: &SessionId,
    bound: i64,
) -> rusqlite::Result<Option<(i64, SessionNotice)>> {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "SELECT notice.sequence, notice.payload FROM session_events AS notice
            WHERE notice.session_id = @session AND notice.type = '{posted}'
              AND {readable_notice}
              AND CASE WHEN json_valid(notice.payload) THEN
                     json_extract(notice.payload, '$.kind') = 'usageNoticeChanged' END
            ORDER BY notice.sequence DESC LIMIT 1",
            posted = SessionEventType::SessionNoticePosted.as_str(),
            readable_notice = readable_event_sql("notice"),
        )
    });
    reader
        .prepare_cached(&SQL)?
        .query_row(
            named_params! {"@session":session.text().as_str(),"@read_bound":bound},
            |row| {
                Ok((
                    row.get(0)?,
                    text_column(row, 1, |text| serde_json::from_str(&text))?,
                ))
            },
        )
        .optional()
}

/// A dismissible card ends with the next actual lead turn, never a queued message,
/// a failed opening or an independent helper turn. The return target stays in the log.
pub(super) fn settle_at_turn(
    reader: &Connection,
    session: SessionId,
    run: &RunId,
    bound: i64,
) -> Result<Option<SessionEventDraft>, RunEngineError> {
    let Some((
        _,
        SessionNotice::UsageNoticeChanged {
            mut notice,
            inherited_from_parent: None,
            ..
        },
    )) = latest(reader, &session, bound)?
    else {
        return Ok(None);
    };
    if !notice
        .card
        .as_ref()
        .is_some_and(|card| card.dismiss_on_turn)
        || !RunStateReader::new(reader)
            .read_run_parentage(run)?
            .is_some_and(|source| source.parent_run_id.is_none())
    {
        return Ok(None);
    }
    notice.card = None;
    notice_draft(
        session,
        SessionNotice::UsageNoticeChanged {
            session_id: session,
            notice,
            inherited_from_parent: None,
        },
    )
    .map(Some)
}

fn eligible(source: &UsageLead, lead: &SessionLead) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "SELECT 1 FROM sessions JOIN agents ON agents.session_id = sessions.id
            WHERE sessions.id = @session AND agents.id = @agent AND sessions.state = @active
              AND agents.pending_switch IS NULL",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", source.session_id.text().as_str()),
            text_binding("@agent", lead.agent_id.text().as_str()),
            text_binding("@active", <&'static str>::from(SessionState::Active)),
        ]),
        expected_row_count: Some(1),
    }
}
