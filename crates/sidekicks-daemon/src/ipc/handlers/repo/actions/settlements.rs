//! A completed hosting tool call invalidates the shared view even without an
//! open Review pane. Only a verified create with a matching host URL also settles.
//! No command text or output is ever used to launch a program.

use std::error::Error;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, Weak};

use lru::LruCache;
use rusqlite::Connection;
use sidekicks_contracts::event::envelope::{EventEnvelope, HydratedSessionEventContent};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::git::hosting::{ChangeRequestIdentity, ChangeRequestSummary, GitHostKind};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostingAddress};
use sidekicks_contracts::provider::tool_call::{ToolCallActionKind, ToolCallId};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::web_address::WebAddress;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, SessionEventReads};
use sidekicks_workspace::git::actions::Settlement;
use sidekicks_workspace::git::process::hosting::{GitHosting, HostingWrite, hosting_write};
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::git::worktree::watch::WatchTarget;
use sidekicks_workspace::working_folder::read_working_folder;
use tokio::sync::mpsc;

use super::super::diff::commit_session;
use super::Actions;

type Failure = Box<dyn Error + Send + Sync>;

const ACTIVE_CALLS: usize = 128;

struct Finished {
    session: SessionId,
    run: RunId,
    call: ToolCallId,
    sequence: i64,
    create: Option<GitHostKind>,
}

/// The writer only correlates ids. Reads run serially off the commit pump and
/// the queue closes with the service's single follower.
pub(super) fn follow(
    followers: &Arc<SessionEventFollowers>,
    service: Weak<Actions>,
    damage: Arc<DamagedFromSequenceReader>,
) -> FollowerAttachment {
    let calls = Mutex::new(LruCache::new(
        NonZeroUsize::new(ACTIVE_CALLS).expect("positive bound"),
    ));
    let (send, mut receive) = mpsc::channel::<Finished>(ACTIVE_CALLS);
    tokio::spawn(async move {
        while let Some(done) = receive.recv().await {
            let Some(actions) = service.upgrade() else {
                break;
            };
            if let Err(error) = done.refresh(&actions, Arc::clone(&damage)).await {
                tracing::warn!(
                    error = &*error as &(dyn Error + 'static),
                    "could not verify the result of a hosting command"
                );
            }
        }
    });
    followers.follow_all(move |event| {
        let kind = event.envelope.event_type();
        if !matches!(
            kind,
            SessionEventType::AgentToolCallInvoked
                | SessionEventType::AgentToolCallCompleted
                | SessionEventType::AgentToolCallFailed
        ) {
            return Ok(());
        }
        let payload = event.envelope.payload();
        let Some(run) = event.envelope.run().map(|run| run.run_id) else {
            return Ok(());
        };
        let session = event.envelope.session_id();
        let Some(call) = payload
            .get("toolCallId")
            .and_then(serde_json::Value::as_str)
        else {
            return Ok(());
        };
        let key = (session, run, ToolCallId::new(call.to_owned())?);
        let reported = payload.get("action").and_then(|action| {
            if action.get("kind")?.as_str()? != <&'static str>::from(ToolCallActionKind::Command) {
                return None;
            }
            hosting_write(action.get("subject")?.as_str()?)
        });
        if kind == SessionEventType::AgentToolCallInvoked {
            if let Some(write) = reported {
                lock(&calls).put(key, write);
            }
            return Ok(());
        }
        let pending = lock(&calls).pop(&key);
        let Some(write) = reported.or(pending) else {
            return Ok(());
        };
        let create = match (kind, write) {
            (SessionEventType::AgentToolCallCompleted, HostingWrite::Create(host)) => Some(host),
            _ => None,
        };
        let finished = Finished {
            session,
            run,
            call: key.2,
            sequence: i64::from(event.sequence),
            create,
        };
        if send.try_send(finished).is_err() {
            tracing::warn!("could not queue a hosting command refresh");
        }
        Ok(())
    })
}

impl Finished {
    async fn refresh(
        self,
        actions: &Actions,
        damage: Arc<DamagedFromSequenceReader>,
    ) -> Result<(), Failure> {
        let session = self.session;
        let run = self.run;
        let Some((target, source)) = actions
            .reads
            .read(ReadLength::Short, move |reader| owner(reader, session, run))
            .await?
        else {
            return Ok(());
        };
        let place = target.place.as_ref();
        let git = actions.git.clone().running_guests_only();
        source.verify_bound(&git, place).await?;
        actions.requests.refresh((place, &target.folder), None);
        let Some(kind) = self.create else {
            return Ok(());
        };
        let host = GitHosting::open(&git, place, &target.folder, &actions.reads).await?;
        if host.kind() != kind {
            return Ok(());
        }
        let Some(branch) = host.branch().await? else {
            return Ok(());
        };
        let rows = host.summaries(&branch).await?;
        let mount = target.repo_mount_id;
        let original = source.clone();
        let Some((number, url)) = actions
            .reads
            .read(ReadLength::Long, move |reader| {
                let reads = SessionEventReads::new(reader, damage.as_ref());
                let _snapshot = reads.snapshot()?;
                if owner(reader, session, run)?.is_none_or(|(_, source)| source != original) {
                    return Ok::<_, Failure>(None);
                }
                let mut page = reads.read_hydrated_rows(&session, self.sequence - 1, 1)?;
                let mut report = Report::new(&rows);
                if let Some(oversized) = page.oversized {
                    if !self.matches(&oversized.event)? {
                        return Ok(None);
                    }
                    oversized.stream(reader, |text| {
                        report.take(text);
                        Ok(())
                    })?;
                } else if let Some(row) = page.events.pop()
                    && self.matches(&row.event)?
                    && let HydratedSessionEventContent::Available { body, .. } = row.content
                {
                    report.take(&body);
                }
                Ok(report.finish())
            })
            .await?
        else {
            return Ok(());
        };
        let _held = actions.transition_lock.acquire(session).await;
        actions.require_owner(session).await?;
        source.verify_bound(&git, place).await?;
        Settlement::opened(session, mount, kind, number, url, Some(run))
            .publish(&actions.appender, Vec::new())
            .await?;
        Ok(())
    }

    fn matches(&self, event: &EventEnvelope) -> Result<bool, Failure> {
        if i64::from(event.sequence) != self.sequence {
            return Ok(false);
        }
        let SessionEvent::AgentToolCallCompleted(done) = SessionEvent::from_envelope(event)? else {
            return Ok(false);
        };
        Ok(done.session_id == self.session
            && done.run_id == self.run
            && done.tool_call_id.as_ref() == Some(&self.call))
    }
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

// The hosting CLIs print the created URL on its own line. Match even across
// stored frames, retaining at most the longest address reported by this host.
struct Report<'a> {
    rows: &'a [ChangeRequestSummary],
    longest: usize,
    line: String,
    overflow: bool,
    found: Option<&'a ChangeRequestSummary>,
    ambiguous: bool,
}

impl<'a> Report<'a> {
    fn new(rows: &'a [ChangeRequestSummary]) -> Self {
        let longest = rows
            .iter()
            .filter_map(|row| row.url.as_ref())
            .map(|url| url.0.as_str().len())
            .max()
            .unwrap_or(0);
        Self {
            rows,
            longest,
            line: String::new(),
            overflow: false,
            found: None,
            ambiguous: false,
        }
    }

    fn take(&mut self, text: &str) {
        for part in text.split_inclusive('\n') {
            self.overflow |= self.line.len() + part.len() > self.longest + 2;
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
            && let Some(row) = self
                .rows
                .iter()
                .find(|row| row.number == request.number && row.url.as_ref() == Some(&request.url))
        {
            self.ambiguous |= self.found.is_some_and(|old| old.number != row.number);
            self.found = Some(row);
        }
        self.line.clear();
        self.overflow = false;
    }

    fn finish(mut self) -> Option<(ChangeRequestNumber, HostingAddress)> {
        self.end_line();
        let row = self.found.filter(|_| !self.ambiguous)?;
        Some((row.number, row.url.clone()?))
    }
}
