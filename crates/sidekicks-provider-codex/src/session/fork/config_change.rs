//! Moving a Codex conversation onto a changed config: a level's config keys and the window reach a
//! conversation only through a start, resume or fork, so a change is taken at once and forks the
//! whole conversation with its new config, at once while the session is idle and once its running
//! turn settles otherwise. Several changes before that make one fork. A turn never starts while
//! the fork is owed: it waits for the session to go idle and for the fork, then starts on the fork.
//! The fork claims the session's slot, then runs on the session's task, where the record is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::{RequestedEffort, SelectedModel};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use crate::notification_routing::CodexRoutedFrames;
use crate::session::calls::CodexSessionTask;
use crate::session::errors::CodexError;
use crate::session::fork::{CodexForkDependencies, establish_codex_fork};
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::slots::CodexSessionSlots;
use crate::session::state::CodexSessionRecord;
use crate::transport::diagnostics::CodexTransportDiagnostic;

/// A config fork in flight, shared by every caller waiting on it: `true` once the session moved
/// onto the fork, `false` when it owed none by the time the fork ran.
pub(crate) type CodexConfigFork = Shared<BoxFuture<'static, Result<bool, Arc<CodexError>>>>;

/// The forks each session's conversation owes onto the config its record holds once that changed,
/// never run while a turn runs, starts or is still ending on it.
pub(crate) struct CodexConfigForks {
    slots: Arc<CodexSessionSlots>,
    tasks: TaskTracker,
    /// The fork in flight on each session; never held across an await.
    running: Mutex<HashMap<SessionId, (u64, CodexConfigFork)>>,
    next_fork: Mutex<u64>,
}

impl CodexConfigForks {
    /// The config forks, claiming each session's slot through `slots` and running a fork no
    /// caller waits on as a task of `tasks`.
    pub(crate) fn new(slots: Arc<CodexSessionSlots>, tasks: TaskTracker) -> Self {
        Self {
            slots,
            tasks,
            running: Mutex::new(HashMap::new()),
            next_fork: Mutex::new(0),
        }
    }

    /// Owes the session `record` holds a fork onto the config it holds now; an idle session forks
    /// at once. Called on the session's task.
    pub(crate) fn owe(self: &Arc<Self>, record: &mut CodexSessionRecord) {
        record.is_config_fork_owed = true;
        self.note_turn_settled(record);
    }

    /// Runs the fork `record`'s session owes once nothing runs, starts or ends on it, as a task no
    /// caller waits on; called on the session's task whenever a turn of the session settled.
    pub(crate) fn note_turn_settled(self: &Arc<Self>, record: &CodexSessionRecord) {
        if record.is_turn_in_flight(None)
            || (!record.is_config_fork_owed && !record.needs_browser_reopen())
        {
            return;
        }
        // Apply a session switch only after its running turns finish. A slow or failed
        // fork must not leave the old grant usable from this point on.
        if let Some(proxy) = record.mcp_proxy() {
            proxy.withdraw_disabled(&record.thread_settings.tool_servers);
        }
        let fork = self.fork(record.session_id, &record.inbound);
        self.tasks.spawn(fork);
    }

    /// The fork the session owes, joined when one is in flight: it claims the session's slot, then
    /// runs on the session's task if the session still owes it and is idle there. Fails as the
    /// fork fails, and with `CodexError::SessionClosed` once the session closed before its turn.
    pub(crate) fn fork(
        self: &Arc<Self>,
        session_id: SessionId,
        inbound: &CodexSessionInboundSender,
    ) -> CodexConfigFork {
        let mut running = self.lock_running();
        if let Some((_, in_flight)) = running.get(&session_id) {
            return in_flight.clone();
        }
        let fork_number = {
            let mut next = lock(&self.next_fork);
            *next += 1;
            *next
        };
        let forks = Arc::clone(self);
        let inbound = inbound.clone();
        let fork = async move {
            let forked = forks.run_fork(session_id, &inbound).await;
            let mut running = forks.lock_running();
            if running
                .get(&session_id)
                .is_some_and(|(number, _)| *number == fork_number)
            {
                running.remove(&session_id);
            }
            forked
        }
        .boxed()
        .shared();
        running.insert(session_id, (fork_number, fork.clone()));
        fork
    }

    /// Waits for the forks in flight on the session to end, a fork started meanwhile among them;
    /// how each ended is the fork's caller's to read.
    pub(crate) async fn join(&self, session_id: SessionId) {
        loop {
            let in_flight = self
                .lock_running()
                .get(&session_id)
                .map(|(_, fork)| fork.clone());
            let Some(in_flight) = in_flight else {
                return;
            };
            // Its caller reads how it ended; a joiner only waits for it.
            let _ended = in_flight.await;
        }
    }

    async fn run_fork(
        &self,
        session_id: SessionId,
        inbound: &CodexSessionInboundSender,
    ) -> Result<bool, Arc<CodexError>> {
        let claim = self
            .slots
            .claim_establishing(session_id)
            .await
            .map_err(Arc::new)?;
        let (reply, replied) = oneshot::channel();
        // A session whose task ended owes nothing now.
        if inbound
            .push(CodexSessionInbound::Call(CodexSessionCall::ConfigFork {
                reply,
            }))
            .is_err()
        {
            return Ok(false);
        }
        let forked = replied.await.unwrap_or(Ok(false));
        drop(claim);
        forked.map_err(Arc::new)
    }

    fn lock_running(&self) -> MutexGuard<'_, HashMap<SessionId, (u64, CodexConfigFork)>> {
        lock(&self.running)
    }
}

impl CodexSessionRecord {
    /// Stages a turn's window change or a model whose automatic compaction point must be
    /// recalculated. The caller waits for the same fork as any other pending config change.
    pub(crate) fn stage_model_change(
        &mut self,
        model: Option<&str>,
        larger_window: Option<SafeInt<1>>,
        effort: Option<&RequestedEffort>,
    ) {
        let Some(model) = model else { return };
        let settings = &self.thread_settings;
        if self.model_for_config_fork.is_some()
            || settings.needs_model_fork(model, larger_window)
            || (self.is_config_fork_owed
                && (model != settings.model || settings.effort.as_ref() != effort))
        {
            self.model_for_config_fork = Some(SelectedModel {
                model: model.to_owned(),
                larger_window,
                effort: effort.cloned(),
            });
            self.is_config_fork_owed = true;
        }
    }
}

/// Moves a conversation to a model and window, optionally rewinding to before a retried turn.
/// A failed fork leaves the original model and window in force.
pub(crate) async fn fork_codex_model(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexForkDependencies,
    before_turn_id: Option<&str>,
    selected: &SelectedModel,
    binding_id: Option<RuntimeBindingId>,
) -> Result<CodexRoutedFrames, CodexError> {
    let settings = &mut task.record.thread_settings;
    let previous = settings.selected_model();
    let applied_effort = settings.applied_effort.clone();
    let reported_window = settings.compaction.reported_window;
    settings.select_model(selected);
    let forked = establish_codex_fork(task, dependencies, before_turn_id, binding_id).await;
    if forked.is_err() {
        let settings = &mut task.record.thread_settings;
        settings.select_model(&previous);
        settings.applied_effort = applied_effort;
        settings.compaction.reported_window = reported_window;
    }
    forked
}

/// Runs the config fork the session owes on its task, the caller holding the session's slot:
/// answers `false` with nothing done when the session owes none or a turn runs, starts or still
/// ends on it, since that turn's end runs it. A failed fork is reported and the session still
/// owes it, so its next turn forks again first and fails with the fork's error.
pub(crate) async fn run_codex_config_fork(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexForkDependencies,
) -> Result<(bool, CodexRoutedFrames), CodexError> {
    if task.record.is_turn_in_flight(None) {
        return Ok((false, CodexRoutedFrames::default()));
    }
    if !task.record.is_config_fork_owed {
        if !task.record.needs_browser_reopen() {
            return Ok((false, CodexRoutedFrames::default()));
        }
        if task
            .record
            .reopen_browser_tools(&dependencies.services)
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, "Codex could not reopen the conversation for browser tools");
            })?
        {
            return Ok((true, CodexRoutedFrames::default()));
        }
    }
    // An ordinary config fork opens fresh routes and picks up the switch in the same move.
    let binding_id = task.record.binding_id.clone();
    let thread_id = task.record.thread_id.clone();
    let selection = task.record.model_for_config_fork.take();
    let forked = match &selection {
        Some(selected) => fork_codex_model(task, dependencies, None, selected, binding_id).await,
        None => establish_codex_fork(task, dependencies, None, binding_id).await,
    };
    match forked {
        Ok(routed) => Ok((true, routed)),
        Err(error) => {
            task.record.model_for_config_fork = selection;
            crate::mcp::live_switch::report_failed_reconnects(task.record, &error);
            CodexTransportDiagnostic::ConversationForkFailed {
                thread_id,
                error: error.to_string().into(),
            }
            .report();
            Err(error)
        }
    }
}
