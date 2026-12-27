//! The changes made to one session: renames, archive, reactivate, close, pin and mute,
//! and the naming pass's name for a session still unnamed. Each reads the session's facts, decides,
//! and appends its event with a guard that those facts still hold, so a change that raced another
//! is decided again on what landed. A change that finds the session already as it asks appends
//! nothing; a closed session, or one being purged, takes no change.

use std::error::Error;
use std::sync::{Arc, LazyLock, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde_json::json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::events::{
    SessionLifecycleChangePayload, SessionMarkChangePayload, SessionReactivatedPayload,
    SessionReactivatedState, SessionRenameOrigin, SessionRenamedPayload,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{
    SessionRenameRequest, SessionRenameResponse, SessionState,
};
use sidekicks_contracts::session::name::SESSION_NAME_MAX_LEN;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::{FreeFormText, TextError, is_ecmascript_whitespace};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::SessionTitleListener;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::{CloseSessionParams, SessionCloseCause};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventAppender, SessionEventDraft, SessionEventDraftError,
    SessionEventLinkage,
};
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use sidekicks_workspace::project::service::ForgottenProjectSessions;
use tokio_util::task::TaskTracker;

use crate::create::hand_off::{HandOffEnding, request_hand_off_end_statement};
use crate::directory::lookups::never_activated_sql;
use crate::run::ids::read_session_run_ids;

mod hand_off;

/// The statements the session changes prepare on a read connection: the session's facts, whether
/// it was never activated, its runs, the providers their bindings name and a pending withdrawal.
pub const SESSION_CHANGES_STATEMENT_CAPACITY: usize = 5;

// The latest rename through the session's type index. Guard the origin too, since a person
// can change a name and put the original spelling back while a provider change is in flight.
const NAME_ORIGIN_SQL: &str = "(SELECT json_extract(payload, '$.origin') FROM session_events
  WHERE session_id = @sessionId AND type = @renamedType ORDER BY sequence DESC LIMIT 1)";

static SELECT_FACTS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT state, name, pinned_at, muted_at, {NAME_ORIGIN_SQL}
     FROM sessions WHERE id = @sessionId"
    )
});

static SELECT_NEVER_ACTIVATED_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {}", never_activated_sql("?1")));

// Holds only while every fact the change was decided from is as it was read.
static FACTS_UNCHANGED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 FROM sessions
     WHERE id = @sessionId AND state = @state AND name IS @name
       AND pinned_at IS @pinnedAt AND muted_at IS @mutedAt AND {NAME_ORIGIN_SQL} IS @nameOrigin"
    )
});

// The provider each binding of the runs names, by run, then oldest first; only the name is read,
// so a binding's other columns never stop a close or a name's push.
const PROVIDERS_OF_RUNS_SQL: &str = "SELECT provider_name FROM runtime_bindings
  WHERE run_id IN (SELECT value FROM json_each(?1)) ORDER BY run_id, created_at, id";

// The guard is the first statement of each change's write.
const FACTS_GUARD_INDEX: usize = 0;

/// Why a session change was refused or not kept; a refused change keeps nothing.
#[derive(Debug, thiserror::Error)]
pub enum SessionChangeError {
    /// The session is unknown (`session.notFound`), closed (`session.alreadyClosed`), or in a
    /// state that takes no such change (`session.changeRefused`); or a close found a run on a
    /// provider no registered driver answers (`provider.notFound`) and ended nothing.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// An unarchive could not finish withdrawing a pending hand-off.
    #[error("ending the session's hand-off failed")]
    HandOff(#[source] Box<dyn Error + Send + Sync>),
    /// SQLite refused a read of the session, or a stored fact did not read.
    #[error("reading the session failed")]
    Read(#[from] rusqlite::Error),
    /// No read connection could be had.
    #[error("reading the session failed")]
    ReadPool(#[from] DatabaseReadError),
    /// A name for the naming pass that no session can hold: it holds a NUL.
    #[error("the session name cannot be stored")]
    Name(#[source] TextError),
    /// The change's event broke a check of its type.
    #[error("the session change's event could not be drafted")]
    Draft(#[from] SessionEventDraftError),
    /// The event log did not keep the change.
    #[error("the session change was not appended")]
    Append(#[from] SessionEventAppendError),
    /// A driver did not end the session's provider leg; the session is not closed.
    #[error("a provider driver did not close the session")]
    Driver(#[from] DriverError),
}

impl From<SessionChangeError> for HandlerError {
    /// A refusal answers by its code and a driver's error as the driver's mapping says; a failed
    /// read or append is a fault in the daemon.
    fn from(error: SessionChangeError) -> Self {
        match error {
            SessionChangeError::Refused(refusal) => Self::Refused(refusal),
            SessionChangeError::Driver(driver) => driver.into(),
            fault @ (SessionChangeError::Read(_)
            | SessionChangeError::ReadPool(_)
            | SessionChangeError::HandOff(_)
            | SessionChangeError::Name(_)
            | SessionChangeError::Draft(_)
            | SessionChangeError::Append(_)) => Self::Internal(Box::new(fault)),
        }
    }
}

/// The facts of a session's row a change decides from, and its guard holds to.
#[derive(Debug)]
struct SessionFacts {
    state: SessionState,
    name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    name_origin: Option<SessionRenameOrigin>,
    pinned_at: Option<String>,
    muted_at: Option<String>,
}

/// Hears that the person unarchived a session whose create never finished, to finish it.
pub trait UnarchivedCreateListener: Send + Sync {
    /// Finishes the create of `session_id`, `provisioning` again. Fails with why it was not
    /// finished; the session stays `provisioning` then, for a retry of its create or the daemon's
    /// next start.
    fn create_unarchived(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// A mark a session is set or cleared on.
#[derive(Clone, Copy, Debug)]
enum SessionMark {
    Pin,
    Mute,
}

/// Renames, archives, reactivates, closes, pins and mutes sessions, reading through the daemon's
/// read pool and appending through the event log.
pub struct SessionChanges {
    /// The machine's recording or call ends before the provider conversation closes.
    pub voice: Arc<sidekicks_provider::voice::state::VoiceActivity>,
    /// Where the session's facts and the providers of its runs are read.
    pool: Arc<DatabaseReadPool>,
    /// The append path each change's event goes through.
    appender: SessionEventAppender,
    /// The live drivers a close ends the session's legs through and a new name is told to.
    providers: Arc<ProviderRegistry>,
    /// The session-wide transition lock; see [`SessionChanges::transition_lock`].
    lock: Arc<KeyedLock<SessionId>>,
    /// Orders the pushes of one session's name, apart from the transition lock so no archive or
    /// close waits on a provider; each push reads the name under it, so the last carries the
    /// newest.
    name_push_lock: Arc<KeyedLock<SessionId>>,
    /// Every push of a person's new name to the session's providers, so the stop waits for each.
    name_pushes: TaskTracker,
    /// Finishes the create of a session the person unarchived back to `provisioning`.
    unarchived_creates: PortRegistration<Arc<dyn UnarchivedCreateListener>>,
    /// Ends a fresh session's hand-off before a run has taken its seed.
    hand_offs: PortRegistration<Weak<dyn HandOffEnding>>,
    /// Every create finish and hand-off withdrawal, so the stop waits for each.
    create_finishes: TaskTracker,
}

impl SessionChanges {
    /// The changes reading through `pool`, appending through `event_log` and reaching the
    /// session's providers through the drivers `providers` registered.
    pub fn new(
        pool: Arc<DatabaseReadPool>,
        event_log: Arc<EventLogService>,
        providers: Arc<ProviderRegistry>,
    ) -> Self {
        Self {
            pool,
            appender: SessionEventAppender::new(event_log, SESSION_EVENT_VERSION.clone()),
            providers,
            lock: Arc::new(KeyedLock::new()),
            name_push_lock: Arc::new(KeyedLock::new()),
            voice: Arc::default(),
            name_pushes: TaskTracker::new(),
            unarchived_creates: PortRegistration::new("unarchived creates"),
            hand_offs: PortRegistration::new("plan hand-off ending"),
            create_finishes: TaskTracker::new(),
        }
    }

    /// The port an unarchive hands a session whose create never finished to, which the creation
    /// registers once at start.
    pub fn unarchived_creates(&self) -> &PortRegistration<Arc<dyn UnarchivedCreateListener>> {
        &self.unarchived_creates
    }

    /// Settles once every push of a new name to the providers and every finish of an unarchived
    /// session's create under way has ended; a rename or an unarchive after it starts nothing the
    /// stop waits for.
    pub async fn stop(&self) {
        self.name_pushes.close();
        self.create_finishes.close();
        self.name_pushes.wait().await;
        self.create_finishes.wait().await;
    }

    /// The lock every session-wide transition holds for its whole run, keyed by session id:
    /// archive, reactivate and close take it, and the queue's opening of a provider session, its
    /// run bindings and level moves, the person's restart, the session conversion and the purge
    /// take the same one through this, so no two of them interleave on one session.
    pub fn transition_lock(&self) -> &Arc<KeyedLock<SessionId>> {
        &self.lock
    }

    /// Rename a session, or clear its name for automatic naming. An unchanged name
    /// appends nothing. After commit, push the name to each provider in the background.
    /// Returns a refusal, read error or append failure, including cancellation before enqueue.
    pub async fn rename(
        &self,
        request: SessionRenameRequest,
        cancel: Option<AppendCancellation>,
    ) -> Result<SessionRenameResponse, SessionChangeError> {
        let SessionRenameRequest { session_id, name } = request;
        let is_written = self
            .change(session_id, None, cancel, |facts| {
                refuse_unchangeable_session(&session_id, facts.state)?;
                Ok((facts.name != name).then(|| {
                    renamed_event(
                        session_id,
                        name.clone(),
                        facts.name.clone(),
                        SessionRenameOrigin::User,
                    )
                }))
            })
            .await?;
        // A cleared name is pushed by the naming pass that names the session again.
        if is_written && name.is_some() {
            self.spawn_name_push(session_id);
        }
        Ok(SessionRenameResponse { session_id, name })
    }

    /// Names the session only while it is unnamed and takes changes, deciding that inside the
    /// write, so a name written in the meantime always wins; the name is trimmed of whitespace and
    /// cut to the name bound, and one left empty writes nothing. Returns whether it named the
    /// session; each provider that ran the session is then told its name on a task of its own, a
    /// failed telling logged. Fails with [`SessionChangeError::Name`] for a name holding a NUL,
    /// else as `rename` does but never refused for the session's state.
    pub(crate) async fn name_unnamed(
        &self,
        session_id: SessionId,
        name: &str,
    ) -> Result<bool, SessionChangeError> {
        let Some(name) = session_name_of(name).map_err(SessionChangeError::Name)? else {
            return Ok(false);
        };
        let is_written = self
            .change(session_id, None, None, |facts| {
                Ok(
                    (!is_unchangeable(facts.state) && facts.name.is_none()).then(|| {
                        renamed_event(
                            session_id,
                            Some(name.clone()),
                            None,
                            SessionRenameOrigin::Auto,
                        )
                    }),
                )
            })
            .await?;
        if is_written {
            self.spawn_name_push(session_id);
        }
        Ok(is_written)
    }

    // Tells each provider that ran `session_id` its name as it then reads, on a task the stop
    // waits for, so no caller waits on a provider.
    fn spawn_name_push(&self, session_id: SessionId) {
        let pool = Arc::clone(&self.pool);
        let providers = Arc::clone(&self.providers);
        let name_push_lock = Arc::clone(&self.name_push_lock);
        self.name_pushes.spawn(async move {
            push_current_name(&pool, &providers, &name_push_lock, session_id).await;
        });
    }

    /// Moves a session into the archived ones, leaving its provider process as it was: an active
    /// one, and one still `provisioning` whose create never finished, which the activation's
    /// provisioning guard then refuses. Returns a refusal, read or append error,
    /// including cancellation before enqueue.
    pub async fn archive(
        &self,
        session_id: SessionId,
        cancel: Option<AppendCancellation>,
    ) -> Result<(), SessionChangeError> {
        let _hold = self.lock.acquire(session_id).await;
        self.change(session_id, None, cancel, |facts| {
            refuse_unchangeable_session(&session_id, facts.state)?;
            Ok((facts.state != SessionState::Archived).then(|| {
                lifecycle_event(
                    SessionEvent::SessionArchived,
                    session_id,
                    facts.state,
                    SessionState::Archived,
                )
            }))
        })
        .await?;
        Ok(())
    }

    /// Restore an archived session to active or, for an unfinished create, provisioning.
    /// Once written, resume provisioning through the registered [`UnarchivedCreateListener`]
    /// outside the transition lock. Leave other sessions alone. Returns a refusal,
    /// withdrawal, read or append error, including cancellation before enqueue.
    pub async fn reactivate(
        &self,
        session_id: SessionId,
        cancel: Option<AppendCancellation>,
    ) -> Result<(), SessionChangeError> {
        let is_create_unfinished = {
            let _hold = self.hold_after_withdrawal(session_id).await?;
            // No finish activates an archived session, so the answer holds while the lock is held.
            let is_never_activated = self.is_never_activated(session_id).await?;
            let state = if is_never_activated {
                SessionReactivatedState::Provisioning
            } else {
                SessionReactivatedState::Active
            };
            let is_written = self
                .change(session_id, None, cancel, |facts| {
                    refuse_unchangeable_session(&session_id, facts.state)?;
                    Ok((facts.state == SessionState::Archived).then(|| {
                        SessionEvent::SessionReactivated(SessionReactivatedPayload {
                            session_id,
                            previous_state: Some(SessionState::Archived),
                            state,
                            actor: None,
                        })
                    }))
                })
                .await?;
            is_written && is_never_activated
        };
        if is_create_unfinished {
            self.finish_unarchived_create(session_id);
        }
        Ok(())
    }

    async fn is_never_activated(&self, session_id: SessionId) -> Result<bool, SessionChangeError> {
        self.pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, SessionChangeError> {
                    Ok(reader
                        .prepare_cached(&SELECT_NEVER_ACTIVATED_SQL)?
                        .query_row([session_id.text().as_str()], |row| row.get(0))?)
                },
            )
            .await
    }

    // Runs the create's finish of a session unarchived back to `provisioning` on a task of its
    // own. A finish that fails, or one with no listener to run it, is logged, and the session
    // waits for a retry of its create or the daemon's next start.
    fn finish_unarchived_create(&self, session_id: SessionId) {
        let listener = match self.unarchived_creates.require_port() {
            Ok(listener) => Arc::clone(listener),
            Err(error) => {
                tracing::error!(
                    error = &error as &(dyn Error + 'static),
                    session_id = session_id.text().as_str(),
                    "an unarchived session's create was not finished"
                );
                return;
            }
        };
        self.create_finishes.spawn(async move {
            if let Err(error) = listener.create_unarchived(session_id).await {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    session_id = session_id.text().as_str(),
                    "an unarchived session's create was not finished"
                );
            }
        });
    }

    /// Closes the session: ends its provider leg through each driver that ran one of its runs,
    /// then appends `session.closed`, holding the transition lock across both, so no opening or
    /// restart brings a process up in between; the session stays readable. One still
    /// `provisioning`, whose create never finished, has no leg to end and is closed too, which the
    /// activation's provisioning guard then refuses. Closing a closed session does nothing.
    /// Refuses one being purged with `session.changeRefused`, and one with a run on a provider no
    /// registered driver answers with `provider.notFound` before any leg is ended, so it never
    /// reads closed while that provider may still run it. Fails with
    /// [`SessionChangeError::Driver`] when a driver did not end its leg.
    pub async fn close(&self, session_id: SessionId) -> Result<(), SessionChangeError> {
        let _hold = self.lock.acquire(session_id).await;
        let facts = self.read_facts(session_id).await?;
        if facts.state == SessionState::Closed {
            return Ok(());
        }
        refuse_unchangeable_session(&session_id, facts.state)?;
        // The legs end first, so a session never reads closed while its provider still runs it.
        self.end_session_legs(session_id).await?;
        self.change(session_id, None, None, |current| {
            if current.state == SessionState::Closed {
                return Ok(None);
            }
            // A purge may mark the session while its legs end.
            refuse_unchangeable_session(&session_id, current.state)?;
            Ok(Some(lifecycle_event(
                SessionEvent::SessionClosed,
                session_id,
                current.state,
                SessionState::Closed,
            )))
        })
        .await?;
        Ok(())
    }

    /// Ends the session's provider leg through each driver that ran one of its runs, the person
    /// the cause. Takes no lock: each caller holds its own on the session across the call. Fails
    /// with `provider.notFound` before any leg is ended when a run's provider has no registered
    /// driver, and with [`SessionChangeError::Driver`] when a driver did not end its leg.
    pub async fn end_session_legs(&self, session_id: SessionId) -> Result<(), SessionChangeError> {
        let drivers = session_providers(&self.pool, session_id)
            .await?
            .iter()
            .map(|provider| self.providers.lookup(provider))
            .collect::<Result<Vec<_>, DomainError>>()?;
        self.voice.close(Some(session_id)).await?;
        for driver in drivers {
            driver
                .close_session(CloseSessionParams {
                    session_id,
                    cause: SessionCloseCause::Person,
                })
                .await?;
        }
        Ok(())
    }

    /// Pin or unpin the session, keeping its first pin time on a repeated pin.
    /// Returns a refusal, read or append error, including cancellation before enqueue.
    pub async fn set_pinned(
        &self,
        session_id: SessionId,
        pinned: bool,
        cancel: Option<AppendCancellation>,
    ) -> Result<(), SessionChangeError> {
        self.set_mark(session_id, SessionMark::Pin, pinned, cancel)
            .await
    }

    /// Mutes the session's notifications. Refused as [`SessionChangeError::Refused`] says.
    pub async fn mute(&self, session_id: SessionId) -> Result<(), SessionChangeError> {
        self.set_mark(session_id, SessionMark::Mute, true, None)
            .await
    }

    /// Unmutes the session's notifications. Refused as [`SessionChangeError::Refused`] says.
    pub async fn unmute(&self, session_id: SessionId) -> Result<(), SessionChangeError> {
        self.set_mark(session_id, SessionMark::Mute, false, None)
            .await
    }

    async fn set_mark(
        &self,
        session_id: SessionId,
        mark: SessionMark,
        is_set: bool,
        cancel: Option<AppendCancellation>,
    ) -> Result<(), SessionChangeError> {
        // One instant for the payload and the envelope, so the row and its event agree.
        let at = WireInstant::now();
        self.change(session_id, Some(at.clone()), cancel, |facts| {
            refuse_unchangeable_session(&session_id, facts.state)?;
            let marked_at = match mark {
                SessionMark::Pin => &facts.pinned_at,
                SessionMark::Mute => &facts.muted_at,
            };
            if marked_at.is_some() == is_set {
                return Ok(None);
            }
            let payload = SessionMarkChangePayload {
                session_id,
                at: at.clone(),
            };
            Ok(Some(match (mark, is_set) {
                (SessionMark::Pin, true) => SessionEvent::SessionPinned(payload),
                (SessionMark::Pin, false) => SessionEvent::SessionUnpinned(payload),
                (SessionMark::Mute, true) => SessionEvent::SessionMuted(payload),
                (SessionMark::Mute, false) => SessionEvent::SessionUnmuted(payload),
            }))
        })
        .await?;
        Ok(())
    }

    // Decides on the session's facts and appends what was decided, guarded on those facts. A
    // refused guard means another change landed first, so the change is decided again on what
    // landed. Returns whether an event was appended.
    async fn change(
        &self,
        session_id: SessionId,
        occurred_at: Option<WireInstant>,
        cancel: Option<AppendCancellation>,
        decide: impl Fn(&SessionFacts) -> Result<Option<SessionEvent>, SessionChangeError>,
    ) -> Result<bool, SessionChangeError> {
        loop {
            let facts = self.read_facts(session_id).await?;
            let Some(event) = decide(&facts)? else {
                return Ok(false);
            };
            let draft = SessionEventDraft::of_session(session_id, &event)?;
            let ends_hand_off = matches!(
                event,
                SessionEvent::SessionArchived(_) | SessionEvent::SessionClosed(_)
            );
            let mut transactional_prelude = vec![facts_unchanged_statement(&session_id, &facts)];
            if ends_hand_off {
                transactional_prelude.push(request_hand_off_end_statement(session_id));
            }
            if matches!(event, SessionEvent::SessionClosed(_)) {
                transactional_prelude.push(crate::queue_store::bridge::end_session(session_id));
            }
            let linkage = SessionEventLinkage {
                occurred_at: occurred_at.clone(),
                cancel_before_queue: cancel.clone(),
                transactional_prelude,
                ..SessionEventLinkage::default()
            };
            match self.appender.append(draft, linkage).await {
                Ok(receipt) => {
                    if ends_hand_off && receipt.prelude_results[FACTS_GUARD_INDEX + 1].row_count > 0
                    {
                        self.withdraw_seed(session_id, None);
                    }
                    return Ok(true);
                }
                Err(error) if error.refused_statement_index() == Some(FACTS_GUARD_INDEX) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn read_facts(&self, session_id: SessionId) -> Result<SessionFacts, SessionChangeError> {
        read_session_facts(&self.pool, session_id).await
    }
}

impl SessionTitleListener for SessionChanges {
    /// A provider's name may replace an automatic name or its own, never a person's choice.
    /// A startup replay of a transformed app name leaves the session's spelling intact.
    fn session_title_changed(
        &self,
        session_id: SessionId,
        title: String,
        is_replayed: bool,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let Some(name) = session_name_of(&title).map_err(SessionChangeError::Name)? else {
                return Ok(());
            };
            self.change(session_id, None, None, |facts| {
                if is_unchangeable(facts.state)
                    || facts.name.as_ref() == Some(&name)
                    || facts.name.is_some()
                        && (facts.name_origin == Some(SessionRenameOrigin::User)
                            || is_replayed && facts.name_origin == Some(SessionRenameOrigin::Auto))
                {
                    return Ok(None);
                }
                Ok(Some(renamed_event(
                    session_id,
                    Some(name.clone()),
                    facts.name.clone(),
                    SessionRenameOrigin::Provider,
                )))
            })
            .await?;
            Ok(())
        }
        .boxed()
    }
}

impl ForgottenProjectSessions for SessionChanges {
    /// Archives a session of a project being forgotten as [`SessionChanges::archive`] does, one
    /// still `provisioning`, whose bind can never come now, among them; a closed or purging
    /// session is refused as [`SessionChangeError::Refused`] says.
    fn archive_of_forgotten_project(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move { self.archive(session_id, None).await.map_err(Into::into) }.boxed()
    }
}

// The session's facts as they read now; refused `session.notFound` for an unknown session.
async fn read_session_facts(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<SessionFacts, SessionChangeError> {
    pool.read(
        ReadLength::Short,
        move |reader| -> Result<_, SessionChangeError> {
            reader
                .prepare_cached(&SELECT_FACTS_SQL)?
                .query_row(
                    named_params! {
                        "@sessionId": session_id.text().as_str(),
                        "@renamedType": SessionEventType::SessionRenamed.as_str(),
                    },
                    |row| {
                        Ok(SessionFacts {
                            state: text_column(row, 0, closed_word)?,
                            name: optional_text_column(row, 1, FreeFormText::new)?,
                            pinned_at: row.get(2)?,
                            muted_at: row.get(3)?,
                            name_origin: optional_text_column(row, 4, closed_word)?,
                        })
                    },
                )
                .optional()?
                .ok_or_else(|| session_not_found(&session_id).into())
        },
    )
    .await
}

// The providers that ran one of the session's runs, each once, in the order first met.
async fn session_providers(
    pool: &DatabaseReadPool,
    session_id: SessionId,
) -> Result<Vec<ProviderId>, SessionChangeError> {
    pool.read(ReadLength::Long, move |reader| {
        Ok::<_, SessionChangeError>(read_session_providers(reader, &session_id)?)
    })
    .await
}

// Pushes the session's name as it reads under the session's push lock to each provider that ran
// it, so pushes run one at a time and the last carries the newest name; a session with no name
// pushes nothing, since no provider takes an empty one and the naming pass pushes the next.
async fn push_current_name(
    pool: &DatabaseReadPool,
    providers: &ProviderRegistry,
    name_push_lock: &KeyedLock<SessionId>,
    session_id: SessionId,
) {
    let _hold = name_push_lock.acquire(session_id).await;
    let (name, is_automatic) = match read_session_facts(pool, session_id).await {
        // A provider change may have overtaken a queued push. Never push it back.
        Ok(
            SessionFacts {
                name_origin: Some(SessionRenameOrigin::Provider),
                ..
            }
            | SessionFacts { name: None, .. },
        ) => return,
        Ok(SessionFacts {
            name: Some(name),
            name_origin,
            ..
        }) => (name, name_origin == Some(SessionRenameOrigin::Auto)),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                session_id = session_id.text().as_str(),
                "the session's name was told to no provider: the session did not read"
            );
            return;
        }
    };
    tell_providers_name(pool, providers, session_id, &name, is_automatic).await;
}

// Tells each provider that ran the session its new name. The name is already written, so a
// provider that did not take it is logged and the rest are still told.
async fn tell_providers_name(
    pool: &DatabaseReadPool,
    providers: &ProviderRegistry,
    session_id: SessionId,
    name: &FreeFormText<SESSION_NAME_MAX_LEN>,
    is_automatic: bool,
) {
    let session_providers = match session_providers(pool, session_id).await {
        Ok(session_providers) => session_providers,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                session_id = session_id.text().as_str(),
                "the session's new name was told to no provider: its providers did not read"
            );
            return;
        }
    };
    for provider in session_providers {
        let told = match providers.lookup(&provider) {
            Ok(driver) => {
                driver
                    .tell_session_name(session_id, name.as_str().to_owned(), is_automatic)
                    .await
            }
            Err(refusal) => Err(DriverError::from(refusal)),
        };
        if let Err(error) = told {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                session_id = session_id.text().as_str(),
                provider = provider.as_str(),
                "a provider was not told the session's new name"
            );
        }
    }
}

/// Refuses a change to a session that takes none: a closed one with `session.alreadyClosed`, and
/// one being purged with `session.changeRefused`.
pub fn refuse_unchangeable_session(
    session_id: &SessionId,
    state: SessionState,
) -> Result<(), DomainError> {
    match state {
        SessionState::Closed => Err(session_already_closed(session_id)),
        SessionState::PurgeRequested => Err(change_refused(session_id, state)),
        SessionState::Provisioning | SessionState::Active | SessionState::Archived => Ok(()),
    }
}

/// The `session.alreadyClosed` refusal of a change to a closed session, naming it.
pub(crate) fn session_already_closed(session_id: &SessionId) -> DomainError {
    DomainError::new(
        "The session is closed and cannot be changed.",
        RefusalCode::SessionAlreadyClosed,
    )
    .with_detail(json!({ "sessionId": session_id }))
}

/// Refuses, with `session.changeRefused`, a session still `provisioning`: only an active or
/// archived session is converted, and a provisioning one is finished by its create first.
pub(crate) fn refuse_provisioning_session(
    session_id: &SessionId,
    state: SessionState,
) -> Result<(), DomainError> {
    match state {
        SessionState::Provisioning => Err(change_refused(session_id, state)),
        SessionState::Active
        | SessionState::Archived
        | SessionState::Closed
        | SessionState::PurgeRequested => Ok(()),
    }
}

fn is_unchangeable(state: SessionState) -> bool {
    match state {
        SessionState::Closed | SessionState::PurgeRequested => true,
        SessionState::Provisioning | SessionState::Active | SessionState::Archived => false,
    }
}

/// A change the session's current state no longer allows.
pub fn change_refused(session_id: &SessionId, state: SessionState) -> DomainError {
    DomainError::new(
        "The session's state does not take that change.",
        RefusalCode::SessionChangeRefused,
    )
    .with_detail(json!({ "sessionId": session_id, "state": state }))
}

fn lifecycle_event(
    into_event: fn(SessionLifecycleChangePayload) -> SessionEvent,
    session_id: SessionId,
    previous_state: SessionState,
    new_state: SessionState,
) -> SessionEvent {
    into_event(SessionLifecycleChangePayload {
        session_id,
        previous_state: Some(previous_state),
        new_state,
        actor: None,
    })
}

/// `text` as a session's name: trimmed of whitespace and cut to the name bound, `None` when
/// nothing is left. Fails with the text's own error for a name holding a NUL.
pub(crate) fn session_name_of(
    text: &str,
) -> Result<Option<FreeFormText<SESSION_NAME_MAX_LEN>>, TextError> {
    let trimmed = text.trim_matches(is_ecmascript_whitespace);
    let cut = cut_to_code_points(trimmed, SESSION_NAME_MAX_LEN)
        .trim_end_matches(is_ecmascript_whitespace);
    match FreeFormText::new(cut.to_owned()) {
        Ok(name) => Ok(Some(name)),
        Err(TextError::Blank) => Ok(None),
        Err(error @ (TextError::HoldsNul | TextError::OverCap { .. })) => Err(error),
    }
}

/// `session.renamed` for `session_id`, from `previous_name` to `name`, as `origin` named it.
pub(crate) fn renamed_event(
    session_id: SessionId,
    name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    previous_name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    origin: SessionRenameOrigin,
) -> SessionEvent {
    SessionEvent::SessionRenamed(SessionRenamedPayload {
        session_id,
        name,
        previous_name,
        origin,
        actor: None,
    })
}

fn facts_unchanged_statement(session_id: &SessionId, facts: &SessionFacts) -> WriteStatement {
    WriteStatement {
        sql: FACTS_UNCHANGED_SQL.as_str().into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@state", <&'static str>::from(facts.state)),
            nullable_text_binding("@name", facts.name.as_ref().map(FreeFormText::as_str)),
            text_binding("@renamedType", SessionEventType::SessionRenamed.as_str()),
            nullable_text_binding("@nameOrigin", json!(facts.name_origin).as_str()),
            nullable_text_binding("@pinnedAt", facts.pinned_at.as_deref()),
            nullable_text_binding("@mutedAt", facts.muted_at.as_deref()),
        ]),
        expected_row_count: Some(1),
    }
}

// The providers of the session's runs' bindings, superseded bindings included, in one read
// snapshot, each once in the order first met.
fn read_session_providers(
    reader: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Vec<ProviderId>> {
    let snapshot = reader.unchecked_transaction()?;
    let run_ids = read_session_run_ids(&snapshot, session_id)?;
    let run_ids_json = serde_json::Value::from(
        run_ids
            .iter()
            .map(|run_id| run_id.text().as_str().to_owned())
            .collect::<Vec<_>>(),
    )
    .to_string();
    let mut statement = snapshot.prepare_cached(PROVIDERS_OF_RUNS_SQL)?;
    let mut providers: Vec<ProviderId> = Vec::new();
    for provider in statement.query_map([run_ids_json], |row| {
        text_column(row, 0, closed_word::<ProviderId>)
    })? {
        let provider = provider?;
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    Ok(providers)
}

#[cfg(test)]
mod tests;
