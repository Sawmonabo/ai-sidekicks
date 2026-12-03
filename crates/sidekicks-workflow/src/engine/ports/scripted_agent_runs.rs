//! An agent step runner for a test, whose runs read the gate place, progress, start and outcome
//! the test sets, and count each resume.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::BoxFuture;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use tokio::sync::watch;

use super::{
    AgentStepOutcome, AgentStepRequest, AgentStepRun, AgentStepRunner, AgentStepStart, PortError,
    StepAdmissionOutcome,
};

/// What a [`ScriptedAgentRunner`] shares with every run it answers, which the test sets.
struct ScriptedAgentRunControls {
    /// Where every run stands at the memory gate.
    admission: watch::Sender<Option<StepAdmissionOutcome>>,
    /// How many turn ends and tool calls every run has passed.
    progressed: watch::Sender<u64>,
    /// The level every run starts at, `None` until it starts.
    start: watch::Sender<Option<PermissionLevel>>,
    /// How every run ends, `None` until it ends.
    outcome: watch::Sender<Option<AgentStepOutcome>>,
    /// Woken at each run's `cancel()`; a wake with no waiter is kept for the next.
    canceled: tokio::sync::Notify,
    /// How many times a run's `resume()` was called.
    resumes: AtomicUsize,
}

/// A test runner that records each request and shares its controls with every agent step.
pub(crate) struct ScriptedAgentRunner {
    /// What every run it answers reads.
    controls: Arc<ScriptedAgentRunControls>,
    /// The request each `run` was given, in order.
    requests: std::sync::Mutex<Vec<AgentStepRequest>>,
    /// The steps whose runs an earlier daemon life made, which `reattach` takes again.
    stored: std::sync::Mutex<Vec<WorkflowStepKey>>,
    /// Woken at each `run`; a wake with no waiter is kept for the next.
    requested: tokio::sync::Notify,
}

impl ScriptedAgentRunner {
    /// A runner whose runs start at the gate at `admission`: `None` holds, `Some(Admitted)` admits
    /// at once.
    pub(crate) fn new(admission: Option<StepAdmissionOutcome>) -> Self {
        Self {
            controls: Arc::new(ScriptedAgentRunControls {
                admission: watch::Sender::new(admission),
                progressed: watch::Sender::new(0),
                start: watch::Sender::new(None),
                outcome: watch::Sender::new(None),
                canceled: tokio::sync::Notify::new(),

                resumes: AtomicUsize::new(0),
            }),
            requests: std::sync::Mutex::new(Vec::new()),
            stored: std::sync::Mutex::new(Vec::new()),
            requested: tokio::sync::Notify::new(),
        }
    }

    /// The requests made so far, in order.
    pub(crate) fn requests(&self) -> Vec<AgentStepRequest> {
        sidekicks_std::mutex_lock::lock(&self.requests).clone()
    }

    /// Keeps `steps` as steps whose runs an earlier daemon life made, so `reattach` takes them.
    pub(crate) fn store_runs(&self, steps: impl IntoIterator<Item = WorkflowStepKey>) {
        sidekicks_std::mutex_lock::lock(&self.stored).extend(steps);
    }

    /// The steps this runner holds runs for: those an earlier life made, then those it made.
    pub(crate) fn runs_made(&self) -> Vec<WorkflowStepKey> {
        let mut steps = sidekicks_std::mutex_lock::lock(&self.stored).clone();
        steps.extend(self.requests().into_iter().map(|request| request.step));
        steps
    }

    /// Returns once a run was asked for, at once when one was since the last return.
    pub(crate) async fn wait_for_request(&self) {
        self.requested.notified().await;
    }

    /// How many times a run's `resume()` was called.
    pub(crate) fn resumes(&self) -> usize {
        self.controls.resumes.load(Ordering::SeqCst)
    }

    /// Holds every run at the gate until [`Self::admit`].
    pub(crate) fn hold(&self) {
        self.controls.admission.send_replace(None);
    }

    /// Admits every run at the gate.
    pub(crate) fn admit(&self) {
        self.controls
            .admission
            .send_replace(Some(StepAdmissionOutcome::Admitted));
    }

    /// Starts every run at `permission_level`.
    pub(crate) fn start(&self, permission_level: PermissionLevel) {
        self.controls.start.send_replace(Some(permission_level));
    }

    /// Counts one more turn end on every run.
    pub(crate) fn progress(&self) {
        self.controls.progressed.send_modify(|count| *count += 1);
    }

    /// Ends every run with `outcome`.
    pub(crate) fn end(&self, outcome: AgentStepOutcome) {
        self.controls.outcome.send_replace(Some(outcome));
    }

    /// Returns once a run's `cancel()` was called, at once when one was since the last return.
    pub(crate) async fn wait_for_cancel(&self) {
        self.controls.canceled.notified().await;
    }

    /// A run reading the controls, as each creation answers.
    pub(crate) fn made_run(&self) -> Box<dyn AgentStepRun> {
        Box::new(ScriptedAgentRun {
            controls: Arc::clone(&self.controls),
        })
    }
}

impl AgentStepRunner for ScriptedAgentRunner {
    fn run(
        &self,
        request: AgentStepRequest,
    ) -> BoxFuture<'_, Result<Box<dyn AgentStepRun>, PortError>> {
        Box::pin(async move {
            sidekicks_std::mutex_lock::lock(&self.requests).push(request);
            self.requested.notify_one();
            Ok(self.made_run())
        })
    }

    // A step an earlier life made a run for takes it again; any other made none.
    fn reattach<'call>(
        &'call self,
        step: &'call WorkflowStepKey,
    ) -> BoxFuture<'call, Result<Option<Box<dyn AgentStepRun>>, PortError>> {
        let is_stored = sidekicks_std::mutex_lock::lock(&self.stored).contains(step);
        Box::pin(async move { Ok(is_stored.then(|| self.made_run())) })
    }
}

/// A run of a [`ScriptedAgentRunner`], reading the controls the test sets.
struct ScriptedAgentRun {
    /// The runner's controls.
    controls: Arc<ScriptedAgentRunControls>,
}

impl AgentStepRun for ScriptedAgentRun {
    fn admission(&self) -> watch::Receiver<Option<StepAdmissionOutcome>> {
        self.controls.admission.subscribe()
    }

    fn progressed(&self) -> watch::Receiver<u64> {
        self.controls.progressed.subscribe()
    }

    fn started(&self) -> BoxFuture<'_, Result<AgentStepStart, PortError>> {
        let mut start = self.controls.start.subscribe();
        Box::pin(async move {
            let permission_level = (*start.wait_for(Option::is_some).await?)
                .expect("the wait answers once a level is set");
            Ok::<_, PortError>(AgentStepStart { permission_level })
        })
    }

    fn outcome(&self) -> BoxFuture<'_, Result<AgentStepOutcome, PortError>> {
        let mut outcome = self.controls.outcome.subscribe();
        Box::pin(async move {
            let ended = Option::clone(&*outcome.wait_for(Option::is_some).await?)
                .expect("the wait answers once an outcome is set");
            Ok::<_, PortError>(ended)
        })
    }

    fn cancel(&self) -> BoxFuture<'_, Result<(), PortError>> {
        self.controls.canceled.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), PortError>> {
        self.controls.resumes.fetch_add(1, Ordering::SeqCst);
        self.controls.outcome.send_replace(None);
        Box::pin(async { Ok(()) })
    }
}
