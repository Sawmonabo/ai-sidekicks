//! The latest context reading of each session, as its driver publishes it, which feeds the ring
//! and the inspector's `Context` section alike, stamped with whether a compaction of the session's
//! conversation runs now. A follow after a restart answers the latest reading at once. Settings
//! changes retain usage on the same provider and window. Drivers unable to reread a cut keep the
//! last report of each turn. Closing the session releases all its readings.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{Arc, LazyLock, Mutex};

use futures::future::BoxFuture;
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::settings::{CompactPercent, ProviderAutoCompactBound};
use sidekicks_contracts::session::controls::methods::AutoCompactPercent;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{
    SessionCompactionBound, SessionContextReading, SessionContextUsage, UsageFileName,
};
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::number::Percent;
use sidekicks_ipc::stream::latest_value::LatestValueOutlet;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::port::context_reading_publisher::ContextReadingPublisher;
use sidekicks_provider::pricing::receiver::bearers::TelemetryHolderId;
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, closed_word, optional_real_column, optional_safe_int_column,
    optional_text_column, real_column, text_column,
};
use sidekicks_store::database::writer::messages::WriteJob;
use sidekicks_store::database::writer::{DatabaseWriter, PendingWrite, WriteError};
use tokio::sync::watch;

use super::latest::LatestReadings;
use super::{OpenSessions, ReadingFollowError, detach_if_attached, is_session_ended};
use crate::console_state::{auto_compact_change_statement, read_auto_compact};
use crate::directory::lookups::{SessionWriteError, write_while_session_exists};

const SELECT_KEPT_READING_SQL: &str = "SELECT window_tokens, bound_percent, top_stop_percent,
    bottom_stop_percent, session_override, usage, model_window_tokens, provider_name
  FROM session_context_readings WHERE session_id = @sessionId AND turn_position = 0";

const DELETE_KEPT_READING_SQL: &str =
    "DELETE FROM session_context_readings WHERE session_id = @sessionId AND turn_position = 0";

// Keeps the reading only while its session has a row and is not closed, so a publish that lands
// after the session's close or purge leaves no row.
static KEEP_READING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO session_context_readings
    (session_id, turn_position, window_tokens, bound_percent, top_stop_percent, bottom_stop_percent,
     session_override, usage, model_window_tokens, provider_name)
  SELECT @sessionId, position, @windowTokens, @boundPercent, @topStopPercent, @bottomStopPercent,
    @sessionOverride, @usage, @modelWindowTokens, @provider
  FROM (SELECT 0 AS position UNION ALL SELECT @turnPosition WHERE @turnPosition > 0)
  WHERE EXISTS (SELECT 1 FROM sessions WHERE id = @sessionId AND state <> '{closed}')
  ON CONFLICT (session_id, turn_position) DO UPDATE SET
    provider_name = excluded.provider_name,
    model_window_tokens = excluded.model_window_tokens,
    window_tokens = excluded.window_tokens, bound_percent = excluded.bound_percent,
    top_stop_percent = excluded.top_stop_percent,
    bottom_stop_percent = excluded.bottom_stop_percent,
    session_override = excluded.session_override, usage = excluded.usage",
        closed = <&'static str>::from(SessionState::Closed),
    )
});

/// Each session's latest context reading and its subscribers, with whether a compaction of the
/// session's conversation runs now; the context readings' intake that the daemon registers for the
/// drivers. The compacting state is live only and never written anywhere.
#[derive(Clone)]
pub struct ContextReadings {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    readings: Arc<LatestReadings<SessionId, SessionContextReading>>,
    // The sessions a compaction runs in now. Its lock is held across each stamp and the send that
    // carries it, so a usage reading and a compacting change from different tasks keep one order.
    compacting: Arc<Mutex<HashSet<SessionId>>>,
    // The sessions whose newest write of their kept row is in flight or failed.
    kept_writes: Arc<Mutex<KeptWrites>>,
    // The settings readings reading their session's kept row, since none was held.
    settings_merges: Arc<Mutex<SettingsMerges>>,
    open_sessions: Arc<OpenSessions>,
    provider_stops: watch::Sender<ProviderCompactionStops>,
    usage_files: watch::Sender<UsageFiles>,
}

// One launch ending must not clear another's warning for the same session.
type UsageFiles = HashMap<(ProviderId, TelemetryHolderId), HashMap<SessionId, UsageFileName>>;

/// The file currently preventing the session's usage from being read.
pub struct UsageFileFollow {
    session_id: SessionId,
    files: watch::Receiver<UsageFiles>,
    previous: Option<UsageFileName>,
    is_opening: bool,
}

impl UsageFileFollow {
    /// The initial state, even on a reread, then changes and clearances only.
    /// Ends with the readings publisher.
    pub async fn changed(&mut self) -> Result<Option<UsageFileName>, watch::error::RecvError> {
        let current = |files: &UsageFiles| {
            files
                .values()
                .filter_map(|names| names.get(&self.session_id))
                .min()
                .cloned()
        };
        let files = self
            .files
            .wait_for(|files| self.is_opening || current(files) != self.previous)
            .await?;
        self.is_opening = false;
        self.previous = current(&files);
        Ok(self.previous.clone())
    }
}

/// The outer limits of the compaction points reported by drafts and sessions, one pair per
/// provider. A model's top stop can arrive before its first usage report gives the bottom stop.
#[derive(Default)]
pub struct ProviderCompactionStops {
    by_provider: HashMap<ProviderId, (Option<Percent>, Percent)>,
}

impl ProviderCompactionStops {
    /// The setting at the selected step within the reported range, once both limits are known.
    pub fn bound_for(
        &self,
        provider: &ProviderId,
        selected: Option<CompactPercent>,
    ) -> Option<ProviderAutoCompactBound> {
        let &(bottom, top) = self.by_provider.get(provider)?;
        ProviderAutoCompactBound::from_stops(bottom?, top, selected)
    }
}

/// The newest settings reading of each session that reads its kept row for the usage to keep,
/// numbered so only the newest is held, and only while no other reading was published since.
#[derive(Default)]
struct SettingsMerges {
    /// The number the next one takes.
    next_merge: u64,
    /// The newest of each session.
    by_session: HashMap<SessionId, u64>,
}

/// The newest write of each session's kept row while it is in flight or failed, numbered so only
/// the newest write's outcome counts.
#[derive(Default)]
struct KeptWrites {
    /// The number the next write takes.
    next_write: u64,
    /// The newest write of each session that has one in flight or failed.
    by_session: HashMap<SessionId, KeptWrite>,
}

/// A session's newest write of its kept row.
struct KeptWrite {
    /// Its number.
    write: u64,
    /// Whether it failed, so the next reading is written whether or not it changed.
    has_failed: bool,
    /// The session's failed writes since the last that went through, so a run of them is logged
    /// once; carried from write to write until one goes through.
    failures: FailureEpisode,
}

impl ContextReadings {
    /// Readings that hold none in memory until a driver publishes one or a follow loads the one
    /// kept, reading sessions and kept readings on `pool`, keeping each changed reading through
    /// `writer`, holding readings only for the sessions `open_sessions` holds and letting what a
    /// session holds go as it leaves it.
    pub fn new(
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        open_sessions: &Arc<OpenSessions>,
    ) -> Self {
        let readings = Arc::new(LatestReadings::default());
        let compacting = Arc::new(Mutex::new(HashSet::new()));
        let kept_writes = Arc::new(Mutex::new(KeptWrites::default()));
        let settings_merges = Arc::new(Mutex::new(SettingsMerges::default()));
        open_sessions.register_release({
            let readings = Arc::clone(&readings);
            let compacting = Arc::clone(&compacting);
            let kept_writes = Arc::clone(&kept_writes);
            let settings_merges = Arc::clone(&settings_merges);
            move |session_id| {
                lock(&settings_merges).by_session.remove(&session_id);
                release_session(&readings, &compacting, &kept_writes, session_id);
            }
        });
        Self {
            pool,
            writer,
            readings,
            compacting,
            kept_writes,
            settings_merges,
            open_sessions: Arc::clone(open_sessions),
            provider_stops: watch::Sender::new(ProviderCompactionStops::default()),
            usage_files: watch::Sender::new(HashMap::new()),
        }
    }

    /// Reads the saved fallback only for a session with no reading in memory. Discards
    /// damaged readings while preserving database errors.
    pub fn read_kept_if_unheld(
        &self,
        reader: &Connection,
        session_id: SessionId,
    ) -> rusqlite::Result<Option<SessionContextReading>> {
        if self.readings.is_held(&session_id) {
            return Ok(None);
        }
        match read_kept_reading(reader, session_id) {
            Err(fault) if is_stored_value_fault(&fault) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = &fault as &(dyn Error + 'static),
                    "a session's kept context reading does not read as its type"
                );
                self.delete_damaged_row(session_id);
                Ok(None)
            }
            result => result,
        }
    }

    /// A reading published during the read supersedes the saved one, even with no range.
    pub fn latest(
        &self,
        session_id: &SessionId,
        kept: Option<SessionContextReading>,
    ) -> Option<SessionContextReading> {
        self.readings.latest(session_id).or(kept)
    }

    /// Reads the current range and the stored choice to restore on failure. A model may have
    /// clamped that choice, so the displayed bound alone cannot recover it.
    pub async fn read_for_change(
        &self,
        session_id: SessionId,
    ) -> Result<(Option<SessionContextReading>, Option<AutoCompactPercent>), ReadingFollowError>
    {
        let readings = self.clone();
        let (kept, selected) = self
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, ReadingFollowError> {
                    let kept = readings.read_kept_if_unheld(reader, session_id)?;
                    Ok((kept, read_auto_compact(reader, &session_id)?))
                },
            )
            .await?;
        Ok((self.latest(&session_id, kept), selected))
    }

    /// Stores the choice for the next opening, then applies it to the newest usage reading.
    pub async fn store_compaction(
        &self,
        reading: SessionContextReading,
        setting: Option<CompactionSetting>,
    ) -> Result<(), SessionWriteError> {
        let session_id = reading.session_id;
        let selected = match setting {
            Some(CompactionSetting::Session { selected, .. }) => Some(selected),
            Some(CompactionSetting::Provider(_)) | None => None,
        };
        let change = auto_compact_change_statement(&session_id, selected);
        write_while_session_exists(&self.writer, &session_id, change).await?;
        self.hold_published(reading, None, |held, published| {
            if let Some(held) = held {
                if held.provider != published.provider {
                    return false;
                }
                published.clone_from(held);
            }
            let Some(bound) = &mut published.compaction else {
                return false;
            };
            CompactionSetting::apply(setting, bound);
            true
        });
        Ok(())
    }

    /// Live fallback failures only. No path or warning enters the saved reading.
    pub fn follow_usage_files(&self, session_id: SessionId) -> UsageFileFollow {
        UsageFileFollow {
            session_id,
            files: self.usage_files.subscribe(),
            previous: None,
            is_opening: true,
        }
    }

    /// The latest reported limits and every change to them, coalesced for a slow reader.
    pub fn watch_provider_stops(&self) -> watch::Receiver<ProviderCompactionStops> {
        self.provider_stops.subscribe()
    }

    /// Extends a provider's range with one model's reading. Usage changes within the known
    /// range wake no settings reader.
    pub fn record_provider_stops(
        &self,
        provider: &ProviderId,
        bound: Option<&SessionCompactionBound>,
    ) {
        let Some(bound) = bound else {
            return;
        };
        let bottom = bound.bottom_stop_percent;
        let top = bound.top_stop_percent;
        self.provider_stops.send_if_modified(|stops| {
            let Some((lowest, highest)) = stops.by_provider.get_mut(provider) else {
                stops.by_provider.insert(provider.clone(), (bottom, top));
                return true;
            };
            let lowers = bottom.is_some_and(|value| lowest.is_none_or(|held| value < held));
            let raises = top > *highest;
            if lowers {
                *lowest = bottom;
            }
            if raises {
                *highest = top;
            }
            lowers || raises
        });
    }

    /// Sends `session_id`'s held reading through `outlet` at once, if there is one, then each newer
    /// one, until the answered detach runs or the session closes or is purged, and ends at once for
    /// a session not open. A session with none held loads the kept one, held
    /// only while no reading was published meanwhile; a kept row that does not read back as its
    /// type is logged and deleted, unless a reading was published meanwhile, whose own write
    /// replaces it, and the follow goes on with nothing held. Refused `session.notFound` for a
    /// session this daemon holds no row for, following nothing; fails when SQLite refuses the read
    /// of the session or of its kept reading.
    pub async fn follow(
        &self,
        session_id: SessionId,
        outlet: LatestValueOutlet<SessionContextReading>,
    ) -> Result<impl FnOnce() + Send + use<>, ReadingFollowError> {
        let readings = self.clone();
        let (is_ended, kept) = self
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, ReadingFollowError> {
                    let is_ended = is_session_ended(reader, &session_id)?;
                    if is_ended {
                        return Ok((is_ended, None));
                    }
                    Ok((false, readings.read_kept_if_unheld(reader, session_id)?))
                },
            )
            .await?;
        // The kept reading is held and the subscriber attached under the open sessions' lock, so
        // neither outlives a close or purge heard meanwhile; an ended session's outlet drops
        // unattached.
        let detach = self.open_sessions.attach_if_open(session_id, is_ended, || {
            if let Some(mut kept) = kept {
                let compacting = lock(&self.compacting);
                kept.is_compacting = compacting.contains(&session_id);
                self.readings.publish_unless_held(session_id, kept);
            }
            self.readings.follow(session_id, outlet)
        });
        Ok(detach_if_attached(detach))
    }

    // A cut is ordered after all its prior reports by the same writer. With no retained report,
    // clear the old counts. A bare refusal stays until its driver can read the new window.
    async fn restore_kept_turn(
        &self,
        session_id: SessionId,
        kept_turns: usize,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let statement = |sql| WriteStatement {
            sql: Cow::Borrowed(sql),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", session_id.text().as_str()),
                (Cow::Borrowed("@kept"), position_value(kept_turns)),
            ]),
            expected_row_count: None,
        };
        self.writer
            .write(vec![
                statement(
                    "UPDATE session_context_readings AS current SET (window_tokens, usage) = (
                SELECT window_tokens,
                  CASE WHEN turn_position > 0 OR json_type(usage, '$.exceeded') IS 'true'
                    THEN usage END
                FROM session_context_readings
                WHERE session_id = @sessionId AND turn_position <= @kept
                  AND provider_name = current.provider_name
                ORDER BY turn_position DESC LIMIT 1
            ) WHERE session_id = @sessionId AND turn_position = 0",
                ),
                statement(
                    "DELETE FROM session_context_readings
                WHERE session_id = @sessionId AND turn_position > @kept",
                ),
            ])
            .await?;
        let kept = self
            .pool
            .read(ReadLength::Short, move |reader| {
                read_kept_reading(reader, session_id).map_err(ReadingFollowError::from)
            })
            .await?;
        if let Some(mut reading) = kept {
            self.open_sessions.publish_if_open(session_id, || {
                let compacting = lock(&self.compacting);
                lock(&self.settings_merges).by_session.remove(&session_id);
                reading.is_compacting = compacting.contains(&session_id);
                let _previous = self.readings.publish(session_id, reading);
            });
        }
        Ok(())
    }

    // Deletes `session_id`'s kept row, which does not read back as its type, unless the session
    // holds a reading now, whose write replaces the row. Queued under the locks a publish takes, so
    // a later publish's write lands after it.
    fn delete_damaged_row(&self, session_id: SessionId) {
        let mut queued = None;
        self.open_sessions.publish_if_open(session_id, || {
            let _compacting = lock(&self.compacting);
            if self.readings.is_held(&session_id) {
                return;
            }
            let mut kept_writes = lock(&self.kept_writes);
            let write = kept_writes.start(session_id);
            let pending = self.writer.enqueue(
                WriteJob {
                    statements: vec![WriteStatement {
                        sql: Cow::Borrowed(DELETE_KEPT_READING_SQL),
                        bindings: StatementBindings::Named(vec![text_binding(
                            "@sessionId",
                            session_id.text().as_str(),
                        )]),
                        expected_row_count: None,
                    }],
                    events: Vec::new(),
                },
                None,
            );
            queued = Some((write, pending));
        });
        if let Some((write, pending)) = queued {
            tokio::spawn(settle_kept_write(
                Arc::clone(&self.kept_writes),
                session_id,
                write,
                pending,
            ));
        }
    }
}

impl ContextReadingPublisher for ContextReadings {
    fn publish_usage_files(
        &self,
        provider: ProviderId,
        holder: TelemetryHolderId,
        files: HashMap<SessionId, UsageFileName>,
    ) {
        self.usage_files.send_if_modified(|all| {
            let key = (provider, holder);
            if files.is_empty() {
                return all.remove(&key).is_some();
            }
            if all.get(&key) == Some(&files) {
                return false;
            }
            all.insert(key, files);
            true
        });
    }

    fn publish_context_reading(
        &self,
        reading: SessionContextReading,
        turn_position: Option<usize>,
    ) {
        self.record_provider_stops(&reading.provider, reading.compaction.as_ref());
        self.hold_published(reading, turn_position, |_held, _published| true);
    }

    fn restore_after_cut(&self, session_id: SessionId, kept_turns: usize) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Err(error) = self.restore_kept_turn(session_id, kept_turns).await {
                tracing::error!(%session_id, %error, "could not restore the kept turn's context");
            }
        })
    }

    // Merged at once with the reading held; with none held, with the kept row, read off the
    // caller's task.
    fn publish_settings_reading(&self, reading: SessionContextReading) {
        self.record_provider_stops(&reading.provider, reading.compaction.as_ref());
        let session_id = reading.session_id;
        let mut merge = None;
        self.hold_published(reading.clone(), None, |held, published| {
            let Some(held) = held else {
                merge = Some(lock(&self.settings_merges).start(session_id));
                return false;
            };
            keep_usage_of_same_window(published, held);
            true
        });
        if let Some(merge) = merge {
            let readings = self.clone();
            tokio::spawn(async move { readings.merge_with_kept(reading, merge).await });
        }
    }

    // A session with no held reading keeps the state for its first one.
    fn publish_compacting(&self, session_id: SessionId, is_compacting: bool) {
        self.open_sessions.publish_if_open(session_id, || {
            let mut compacting = lock(&self.compacting);
            let is_changed = if is_compacting {
                compacting.insert(session_id)
            } else {
                compacting.remove(&session_id)
            };
            if is_changed {
                self.readings.update_latest(session_id, |reading| {
                    reading.is_compacting = is_compacting;
                });
            }
        });
    }
}

impl ContextReadings {
    // Holds `reading` as its open session's latest where `merge`, handed the reading held and
    // changing `reading` by it, answers that it is held, stamped with the session's compacting
    // state, and queues the write of a changed reading, or of any reading while the session's last
    // write failed, under the locks that order the publish, so the kept rows follow the publish
    // order, awaited on a task of its own.
    fn hold_published(
        &self,
        mut reading: SessionContextReading,
        turn_position: Option<usize>,
        merge: impl FnOnce(Option<&SessionContextReading>, &mut SessionContextReading) -> bool,
    ) {
        let session_id = reading.session_id;
        let mut queued = None;
        self.open_sessions.publish_if_open(session_id, || {
            let compacting = lock(&self.compacting);
            let held = self.readings.latest(&session_id);
            if merge(held.as_ref(), &mut reading) {
                queued = self.hold_locked(&compacting, reading, turn_position);
            }
        });
        if let Some((write, pending)) = queued {
            tokio::spawn(settle_kept_write(
                Arc::clone(&self.kept_writes),
                session_id,
                write,
                pending,
            ));
        }
    }

    // Holds `reading` as its session's latest under `compacting`, the publish's own lock, which
    // outdates every settings reading of the session still reading its kept row, and answers the
    // queued write of its kept row, if it changed or the last write failed.
    fn hold_locked(
        &self,
        compacting: &HashSet<SessionId>,
        mut reading: SessionContextReading,
        turn_position: Option<usize>,
    ) -> Option<(u64, Result<PendingWrite, WriteError>)> {
        let session_id = reading.session_id;
        lock(&self.settings_merges).by_session.remove(&session_id);
        reading.is_compacting = compacting.contains(&session_id);
        let replaced = self.readings.publish(session_id, reading.clone());
        let mut kept_writes = lock(&self.kept_writes);
        if turn_position.is_none()
            && replaced.is_some_and(|held| is_same_kept_reading(&held, &reading))
            && !kept_writes.has_failed(session_id)
        {
            return None;
        }
        let write = kept_writes.start(session_id);
        let pending = self.writer.enqueue(
            WriteJob {
                statements: vec![keep_reading_statement(&reading, turn_position)],
                events: Vec::new(),
            },
            None,
        );
        Some((write, pending))
    }

    // Holds the settings reading `reading`, numbered `merge`, with the usage of its session's kept
    // row on the same window, unless another reading was held since, which is newer; a row that
    // cannot be read is logged and the reading held with no usage.
    async fn merge_with_kept(&self, mut reading: SessionContextReading, merge: u64) {
        let session_id = reading.session_id;
        let kept = self
            .pool
            .read(ReadLength::Short, move |reader| {
                read_kept_reading(reader, session_id).map_err(ReadingFollowError::from)
            })
            .await;
        match kept {
            Ok(Some(kept)) => keep_usage_of_same_window(&mut reading, &kept),
            Ok(None) => {}
            Err(error) => tracing::warn!(
                session_id = %session_id,
                error = &error as &(dyn Error + 'static),
                "a session's kept context reading could not be read for its usage"
            ),
        }
        let mut queued = None;
        self.open_sessions.publish_if_open(session_id, || {
            let compacting = lock(&self.compacting);
            if lock(&self.settings_merges).by_session.get(&session_id) != Some(&merge) {
                return;
            }
            queued = self.hold_locked(&compacting, reading, None);
        });
        if let Some((write, pending)) = queued {
            tokio::spawn(settle_kept_write(
                Arc::clone(&self.kept_writes),
                session_id,
                write,
                pending,
            ));
        }
    }
}

impl SettingsMerges {
    /// Numbers a new settings reading of `session_id` that reads the kept row, now its newest.
    fn start(&mut self, session_id: SessionId) -> u64 {
        let merge = self.next_merge;
        self.next_merge += 1;
        self.by_session.insert(session_id, merge);
        merge
    }
}

// Only the same provider can reuse usage on a matching window.
fn keep_usage_of_same_window(
    published: &mut SessionContextReading,
    source: &SessionContextReading,
) {
    if published.provider == source.provider && published.window_tokens == source.window_tokens {
        published.usage.clone_from(&source.usage);
    }
}

impl KeptWrites {
    /// Whether `session_id`'s newest write failed.
    fn has_failed(&self, session_id: SessionId) -> bool {
        self.by_session
            .get(&session_id)
            .is_some_and(|newest| newest.has_failed)
    }

    /// Numbers a new write of `session_id`'s kept row, now its newest.
    fn start(&mut self, session_id: SessionId) -> u64 {
        let write = self.next_write;
        self.next_write += 1;
        let failures = match self.by_session.remove(&session_id) {
            Some(newest) => newest.failures,
            None => FailureEpisode::default(),
        };
        self.by_session.insert(
            session_id,
            KeptWrite {
                write,
                has_failed: false,
                failures,
            },
        );
        write
    }

    /// Records how `session_id`'s write numbered `write` ended: a failure is kept where it is
    /// still the newest, and its success lets the session go. Answers whether a failure begins a
    /// run of the session's failures, which is logged.
    fn settle(&mut self, session_id: SessionId, write: u64, has_failed: bool) -> bool {
        let Some(newest) = self.by_session.get_mut(&session_id) else {
            return has_failed;
        };
        let is_newest = newest.write == write;
        if !has_failed {
            if is_newest {
                self.by_session.remove(&session_id);
            }
            return false;
        }
        newest.has_failed |= is_newest;
        newest.failures.is_first_failure()
    }
}

// Lets go `session_id`'s held reading, its compacting state and its writes' outcome.
fn release_session(
    readings: &LatestReadings<SessionId, SessionContextReading>,
    compacting: &Mutex<HashSet<SessionId>>,
    kept_writes: &Mutex<KeptWrites>,
    session_id: SessionId,
) {
    lock(compacting).remove(&session_id);
    readings.release(&session_id);
    lock(kept_writes).by_session.remove(&session_id);
}

// Whether `held` and `published` keep as the same row: the session is the row's key, and whether a
// compaction runs is never kept.
fn is_same_kept_reading(held: &SessionContextReading, published: &SessionContextReading) -> bool {
    let SessionContextReading {
        session_id: _,
        provider,
        window_tokens,
        compaction,
        usage,
        is_compacting: _,
    } = held;
    *provider == published.provider
        && *window_tokens == published.window_tokens
        && *compaction == published.compaction
        && *usage == published.usage
}

fn position_value(position: usize) -> Value {
    Value::Integer(i64::try_from(position).expect("a turn index fits the process address space"))
}

// The statement that keeps `reading` as its session's row, in place of the one kept; whether a
// compaction runs is never kept.
fn keep_reading_statement(
    reading: &SessionContextReading,
    turn_position: Option<usize>,
) -> WriteStatement {
    let SessionContextReading {
        session_id,
        provider,
        window_tokens,
        compaction,
        usage,
        is_compacting: _,
    } = reading;
    let compaction = compaction.as_ref();
    let usage = usage.as_ref().map_or(Value::Null, |usage| {
        Value::Text(serde_json::to_string(usage).expect("a typed context usage writes as JSON"))
    });
    WriteStatement {
        sql: Cow::Borrowed(KEEP_READING_SQL.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@provider", provider.as_str()),
            (
                Cow::Borrowed("@turnPosition"),
                position_value(turn_position.unwrap_or(0)),
            ),
            (
                Cow::Borrowed("@windowTokens"),
                Value::from(window_tokens.map(i64::from)),
            ),
            (
                Cow::Borrowed("@modelWindowTokens"),
                Value::from(compaction.map(|bound| i64::from(bound.model_window_tokens))),
            ),
            (
                Cow::Borrowed("@boundPercent"),
                Value::from(compaction.map(|bound| bound.bound_percent.get())),
            ),
            (
                Cow::Borrowed("@topStopPercent"),
                Value::from(compaction.map(|bound| bound.top_stop_percent.get())),
            ),
            (
                Cow::Borrowed("@bottomStopPercent"),
                Value::from(
                    compaction
                        .and_then(|bound| bound.bottom_stop_percent)
                        .map(Percent::get),
                ),
            ),
            (
                Cow::Borrowed("@sessionOverride"),
                Value::from(compaction.map(|bound| i64::from(bound.session_override))),
            ),
            (Cow::Borrowed("@usage"), usage),
        ]),
        expected_row_count: None,
    }
}

// Awaits the write `queued`, numbered `write`, keeping `session_id`'s reading, records how it
// ended in `kept_writes`, and logs a failure that begins a run of the session's failures.
async fn settle_kept_write(
    kept_writes: Arc<Mutex<KeptWrites>>,
    session_id: SessionId,
    write: u64,
    queued: Result<PendingWrite, WriteError>,
) {
    let failure = match queued {
        Ok(pending) => pending.await.err(),
        Err(refused) => Some(refused),
    };
    let is_first_failure = lock(&kept_writes).settle(session_id, write, failure.is_some());
    if let Some(error) = failure
        && is_first_failure
    {
        tracing::warn!(
            session_id = %session_id,
            error = &error as &(dyn Error + 'static),
            "a session's context reading could not be kept; each later reading is written \
             again, and logged again only after one is kept"
        );
    }
}

// Whether `error` is a stored value that does not read back as its type, rather than SQLite
// refusing the read.
fn is_stored_value_fault(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
    )
}

// `session_id`'s kept reading read on `reader`, not compacting, or `None` where none is kept.
// Fails when SQLite refuses the read or a stored value does not read as its type.
fn read_kept_reading(
    reader: &Connection,
    session_id: SessionId,
) -> rusqlite::Result<Option<SessionContextReading>> {
    reader
        .prepare_cached(SELECT_KEPT_READING_SQL)?
        .query_row(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| {
                Ok(SessionContextReading {
                    session_id,
                    provider: text_column(row, 7, closed_word)?,
                    window_tokens: optional_safe_int_column(row, 0)?,
                    compaction: if let Some(model_window_tokens) = optional_safe_int_column(row, 6)?
                    {
                        Some(SessionCompactionBound {
                            model_window_tokens,
                            bound_percent: real_column(row, 1, "bound", Percent::new)?,
                            top_stop_percent: real_column(row, 2, "top stop", Percent::new)?,
                            bottom_stop_percent: optional_real_column(
                                row,
                                3,
                                "bottom stop",
                                Percent::new,
                            )?,
                            session_override: row.get(4)?,
                        })
                    } else {
                        None
                    },
                    usage: optional_text_column(row, 5, |text| {
                        serde_json::from_str::<SessionContextUsage>(&text)
                            .map_err(StoredJsonFault::from)
                    })?,
                    is_compacting: false,
                })
            },
        )
        .optional()
}

#[cfg(test)]
mod tests;
