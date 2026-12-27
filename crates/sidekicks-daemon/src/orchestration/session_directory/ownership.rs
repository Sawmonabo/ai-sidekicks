//! Session-list ownership follows the current saved lead, without querying a
//! provider for every row or keeping a watch alive after its last session closes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::directory::ConversationStatus;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_provider::driver::session_messages::{WriterRead, WriterSnapshot};
use sidekicks_queue::admission::QueueAdmission;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::directory::list_feed::SessionListFeed;
use sidekicks_session::idle_sleep::SessionIdleSleep;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::followers::SessionEventFollowers;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::identity::ConversationHome;
use super::{SessionDirectory, SessionDirectoryError};
use crate::daemon::process::session_services::SessionServices;

const BINDINGS_PER_READ: usize = 64;

const UNVERIFIED: ConversationStatus = ConversationStatus {
    writer: ConversationWriter::Unverified,
    activity: None,
};

struct Binding {
    reference: SessionId,
    leg: RuntimeBindingId,
    can_continue: bool,
    checking: Option<AbortOnDropHandle<()>>,
}

struct FollowedHome {
    current: Arc<Mutex<Members>>,
    _watch: AbortOnDropHandle<()>,
}

#[derive(Default)]
struct Members {
    bindings: HashMap<SessionId, Binding>,
    snapshot: WriterSnapshot,
    failed: bool,
}

fn status_for(snapshot: &WriterSnapshot, binding: &Binding) -> Option<ConversationStatus> {
    match snapshot {
        WriterSnapshot::Unverified => Some(UNVERIFIED),
        WriterSnapshot::Stopped => None,
        WriterSnapshot::Running(rows) => rows.get(&binding.reference).copied(),
    }
}

struct Publication {
    list: Arc<SessionListFeed>,
    admission: Arc<QueueAdmission>,
    idle: Arc<SessionIdleSleep>,
    sessions: Arc<ProviderSessions>,
}

impl Publication {
    // Reopen and writer release use the same check as a desktop send. Only
    // this binding's current read may publish, including after a fast reopen.
    fn observe(
        self: &Arc<Self>,
        home: &Arc<Mutex<Members>>,
        id: SessionId,
        binding: &mut Binding,
        snapshot: &WriterSnapshot,
    ) {
        binding.checking = None;
        let status = status_for(snapshot, binding);
        if status.is_some() || !matches!(snapshot, WriterSnapshot::Running(_)) {
            self.show(
                id,
                status,
                matches!(snapshot, WriterSnapshot::Running(_)).then_some(&*binding),
            );
            return;
        }
        let home = Arc::downgrade(home);
        let publication = Arc::clone(self);
        self.show(
            id,
            Some(ConversationStatus {
                writer: ConversationWriter::Reconciling,
                activity: None,
            }),
            None,
        );
        binding.checking = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            let writer = publication
                .sessions
                .prepare_writer(id, WriterRead::Current)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%id,%error,"could not verify the returned conversation");
                    ConversationWriter::Unverified
                });
            let Some(home) = home.upgrade() else { return };
            let members = lock(&home);
            let Some(binding) = members.bindings.get(&id) else {
                return;
            };
            if binding
                .checking
                .as_ref()
                .is_none_or(|task| task.as_ref().id() != tokio::task::id())
            {
                return;
            }
            let status = (writer != ConversationWriter::Available).then_some(ConversationStatus {
                writer,
                activity: None,
            });
            publication.show(id, status, Some(binding));
        })));
    }

    fn show(&self, id: SessionId, status: Option<ConversationStatus>, binding: Option<&Binding>) {
        let terminal = binding
            .filter(|binding| binding.can_continue && status.is_none())
            .map(|binding| binding.leg.clone());
        if self.list.set_conversation_status(id, status, terminal) {
            self.admission.note_run_change(id);
        }
        if let Some(binding) = binding
            && status.is_some_and(|value| {
                matches!(
                    value.writer,
                    ConversationWriter::External | ConversationWriter::Reconciling
                )
            })
        {
            self.idle.release_external(id, binding.leg.clone());
        }
    }
}

#[derive(Default)]
struct Watches {
    by_home: HashMap<ConversationHome, FollowedHome>,
    by_session: HashMap<SessionId, ConversationHome>,
}

impl Watches {
    fn forget(&mut self, id: SessionId) {
        if let Some(home) = self.by_session.remove(&id)
            && let Some(followed) = self.by_home.get(&home)
        {
            let mut members = lock(&followed.current);
            members.bindings.remove(&id);
            if members.bindings.is_empty() {
                drop(members);
                self.by_home.remove(&home);
            }
        }
    }

    fn track(
        &mut self,
        id: SessionId,
        home: ConversationHome,
        mut binding: Binding,
        directory: &SessionDirectory,
        publication: &Arc<Publication>,
    ) {
        if self.by_session.get(&id) != Some(&home) {
            self.forget(id);
        }
        let prior = self.by_home.get(&home).and_then(|watch| {
            let mut members = lock(&watch.current);
            members
                .failed
                .then(|| std::mem::take(&mut members.bindings))
        });
        if prior.is_some() || !self.by_home.contains_key(&home) {
            let Ok(driver) = directory.providers.lookup(&home.provider) else {
                publication.show(id, Some(UNVERIFIED), None);
                return;
            };
            let current = Arc::new(Mutex::new(Members {
                bindings: prior.unwrap_or_default(),
                ..Members::default()
            }));
            let changed = Arc::clone(&current);
            let output = Arc::clone(publication);
            let publish = Arc::new(move |snapshot: WriterSnapshot| {
                let mut members = lock(&changed);
                members.failed = matches!(snapshot, WriterSnapshot::Unverified);
                if members.snapshot == snapshot {
                    return;
                }
                let prior = std::mem::replace(&mut members.snapshot, snapshot);
                let Members {
                    bindings, snapshot, ..
                } = &mut *members;
                for (&id, binding) in bindings {
                    let status = status_for(snapshot, binding);
                    let previous = status_for(&prior, binding);
                    if std::mem::discriminant(&prior) != std::mem::discriminant(snapshot)
                        || status.map(|value| value.writer) != previous.map(|value| value.writer)
                    {
                        output.observe(&changed, id, binding, snapshot);
                    } else if status != previous {
                        output.show(id, status, None);
                    }
                }
            });
            let Some(watch) =
                driver.observe_writers(home.place.clone(), home.folder.clone(), publish)
            else {
                publication.show(id, None, None);
                return;
            };
            self.by_home.insert(
                home.clone(),
                FollowedHome {
                    current,
                    _watch: AbortOnDropHandle::new(tokio::spawn(watch)),
                },
            );
        }
        let current = &self.by_home[&home].current;
        let mut members = lock(current);
        self.by_session.insert(id, home);
        // PendingSessions coalesces invalidations. A handoff or a retirement on
        // this same binding can invalidate a read that has not yet published.
        publication.observe(current, id, &mut binding, &members.snapshot);
        members.bindings.insert(id, binding);
    }
}

impl SessionDirectory {
    /// Register before reading the open sessions. The log pump only invalidates a
    /// binding. Reads and all registry work stay off the pump.
    pub(crate) fn follow_writers(
        self: &Arc<Self>,
        service: &SessionServices,
        followers: &Arc<SessionEventFollowers>,
        stop: CancellationToken,
    ) {
        let pending = service.list_feed.writer_changes();
        let changed = Arc::clone(&pending);
        let following = followers.follow_all(move |event| {
            if matches!(
                event.envelope.event_type(),
                SessionEventType::SessionActivated
                    | SessionEventType::SessionReactivated
                    | SessionEventType::SessionRestoreCompleted
                    | SessionEventType::SessionConverted
                    | SessionEventType::AgentRunRecoveryResolved
                    | SessionEventType::AgentRunProviderInitialized
                    | SessionEventType::AgentProviderBindingChanged
                    | SessionEventType::AgentRunCompleted
                    | SessionEventType::AgentRunFailed
                    | SessionEventType::AgentRunStopped
                    | SessionEventType::AgentRunInterrupted
                    | SessionEventType::AgentRunRolledBack
            ) {
                changed.add(event.envelope.session_id());
            }
            Ok(())
        });
        let open = Arc::clone(&service.open_sessions);
        let changed = Arc::downgrade(&pending);
        for id in open.follow_lifetimes(move |id| {
            if let Some(changed) = changed.upgrade() {
                changed.add(id);
            }
        }) {
            pending.add(id);
        }
        let publication = Arc::new(Publication {
            list: Arc::clone(&service.list_feed),
            admission: service.queue.admission(),
            idle: Arc::clone(&service.idle_sleep),
            sessions: Arc::clone(&service.provider_sessions),
        });
        let directory = Arc::clone(self);
        tokio::spawn(async move {
            let follow = async {
                let _following = following;
                let mut watches = Watches::default();
                loop {
                    let changed: Vec<_> = pending.take().await.into_iter().collect();
                    for ids in changed.chunks(BINDINGS_PER_READ) {
                        let readers = Arc::clone(&directory);
                        let batch = ids.to_owned();
                        let read = directory
                            .pool
                            .read(ReadLength::Short, move |reader| {
                                let transaction = reader.unchecked_transaction()?;
                                let mut results = Vec::with_capacity(batch.len());
                                for id in batch {
                                    results.push(readers.read_conversation(&transaction, id));
                                }
                                Ok::<_, SessionDirectoryError>(results)
                            })
                            .await;
                        let mut entries = match read {
                            Ok(entries) => entries.into_iter(),
                            Err(error) => {
                                tracing::warn!(%error, "could not read conversation owners");
                                Vec::new().into_iter()
                            }
                        };
                        for &id in ids {
                            let entry = entries.next();
                            if !open.is_open(id) || matches!(entry, Some(Ok(None))) {
                                watches.forget(id);
                                publication.show(id, None, None);
                            } else if let Some(Ok(Some((home, binding)))) = entry {
                                watches.track(id, home, binding, &directory, &publication);
                            } else {
                                if let Some(Err(error)) = entry {
                                    tracing::warn!(%id, %error,"could not read a conversation owner");
                                }
                                watches.forget(id);
                                publication.show(id, Some(UNVERIFIED), None);
                            }
                        }
                    }
                }
            };
            stop.run_until_cancelled(follow).await;
        });
    }

    fn read_conversation(
        &self,
        reader: &rusqlite::Connection,
        id: SessionId,
    ) -> Result<Option<(ConversationHome, Binding)>, SessionDirectoryError> {
        let Some(saved) = Self::saved_lead(
            reader,
            id,
            &self.providers,
            &*self.read_damaged_from_sequence,
        )?
        else {
            return Ok(None);
        };
        let Some(leg) = saved.snapshot.binding else {
            return Ok(None);
        };
        let (conversation, home) = saved.scope.ok_or(SessionDirectoryError::MissingHome)?;
        Ok(Some((
            home,
            Binding {
                reference: conversation.reference,
                can_continue: self
                    .providers
                    .lookup(&leg.provider_name)
                    .is_ok_and(|driver| driver.terminal_handoff().is_some()),
                leg: leg.id,
                checking: None,
            },
        )))
    }
}
