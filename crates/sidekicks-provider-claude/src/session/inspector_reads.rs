//! What a Claude Code session's processes showed the inspector, kept from each spawn until the
//! session closes: the memory files its last context read named, the memory store folders its
//! last `system/init` named, Claude Code's own `Auto memory` answer from its last process, and the
//! hooks that process listed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{SessionAutoMemoryReading, SessionHookListResponse};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::process_identity::ProviderProcessIdentity;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use crate::session::errors::record_unheard_claude_failure;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::hook_listing::read_claude_hook_listing;
use crate::session::memory::read_claude_memory_dialog;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::ClaudeControlRequest;

/// The memory a session's last process and its last context read showed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeKeptMemory {
    /// The memory files the last context read named.
    pub(crate) files: Vec<FilesystemPath>,
    /// The memory store folders the last `system/init` named.
    pub(crate) stores: Vec<FilesystemPath>,
    /// Claude Code's own `Auto memory` answer from the last process; never `listedAtNextStart`.
    pub(crate) auto_memory: SessionAutoMemoryReading,
    /// The switch most recently applied to the process; `None` where it was never set.
    pub(crate) applied_switch: Option<bool>,
}

/// The hooks a session's last process listed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ClaudeKeptHookListing {
    /// No process since the daemon started.
    NoProcess,
    /// The last process listed nothing the daemon could read.
    Unread,
    /// Its listing.
    Listed(SessionHookListResponse),
}

// What one session's last process showed.
struct ClaudeKeptInspection {
    process: ProviderProcessIdentity,
    files: Vec<FilesystemPath>,
    stores: Vec<FilesystemPath>,
    applied_switch: Option<bool>,
    needs_memory_relaunch: bool,
    initial_memory: Option<bool>,
    /// The last process's `Auto memory` answer, `None` while it is under way.
    auto_memory: watch::Sender<Option<SessionAutoMemoryReading>>,
    /// The last process's listing, `None` while it is under way; never `NoProcess`.
    hook_listing: watch::Sender<Option<ClaudeKeptHookListing>>,
}

/// What each Claude Code session's processes showed the inspector, in memory until the session
/// closes or is purged.
#[derive(Default)]
pub(crate) struct ClaudeInspectorReads {
    sessions: Mutex<HashMap<SessionId, ClaudeKeptInspection>>,
}

impl ClaudeInspectorReads {
    /// Keeps what `live`'s start showed in place of its predecessor's, the memory files kept until
    /// its first context read and the store folders until its first `system/init`, and asks it for
    /// its `Auto memory` answer and its hooks; returns at once.
    pub(crate) fn keep_spawn(
        self: &Arc<Self>,
        live: &Arc<LiveClaudeSession>,
        sources: &Arc<ClaudeSpawnSources>,
    ) {
        {
            let mut sessions = lock(&self.sessions);
            let (files, stores) = sessions
                .get(&live.session_id)
                .map_or_default(|kept| (kept.files.clone(), kept.stores.clone()));
            // The replaced entry's senders drop here, which ends a read waiting on its answers.
            sessions.insert(
                live.session_id,
                ClaudeKeptInspection {
                    process: live.process_identity,
                    files,
                    stores,
                    applied_switch: live.spawn_bound_legs.auto_memory,
                    needs_memory_relaunch: false,
                    initial_memory: None,
                    auto_memory: watch::Sender::new(None),
                    hook_listing: watch::Sender::new(None),
                },
            );
        }
        let reads = Arc::clone(self);
        let live = Arc::clone(live);
        let sources = Arc::clone(sources);
        // The memory request is written first, so a start's requests are all written once its
        // hooks listing is.
        tokio::spawn(async move {
            tokio::join!(
                biased;
                reads.ask_auto_memory(&live, live.spawn_bound_legs.auto_memory, false),
                reads.list_hooks(&live, &sources)
            );
        });
    }

    /// Whether a live setting also changed launch-only notes, grants or inherited variables.
    pub(crate) fn needs_memory_relaunch(&self, live: &LiveClaudeSession) -> bool {
        lock(&self.sessions)
            .get(&live.session_id)
            .is_some_and(|kept| kept.process == live.process_identity && kept.needs_memory_relaunch)
    }

    /// The answer before the first live change, to undo a change from an unset switch.
    pub(crate) fn initial_memory(&self, live: &LiveClaudeSession) -> Option<bool> {
        lock(&self.sessions)
            .get(&live.session_id)
            .filter(|kept| kept.process == live.process_identity)
            .and_then(|kept| kept.initial_memory)
    }

    /// An unreadable dialog gets another attempt when the section opens. A startup request
    /// still in progress supplies this opening's answer itself.
    pub(crate) async fn retry_unread_memory(&self, live: &LiveClaudeSession) {
        let retry = lock(&self.sessions)
            .get(&live.session_id)
            .filter(|kept| {
                kept.process == live.process_identity
                    && matches!(
                        kept.auto_memory.borrow().as_ref(),
                        Some(SessionAutoMemoryReading::Unread { .. })
                    )
            })
            .map(|kept| (kept.applied_switch, kept.needs_memory_relaunch));
        if let Some((switch, needs_relaunch)) = retry {
            self.ask_auto_memory(live, switch, needs_relaunch).await;
        }
    }

    /// Refreshes the kept dialog after startup or a live press. A failed read settles as unread.
    pub(crate) async fn ask_auto_memory(
        &self,
        live: &LiveClaudeSession,
        switch: Option<bool>,
        needs_relaunch: bool,
    ) {
        let answer = match live
            .channel
            .send_control_request(ClaudeControlRequest::GetMemoryDialog {})
            .await
        {
            Ok(answer) => read_claude_memory_dialog(answer.response.as_deref()),
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the memory dialog read",
                    &error,
                );
                SessionAutoMemoryReading::Unread {
                    enabled: None,
                    can_change: None,
                    status: None,
                }
            }
        };
        // A later process's entry keeps its own answer.
        if let Some(kept) = lock(&self.sessions)
            .get_mut(&live.session_id)
            .filter(|kept| kept.process == live.process_identity)
        {
            if kept.initial_memory.is_none()
                && switch == live.spawn_bound_legs.auto_memory
                && let SessionAutoMemoryReading::Read { enabled, .. } = &answer
            {
                kept.initial_memory = Some(*enabled);
            }
            kept.applied_switch = switch;
            kept.needs_memory_relaunch = needs_relaunch;
            kept.auto_memory.send_replace(Some(answer));
        }
    }

    // The listing at process start settles even when its catalog cannot be read on retry.
    // Claude Code's hooks are kept for the session, so no inspector
    // opening sends one; the control request's own deadline bounds the send.
    async fn list_hooks(&self, live: &LiveClaudeSession, sources: &ClaudeSpawnSources) {
        let outcome = match crate::hooks::interrupt::read_catalog(live, sources).await {
            Ok(answer) => {
                let legs = &live.spawn_bound_legs;
                // An unreadable reply is not recorded, as the context read leaves one.
                match sources
                    .read_settings_sources(
                        legs.host_config_folder()
                            .expect("every Claude Code home names its config folder"),
                        &legs.working_directory,
                        legs.guest.as_deref(),
                    )
                    .await
                {
                    Err(refusal) => {
                        record_unheard_claude_failure(
                            DriverDiagnosticKind::ProcessReportFailed,
                            live.session_id,
                            "a hooks listing's repository read",
                            &refusal,
                        );
                        ClaudeKeptHookListing::Unread
                    }
                    Ok(reading) => match read_claude_hook_listing(
                        live.session_id,
                        answer.response.as_deref(),
                        &reading.sources(),
                    )
                    .await
                    {
                        Some(listing) => {
                            for unread in &listing.unread {
                                record_unheard_claude_failure(
                                    DriverDiagnosticKind::ProcessReportFailed,
                                    live.session_id,
                                    "a hooks listing's settings read",
                                    unread,
                                );
                            }
                            ClaudeKeptHookListing::Listed(listing.response)
                        }
                        None => ClaudeKeptHookListing::Unread,
                    },
                }
            }
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    live.session_id,
                    "the hooks listing",
                    &error,
                );
                ClaudeKeptHookListing::Unread
            }
        };
        // A later process's entry keeps its own listing.
        if let Some(kept) = lock(&self.sessions)
            .get(&live.session_id)
            .filter(|kept| kept.process == live.process_identity)
        {
            kept.hook_listing.send_replace(Some(outcome));
        }
    }

    /// Keeps the memory files a context read of `session_id` named; with no entry, the session
    /// closed or no process was adopted, it keeps nothing.
    pub(crate) fn keep_memory_files(&self, session_id: SessionId, files: Vec<FilesystemPath>) {
        if let Some(kept) = lock(&self.sessions).get_mut(&session_id) {
            kept.files = files;
        }
    }

    /// Keeps the memory store folders a `system/init` of `session_id` named; with no entry, the
    /// session closed or no process was adopted, it keeps nothing.
    pub(crate) fn keep_memory_stores(&self, session_id: SessionId, stores: Vec<FilesystemPath>) {
        if let Some(kept) = lock(&self.sessions).get_mut(&session_id) {
            kept.stores = stores;
        }
    }

    /// The memory `session_id`'s last process and context read showed; `None` with no process
    /// since the daemon started. It waits only while that process's `Auto memory` answer is under
    /// way, which the control request's deadline bounds; it never asks for one.
    pub(crate) async fn kept_memory(&self, session_id: SessionId) -> Option<ClaudeKeptMemory> {
        loop {
            let (process, mut answer) = lock(&self.sessions)
                .get(&session_id)
                .map(|kept| (kept.process, kept.auto_memory.subscribe()))?;
            // A closed sender means the session was forgotten or a later process took its place,
            // so the entry is looked up again.
            let Ok(settled) = answer.wait_for(Option::is_some).await else {
                continue;
            };
            let auto_memory = settled
                .clone()
                .expect("the wait answers only a settled answer");
            drop(settled);
            let sessions = lock(&self.sessions);
            let kept = sessions.get(&session_id)?;
            // A later process settles its own answer, read on the next look.
            if kept.process != process {
                continue;
            }
            return Some(ClaudeKeptMemory {
                files: kept.files.clone(),
                stores: kept.stores.clone(),
                auto_memory,
                applied_switch: kept.applied_switch,
            });
        }
    }

    /// The hooks `session_id`'s last process listed. It waits only while that listing is under
    /// way, which the control request's deadline bounds; it never sends a listing.
    pub(crate) async fn kept_hook_listing(&self, session_id: SessionId) -> ClaudeKeptHookListing {
        loop {
            let Some(mut listing) = lock(&self.sessions)
                .get(&session_id)
                .map(|kept| kept.hook_listing.subscribe())
            else {
                return ClaudeKeptHookListing::NoProcess;
            };
            // A closed sender means the session was forgotten or a later process took its place,
            // so the entry is looked up again.
            if let Ok(settled) = listing.wait_for(Option::is_some).await {
                return settled
                    .clone()
                    .expect("the wait answers only a settled listing");
            }
        }
    }

    /// Forgets `session_id`'s rows; called only when the session closes or is purged, never when
    /// a process ends.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        lock(&self.sessions).remove(&session_id);
    }
}
