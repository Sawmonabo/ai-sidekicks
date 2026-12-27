//! The notices and the spoken transcript are ordinary session events. Audio and peer
//! descriptions never enter the log. Only the duration and its price need a separate record.

use std::borrow::Cow;
use std::error::Error;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::BoxFuture;
use rusqlite::named_params;
use sidekicks_contracts::event::declared_variants::{AgentOutputPayload, VoiceAgentOutputPayload};
use sidekicks_contracts::event::envelope::HydratedSessionEventContent;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::{MessageText, UserMessageSentPayload};
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::voice::MessageOrigin;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::pricing::quote::quote_call;
use sidekicks_provider::pricing::store::HeldPriceList;
use sidekicks_provider::voice::call::{CallLog, Utterance, estimated_tokens};
use sidekicks_session::auto_title::message_first_words;
use sidekicks_session::idle_sleep::SleepHold;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::events::session::read::{SessionEventReads, readable_event_sql};

use super::{VoiceMethods, internal};
use crate::orchestration::budget_accountant::limits::LimitChanges;

type Failure = Box<dyn Error + Send + Sync>;

/// A stored change in voice selection, also used for the last session after a crash.
pub(super) fn notice(
    session: SessionId,
    notice: SessionNotice,
) -> Result<(SessionEventDraft, SessionEventLinkage), HandlerError> {
    Ok((
        SessionEventDraft::of_session(
            session,
            &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
        )
        .map_err(internal)?,
        SessionEventLinkage::default(),
    ))
}

impl VoiceMethods {
    /// A restart begins with voice off. Only sessions whose last voice notice was a start need
    /// an end. A deleted session has no log and a closed session cannot take another notice.
    pub(crate) async fn settle_previous(&self) -> Result<(), HandlerError> {
        let damage = Arc::clone(&self.sources.read_damaged_from_sequence);
        let sessions = self
            .sources
            .pool
            .read(ReadLength::Short, move |reader| {
                let mut statement = reader.prepare(
                    "SELECT event.session_id FROM session_events AS event
                JOIN sessions ON sessions.id = event.session_id
                WHERE type='session.notice.posted' AND CASE WHEN json_valid(payload) THEN
                json_extract(payload,'$.kind') IN ('voiceStarted','voiceEnded') END
                AND sessions.state NOT IN ('closed','purgeRequested')
                GROUP BY event.session_id HAVING max(event.sequence) IS NOT NULL
                AND json_extract(event.payload,'$.kind')='voiceStarted'",
                )?;
                let sessions = statement
                    .query_map([], |row| text_column(row, 0, |id| SessionId::new(&id)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok::<_, Failure>(
                    sessions
                        .into_iter()
                        .filter(|id| damage(id).is_none())
                        .collect::<Vec<_>>(),
                )
            })
            .await
            .map_err(internal)?;
        for session_id in sessions {
            let (draft, linkage) = notice(session_id, SessionNotice::VoiceEnded { session_id })?;
            self.appender
                .append(draft, linkage)
                .await
                .map_err(internal)?;
        }
        Ok(())
    }

    pub(super) async fn initial_items(
        &self,
        session: SessionId,
    ) -> Result<Vec<Utterance>, HandlerError> {
        const MAX_TOKENS: usize = 8_192;
        static SPOKEN: LazyLock<String> = LazyLock::new(|| {
            format!(
                "SELECT sequence FROM session_events AS event
            WHERE session_id=@session AND type IN ('user.message.sent','agent.message.sent')
            AND {} AND json_extract(payload,'$.origin')='voice' ORDER BY sequence DESC",
                readable_event_sql("event")
            )
        });
        let damage = Arc::clone(&self.sources.read_damaged_from_sequence);
        self.sources
            .pool
            .read(ReadLength::Short, move |reader| {
                let reads = SessionEventReads::new(reader, damage.as_ref());
                let _snapshot = reads.snapshot()?;
                let mut statement = reader.prepare_cached(&SPOKEN)?;
                let mut rows = statement.query(named_params! {
                    "@session": session.text().as_str(),
                    "@read_bound": reads.read_bound(&session, None),
                })?;
                let mut items = Vec::new();
                let mut budget = MAX_TOKENS;
                while items.len() < 128
                    && let Some(row) = rows.next()?
                {
                    let sequence: i64 = row.get(0)?;
                    let mut page = reads.read_hydrated_rows(&session, sequence - 1, 1)?;
                    let Some(row) = page.events.pop() else {
                        continue;
                    };
                    let event = SessionEvent::from_envelope(&row.event)?;
                    let utterance = if let SessionEvent::UserMessageSent(message) = event {
                        Utterance {
                            assistant: false,
                            text: message.message.as_str().to_owned(),
                        }
                    } else if let SessionEvent::AgentMessageSent(AgentOutputPayload::Voice(_)) =
                        event
                        && let HydratedSessionEventContent::Available { body, .. } = row.content
                    {
                        Utterance {
                            assistant: true,
                            text: body,
                        }
                    } else {
                        continue;
                    };
                    let tokens = estimated_tokens(&utterance.text);
                    if tokens > MAX_TOKENS {
                        continue;
                    }
                    if tokens > budget {
                        break;
                    }
                    budget -= tokens;
                    items.push(utterance);
                }
                items.reverse();
                Ok::<_, Failure>(items)
            })
            .await
            .map_err(internal)
    }
}

/// The event writer and lifetime of one call.
pub(super) struct SpokenLog {
    /// Notify the session's open receipts and enforce its budget after the duration commits.
    pub(super) limits: Arc<LimitChanges>,
    pub(super) session: SessionId,
    pub(super) account: ProviderAccountId,
    pub(super) provider: ProviderId,
    pub(super) device: DeviceId,
    pub(super) _hold: SleepHold,
    pub(super) appender: Arc<SessionEventAppender>,
    pub(super) writer: Arc<DatabaseWriter>,
    pub(super) prices: Arc<PortRegistration<Arc<HeldPriceList>>>,
}

impl CallLog for SpokenLog {
    fn record<'a>(
        &'a self,
        text: &'a str,
        answer_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(async move {
            let session_id = self.session;
            let draft = if let Some(id) = answer_id {
                let event = SessionEvent::AgentMessageSent(AgentOutputPayload::Voice(
                    VoiceAgentOutputPayload {
                        session_id,
                        origin: MessageOrigin::Value,
                        provider_message_id: FreeFormText::new(id.to_owned())?,
                        run_id: None,
                        provider_block: None,
                        source_epoch: None,
                        source_position: None,
                        content_type: Some(FreeFormText::new("text/plain".to_owned())?),
                        content_length: None,
                        content_encoding: None,
                    },
                ));
                SessionEventDraft::of_session(session_id, &event)?
                    .with_content_body(text.to_owned())
            } else {
                SessionEventDraft::new(
                    UserMessageSentPayload {
                        attachments: Vec::new(),
                        mentions: Vec::new(),
                        file_mentions: Vec::new(),
                        session_id,
                        actor: FreeFormText::new(self.device.as_str().to_owned())?,
                        device_id: Some(self.device.clone()),
                        origin: Some(MessageOrigin::Value),
                        message: MessageText::new(text.to_owned())?,
                        first_words: message_first_words(text, &[]),
                        queue_item_id: None,
                        client_idempotency_key: None,
                        run_id: None,
                        answers_question_id: None,
                        answer_pages: None,
                        plan_message: None,
                        cloud_task: None,
                    },
                    SessionEvent::UserMessageSent,
                )?
            };
            self.appender
                .append(draft, SessionEventLinkage::default())
                .await?;
            Ok(())
        })
    }

    fn duration<'a>(
        &'a self,
        model: Option<&'a str>,
        rate: Option<u64>,
        duration: Duration,
    ) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(async move {
            let elapsed_ms = u64::try_from(duration.as_millis())?;
            let prices = self
                .prices
                .require_port()
                .inspect_err(|error| {
                    tracing::warn!(%error, "saving a voice duration without prices");
                })
                .ok();
            let cost = if let (Some(model), Some(prices)) = (model, prices)
                && prices.mark_in_use(&[model]).await
            {
                quote_call(&prices.table(), model, rate, elapsed_ms).map(|price| i64::from(price.0))
            } else {
                None
            };
            let unpriced = prices
                .filter(|_| model.is_some() && cost.is_none())
                .cloned();
            let committed = self.limits.voice_commit([self.session]);
            self.writer
                .write_then(vec![WriteStatement {
                    sql: Cow::Borrowed(
                        "INSERT INTO session_voice_calls
                    (session_id, provider_name, account_id, model, elapsed_ms, usd_micros, after_sequence)
                    SELECT id, ?2, ?3, ?4, ?5, ?6,
                        (SELECT COALESCE(MAX(sequence),0) FROM session_events WHERE session_id=?1)
                    FROM sessions WHERE id=?1 AND state <> 'purgeRequested'",
                    ),
                    bindings: StatementBindings::Positional(vec![
                        self.session.text().as_str().to_owned().into(),
                        self.provider.as_str().to_owned().into(),
                        self.account.as_str().to_owned().into(),
                        model.map(str::to_owned).into(),
                        i64::try_from(elapsed_ms)?.into(),
                        cost.into(),
                    ]),
                    expected_row_count: Some(1),
                }], Box::new(move |sequences| {
                    committed(sequences);
                    if let Some(prices) = unpriced {
                        prices.call_unpriced();
                    }
                }))
                .await?;
            Ok(())
        })
    }
}
