//! Recover hosting commands from the same committed log that drives the live follower.
//! The log stores both ends. No command text or output is ever used to launch a program.

use std::collections::HashSet;
use std::error::Error;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use garde::Validate as _;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::declared_variants::ToolActivityPayload;
use sidekicks_contracts::event::envelope::HydratedSessionEventContent;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::git::hosting::ChangeRequestIdentity;
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::provider::tool_call::{ToolCallAction, ToolCallActionKind, ToolCallId};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state;
use sidekicks_store::database::schema::{COMMAND_ACTION_SQL, SESSION_EVENTS_TABLE};
use sidekicks_store::events::session::followers::SessionEventFollowers;
use sidekicks_store::events::session::insert::TOOL_CALL_ID_PAYLOAD_KEY;
use sidekicks_store::events::session::ownership::{forwarded, writable, writable_statement};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, SELECTED_COLUMNS, SessionEventReads, SessionLogReadError,
    readable_event_sql, session_read_bound,
};
use sidekicks_store::events::session::skipped_ranges::outside_skipped_ranges_sql;
use sidekicks_workspace::git::actions::{Checkout, Settlement};
use sidekicks_workspace::git::links;
use sidekicks_workspace::git::process::hosting::{HostingError, HostingWrite, hosting_write};
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::watch::WatchTarget;
use sidekicks_workspace::working_folder::read_working_folder;
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use super::super::diff::commit_session;
use super::Actions;

type Failure = Box<dyn Error + Send + Sync>;

const BATCH: usize = 128;
const RETRY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Finished {
    session: SessionId,
    sequence: i64,
}

struct Command {
    run: RunId,
    write: HostingWrite,
    succeeded: bool,
}

#[derive(Clone, Copy)]
enum CommandCursor {
    Start,
    Next { after: i64, through: i64 },
}

// Seek directly to the next command, even across a very large answer or copied transcript.
// Fix the end in the first page's snapshot. The follower and its overflow replay cover
// later commands, so continuous arrivals cannot postpone retries indefinitely.
static COMMANDS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH scan(last_rowid) AS (
             SELECT COALESCE(@through, (SELECT MAX(rowid) FROM {SESSION_EVENTS_TABLE}))
         )
         SELECT rowid, session_id, sequence, run_id, payload, (SELECT last_rowid FROM scan)
           FROM {SESSION_EVENTS_TABLE} AS event WHERE {predicate}
            AND rowid>@after AND rowid<=(SELECT last_rowid FROM scan) AND {readable}
          ORDER BY rowid LIMIT {BATCH}",
        predicate = COMMAND_ACTION_SQL.as_str(),
        readable = outside_skipped_ranges_sql("event")
    )
});

// Providers may close a background call more than once and reuse its id later.
// Only the last outcome before the next invocation belongs to this command.
static OUTCOME: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT event.sequence FROM {SESSION_EVENTS_TABLE} AS event
          WHERE event.session_id=@session AND event.run_id=@run AND event.sequence>=@start
            AND event.type IN ('{completed}', '{failed}')
            AND event.historical=0 AND event.joins_sequence IS NULL
            AND {readable}
            AND json_valid(event.payload)
            AND json_type(event.payload,'$.{TOOL_CALL_ID_PAYLOAD_KEY}')='text'
            AND json_extract(event.payload,'$.{TOOL_CALL_ID_PAYLOAD_KEY}')=@call
            AND NOT EXISTS (SELECT 1 FROM {SESSION_EVENTS_TABLE} AS opening
                WHERE opening.session_id=@session AND opening.run_id=@run
                  AND opening.type='{invoked}' AND opening.sequence>@start
                  AND opening.sequence<event.sequence AND json_valid(opening.payload)
                  AND json_type(opening.payload,'$.{TOOL_CALL_ID_PAYLOAD_KEY}')='text'
                  AND json_extract(opening.payload,'$.{TOOL_CALL_ID_PAYLOAD_KEY}')=@call)
          ORDER BY event.sequence DESC LIMIT 1",
        completed = SessionEventType::AgentToolCallCompleted.as_str(),
        failed = SessionEventType::AgentToolCallFailed.as_str(),
        invoked = SessionEventType::AgentToolCallInvoked.as_str(),
        readable = readable_event_sql("event")
    )
});

fn latest_outcome(
    reader: &Connection,
    session: SessionId,
    run: RunId,
    call: &ToolCallId,
    start: i64,
    bound: i64,
) -> rusqlite::Result<Option<i64>> {
    reader
        .prepare_cached(&OUTCOME)?
        .query_row(
            named_params! {
                "@session": session.text().as_str(),
                "@run": run.text().as_str(),
                "@call": call.as_str(),
                "@start": start,
                "@read_bound": bound,
            },
            |row| row.get(0),
        )
        .optional()
}

fn command_write(action: Option<ToolCallAction>) -> Option<HostingWrite> {
    let ToolCallAction {
        kind: ToolCallActionKind::Command,
        subject: Some(subject),
        ..
    } = action?
    else {
        return None;
    };
    hosting_write(subject.as_str())
}

fn page(
    reader: &Connection,
    damage: &DamagedFromSequenceReader,
    cursor: CommandCursor,
) -> Result<(Option<CommandCursor>, Vec<Finished>), Failure> {
    let (after, through) = match cursor {
        CommandCursor::Start => (0, None),
        CommandCursor::Next { after, through } => (after, Some(through)),
    };
    let mut commands = reader.prepare_cached(&COMMANDS)?;
    let mut rows = commands.query(named_params! { "@after": after, "@through": through })?;
    let mut next = None;
    let mut results = Vec::new();
    while let Some(row) = rows.next()? {
        // Advance even over malformed candidates. Only a database failure retries the page.
        let after = row.get(0)?;
        let through = row.get(5)?;
        next = (after < through).then_some(CommandCursor::Next { after, through });
        let Ok(id) = row.get_ref(1)?.as_str() else {
            continue;
        };
        let Ok(session) = SessionId::new(id) else {
            continue;
        };
        let start: i64 = row.get(2)?;
        let bound = session_read_bound(damage, &session, None);
        if !(0..bound).contains(&start) {
            continue;
        }
        let (Ok(run), Ok(payload)) = (row.get_ref(3)?.as_str(), row.get_ref(4)?.as_bytes()) else {
            continue;
        };
        let Ok(activity) = serde_json::from_slice::<ToolActivityPayload>(payload) else {
            continue;
        };
        if activity.session_id != session
            || activity.run_id.text().as_str() != run
            || activity.validate().is_err()
        {
            continue;
        }
        let Some(call) = activity.tool_call_id else {
            continue;
        };
        if matches!(
            command_write(activity.action),
            Some(HostingWrite::Create(_))
        ) && let Some(sequence) =
            latest_outcome(reader, session, activity.run_id, &call, start, bound)?
        {
            results.push(Finished { session, sequence });
        }
    }
    Ok((next, results))
}

/// Install before the first page. Overflow requests another pass, including any
/// invocation that finished while the first pass was reading an earlier page.
pub(super) fn start(
    actions: Arc<Actions>,
    followers: &Arc<SessionEventFollowers>,
    stop: CancellationToken,
) {
    let (send, mut receive) = mpsc::channel(BATCH);
    let replay = Arc::new(Notify::new());
    let signal = Arc::clone(&replay);
    let events = followers.follow_all(move |event| {
        if event.envelope.is_historical() {
            return Ok(());
        }
        let kind = event.envelope.event_type();
        if kind == SessionEventType::SessionReactivated {
            signal.notify_one();
        } else if matches!(
            kind,
            SessionEventType::AgentToolCallCompleted | SessionEventType::AgentToolCallFailed
        ) && event
            .envelope
            .payload()
            .contains_key(TOOL_CALL_ID_PAYLOAD_KEY)
        {
            let done = Finished {
                session: event.envelope.session_id(),
                sequence: i64::from(event.sequence),
            };
            if send.try_send(done).is_err() {
                signal.notify_one();
            }
        }
        Ok(())
    });
    tokio::spawn(async move {
        let _events = events;
        let mut cursor = Some(CommandCursor::Start);
        let mut backlog = Vec::new();
        let mut delayed = HashSet::new();
        let mut rescan = false;
        let mut retry = None;
        while !stop.is_cancelled() {
            // Restarting between pages would starve commands beyond a full retry queue.
            let pass_finished = cursor.is_none() && backlog.is_empty();
            let (done, live) = tokio::select! {
                () = stop.cancelled() => break,
                Some(done) = receive.recv() => (done, true),
                () = replay.notified(), if pass_finished => {
                    cursor = Some(CommandCursor::Start);
                    continue;
                }
                () = async { if let Some(at) = retry { sleep_until(at).await; } },
                    if retry.is_some() && pass_finished => {
                    if rescan {
                        cursor = Some(CommandCursor::Start);
                        delayed.clear();
                        rescan = false;
                    } else {
                        backlog.extend(delayed.drain());
                    }
                    retry = None;
                    continue;
                }
                () = std::future::ready(()), if !pass_finished => {
                    if let Some(done) = backlog.pop() {
                        (done, false)
                    } else {
                        let pending = cursor.take().expect("a recovery page is pending");
                        let damage = Arc::clone(&actions.damage);
                        let batch = actions.reads.read(ReadLength::Long, move |reader| {
                            page(reader, damage.as_ref(), pending)
                        }).await;
                        match batch {
                            Ok((next, rows)) => {
                                cursor = next;
                                backlog = rows;
                            }
                            Err(error) => {
                                tracing::warn!(
                                    error = &*error as &(dyn Error + 'static),
                                    "could not read hosting commands"
                                );
                                rescan = true;
                                retry = Some(Instant::now() + RETRY);
                            }
                        }
                        continue;
                    }
                }
            };
            // Keep only the affected positions across a freeze. Limit both queues even
            // when the computer stays offline while new commands keep arriving.
            if done.refresh(&actions, live).await {
                if delayed.len() < BATCH {
                    delayed.insert(done);
                } else {
                    rescan = true;
                }
                retry.get_or_insert_with(|| Instant::now() + RETRY);
            } else {
                delayed.remove(&done);
            }
        }
    });
}

static FINISHED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {SELECTED_COLUMNS} FROM {SESSION_EVENTS_TABLE} AS event
          WHERE session_id=@session AND sequence=@sequence AND historical=0 AND {}",
        readable_event_sql("event")
    )
});

static INVOCATION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {SELECTED_COLUMNS} FROM {SESSION_EVENTS_TABLE} AS event
          WHERE session_id=@session AND run_id=@run AND sequence<@sequence
            AND sequence=(SELECT sequence FROM {SESSION_EVENTS_TABLE}
                WHERE session_id=@session AND run_id=@run AND sequence<@sequence
                  AND type='{}' AND json_valid(payload)
                  AND json_type(payload,'$.{TOOL_CALL_ID_PAYLOAD_KEY}')='text'
                  AND json_extract(payload,'$.{TOOL_CALL_ID_PAYLOAD_KEY}')=@call
                ORDER BY sequence DESC LIMIT 1)
            AND historical=0 AND {}",
        SessionEventType::AgentToolCallInvoked.as_str(),
        readable_event_sql("event")
    )
});

impl Finished {
    fn command(
        self,
        reader: &Connection,
        reads: &SessionEventReads<'_, &DamagedFromSequenceReader>,
    ) -> Result<Option<Command>, Failure> {
        let session = self.session;
        let bound = reads.read_bound(&session, None);
        let session_text = session.text();
        let bindings = named_params! {
            "@session": session_text.as_str(),
            "@sequence": self.sequence,
            "@read_bound": bound,
        };
        let Some(event) = reads.read_envelopes(&FINISHED, bindings)?.pop() else {
            return Ok(None);
        };
        let event = SessionEvent::from_envelope(&event)?;
        let (owner, run, call, action, succeeded) =
            if let SessionEvent::AgentToolCallCompleted(done) = event {
                (
                    done.session_id,
                    done.run_id,
                    done.tool_call_id,
                    done.action,
                    true,
                )
            } else if let SessionEvent::AgentToolCallFailed(done) = event {
                (
                    done.session_id,
                    done.run_id,
                    done.tool_call_id,
                    done.action,
                    false,
                )
            } else {
                return Ok(None);
            };
        if owner != session {
            return Ok(None);
        }
        let Some(call) = call else { return Ok(None) };
        let action = if action
            .as_ref()
            .is_some_and(|action| action.subject.is_some())
        {
            action
        } else {
            let run_text = run.text();
            let bindings = named_params! {
                "@session": session_text.as_str(),
                "@run": run_text.as_str(),
                "@sequence": self.sequence,
                "@call": call.as_str(),
                "@read_bound": bound,
            };
            let Some(open) = reads.read_envelopes(&INVOCATION, bindings)?.pop() else {
                return Ok(None);
            };
            let SessionEvent::AgentToolCallInvoked(start) = SessionEvent::from_envelope(&open)?
            else {
                return Ok(None);
            };
            if start.session_id != session
                || start.run_id != run
                || start.tool_call_id.as_ref() != Some(&call)
            {
                return Ok(None);
            }
            start.action
        };
        let Some(write) = command_write(action) else {
            return Ok(None);
        };
        // A newer close may have arrived while the host was answering the first one.
        if succeeded && matches!(write, HostingWrite::Create(_)) {
            let latest = latest_outcome(reader, session, run, &call, self.sequence, bound)?;
            if latest != Some(self.sequence) {
                return Ok(None);
            }
        }
        Ok(Some(Command {
            run,
            write,
            succeeded,
        }))
    }

    fn inspect(
        self,
        reader: &Connection,
        damage: &DamagedFromSequenceReader,
        live: bool,
    ) -> Result<Option<Candidate>, Failure> {
        let session = self.session;
        let reads = SessionEventReads::new(reader, damage);
        let _snapshot = reads.snapshot()?;
        let Some(command) = self.command(reader, &reads)? else {
            return Ok(None);
        };
        if read_session_state(reader, &session)? != Some(SessionState::Active)
            || forwarded(reader, session)?
        {
            return Ok(None);
        }
        let request = match command.write {
            HostingWrite::Create(kind) if command.succeeded => {
                let mut page = reads.read_hydrated_rows(&session, self.sequence - 1, 1)?;
                let mut report = Report::default();
                if let Some(oversized) = page.oversized {
                    if i64::from(oversized.event.sequence) != self.sequence {
                        return Ok(None);
                    }
                    oversized.stream(reader, |text| {
                        report.take(text);
                        Ok(())
                    })?;
                } else if let Some(row) = page.events.pop()
                    && i64::from(row.event.sequence) == self.sequence
                    && let HydratedSessionEventContent::Available { body, .. } = row.content
                {
                    report.take(&body);
                }
                report.finish().filter(|request| request.host_kind == kind)
            }
            HostingWrite::Create(_) | HostingWrite::Refresh => None,
        };
        // A tombstone is as conclusive as a receipt. Never create a new choice on replay.
        let request = match request {
            Some(id)
                if links::portable(reader, session, damage)?
                    .iter()
                    .any(|record| record.link.request == id) =>
            {
                None
            }
            other => other,
        };
        if request.is_none() && !live {
            return Ok(None);
        }
        let Some((target, source)) = owner(reader, session, command.run)? else {
            return Ok(None);
        };
        Ok(Some(Candidate {
            target,
            source,
            run: command.run,
            request,
            frozen: !writable(reader, session)?,
        }))
    }

    async fn read(self, actions: &Actions, live: bool) -> Result<Option<Candidate>, Failure> {
        let damage = Arc::clone(&actions.damage);
        actions
            .reads
            .read(ReadLength::Long, move |reader| {
                self.inspect(reader, damage.as_ref(), live)
            })
            .await
    }

    async fn refresh(self, actions: &Actions, live: bool) -> bool {
        match self.settle(actions, live).await {
            Ok(retry) => retry,
            Err(error) => {
                if error.is::<SessionEventReadError>()
                    || matches!(
                        error.downcast_ref::<SessionLogReadError>(),
                        Some(SessionLogReadError::Malformed(_))
                    )
                {
                    return false;
                }
                if let Some(host) = error.downcast_ref::<HostingError>() {
                    return host.is_retryable() || matches!(host, HostingError::Limited { .. });
                }
                if let Some(failure) = error.downcast_ref::<std::io::Error>()
                    && CheckoutSource::is_mismatch(failure)
                {
                    return false;
                }
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "could not verify the result of a hosting command"
                );
                true
            }
        }
    }

    async fn settle(self, actions: &Actions, live: bool) -> Result<bool, Failure> {
        let Some(candidate) = self.read(actions, live).await? else {
            return Ok(false);
        };
        if candidate.frozen {
            return Ok(candidate.request.is_some());
        }
        let session = self.session;
        let target = &candidate.target;
        let place = target.place.as_ref();
        let git = actions.git.clone().running_guests_only();
        candidate.source.verify_bound(&git, place).await?;
        if live {
            actions.requests.refresh((place, &target.folder), None);
        }
        let Some(request) = candidate.request else {
            return Ok(false);
        };
        let checkout = Checkout::open(git.clone(), Arc::clone(&actions.reads), session).await?;
        if checkout.folder() != (place, target.folder.as_path())
            || checkout.hosting().await?.identity(request.number)? != request
        {
            return Ok(false);
        }
        // The checkout may have switched branches since the command. Confirm the exact
        // repository and URL with the shared, viewer-scoped reader.
        let observed = actions
            .requests
            .observe(&checkout, &request, None, false)
            .await;
        let detail = observed.detail?;
        if links::identify(&detail.url, detail.number)? != request {
            return Ok(false);
        }
        let _held = actions.transition_lock.acquire(session).await;
        let Some(current) = self.read(actions, false).await? else {
            return Ok(false);
        };
        if current.frozen {
            return Ok(true);
        }
        if current.source != candidate.source
            || current.target.repo_mount_id != target.repo_mount_id
            || current.target.place != target.place
            || current.request.as_ref() != Some(&request)
            || current.run != candidate.run
        {
            return Ok(false);
        }
        candidate.source.verify_bound(&git, place).await?;
        Settlement::opened(
            session,
            target.repo_mount_id,
            request.host_kind,
            request.number,
            request.url.clone(),
            Some(candidate.run),
        )
        .publish(&actions.appender, vec![writable_statement(session)])
        .await?;
        actions.requests.link_changed(session, &request);
        Ok(false)
    }
}

struct Candidate {
    run: RunId,
    target: WatchTarget,
    source: CheckoutSource,
    request: Option<ChangeRequestIdentity>,
    frozen: bool,
}

fn owner(
    reader: &Connection,
    session: SessionId,
    run: RunId,
) -> Result<Option<(WatchTarget, CheckoutSource)>, Failure> {
    let folder = read_working_folder(reader, &session)?;
    let Some(repo) = folder
        .repository
        .filter(|repo| repo.is_project() && repo.vcs_type == VcsType::Git)
    else {
        return Ok(None);
    };
    let target = WatchTarget {
        vcs_type: repo.vcs_type,
        folder: repo.checkout().to_owned(),
        repo_mount_id: repo.repo_mount_id,
        place: folder.place,
    };
    let Some((id, source)) = commit_session(reader, run, &target)? else {
        return Ok(None);
    };
    Ok((id == session).then_some((target, source)))
}

// Hosting CLIs print the created URL on its own line. Stream long output without
// retaining the command body or accepting a second, different request.
#[derive(Default)]
struct Report {
    line: String,
    overflow: bool,
    found: Option<ChangeRequestIdentity>,
    ambiguous: bool,
}

impl Report {
    fn take(&mut self, text: &str) {
        for part in text.split_inclusive('\n') {
            self.overflow |= self.line.len() + part.len() > FILE_PATH_MAX_LEN + 2;
            if !self.overflow {
                self.line.push_str(part);
            }
            if part.ends_with('\n') {
                self.end_line();
            }
        }
    }

    fn end_line(&mut self) {
        let line = self.line.trim();
        if !self.overflow
            && line.starts_with("http")
            && let Some(address) = WebAddress::new(line)
            && let Some(request) = ChangeRequestIdentity::from_url(&HostingAddress(address))
        {
            self.ambiguous |= self.found.as_ref().is_some_and(|old| *old != request);
            self.found = Some(request);
        }
        self.line.clear();
        self.overflow = false;
    }

    fn finish(mut self) -> Option<ChangeRequestIdentity> {
        self.end_line();
        self.found.filter(|_| !self.ambiguous)
    }
}
