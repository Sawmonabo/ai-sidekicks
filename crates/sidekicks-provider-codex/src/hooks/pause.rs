//! Native helper pauses hold the next pre-tool call until the person continues. Words supplied
//! on continue are the reason for denying that call. Other messages ride the next post-tool hook.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::FutureExt;
use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::hook_pauses::{
    EndedHookPause, HookPauses, PAUSED_REASON, PausedRole,
};
use sidekicks_provider::driver::native_helpers::{HelperMessage, HelperMessages};
use sidekicks_provider::driver::run_control::{SteerRank, SteerTurnEndedError};
use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::hooks::call_checks::CodexCallRuns;
use crate::hooks::server::{CodexHookAnswer, CodexHookAnswerer, CodexHookEvent, CodexHookInput};
use crate::session::errors::CodexError;

mod reports;
pub(crate) mod targets;

/// The run a conversation's pause stops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHookPause {
    /// The session the conversation belongs to.
    pub(crate) session_id: SessionId,
    /// The run the pause stops.
    pub(crate) run_id: RunId,
}

/// What the pauses tell run control and ask of it.
pub(crate) trait CodexPauseRunControl: Send + Sync {
    /// Reports the pause on the first held call.
    fn on_took_effect(&self, pause: &CodexHookPause);

    /// Reports a message when a live hook takes its answer.
    fn on_messages_taken(&self, messages: &HelperMessages);

    /// Whether `run_id` is still live; a pause outliving its run holds nothing.
    fn is_run_live(&self, run_id: &RunId) -> bool;
}

/// A held pre-tool call: answered through it, or let go when it is dropped.
type HeldCall = oneshot::Sender<HeldAnswer>;

enum HeldAnswer {
    Interrupt,
    Steer {
        reason: String,
        receipt: Arc<Mutex<Option<HelperMessages>>>,
    },
}

/// The pauses in force, the paused leads whose turn's interrupt was sent, and the words waiting,
/// keyed by thread id.
#[derive(Default)]
pub(crate) struct PauseState {
    pauses: HookPauses<String, CodexHookPause, HeldCall>,
    interrupt_sent_threads: HashSet<String>,
    words_by_thread_id: HashMap<String, HelperMessages>,
}

/// What a continue answers of the pause it ended: whether it had taken effect, and whether it lost
/// a held call that stopped waiting, its hook connection gone; both `false` when none was in force.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexEndedPause {
    /// Whether the pause had stopped the conversation.
    pub(crate) had_taken_effect: bool,
    /// Whether a call it held stopped waiting while it held, so the hold was lost.
    pub(crate) had_lost_hold: bool,
}

/// Every Codex conversation's hook pause, the lead's and each helper's, and the words waiting for
/// a continued helper's next finished call.
pub(crate) struct CodexRunPauses {
    /// Told when a pause takes effect, and asked whether a pause's run is live.
    run_control: Arc<dyn CodexPauseRunControl>,
    /// The session's agent tree, once registered, where a collaboration call's path is resolved.
    agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    /// The run each call belongs to, which names the call's session.
    call_runs: Arc<dyn CodexCallRuns>,
    /// Never held across an await.
    state: Arc<Mutex<PauseState>>,
}

impl CodexRunPauses {
    /// Pauses that tell `run_control` when each takes effect, resolving a collaboration call's
    /// target through `agent_tree` in the session `call_runs` names.
    pub(crate) fn new(
        run_control: Arc<dyn CodexPauseRunControl>,
        agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
        call_runs: Arc<dyn CodexCallRuns>,
        state: Arc<Mutex<PauseState>>,
    ) -> Self {
        Self {
            run_control,
            agent_tree,
            call_runs,
            state,
        }
    }

    /// Pauses the conversation `thread_id`, the lead's or a helper's as `role` says, from its next
    /// tool call on; a pause already there stays as it is.
    pub(crate) fn pause(&self, thread_id: &str, role: PausedRole, pause: CodexHookPause) {
        let session_id = pause.session_id;
        self.lock()
            .pauses
            .pause(thread_id.to_owned(), session_id, role, pause);
    }

    /// The conversation `run_id`'s pause is on, or `None` when none is.
    pub(crate) fn thread_paused_for(&self, run_id: &RunId) -> Option<String> {
        self.lock()
            .pauses
            .find(|pause| pause.detail().run_id == *run_id)
            .cloned()
    }

    /// A turn interrupt has been sent. Deny parked calls so they cannot run past the stop.
    pub(crate) fn interrupt_sent(&self, thread_id: &str) {
        let thread_id = thread_id.to_owned();
        let parked = {
            let mut state = self.lock();
            if state.pauses.get(&thread_id).is_none() {
                return;
            }
            state.pauses.mark_taken_effect(&thread_id);
            state.interrupt_sent_threads.insert(thread_id.clone());
            state.pauses.take_held(&thread_id)
        };
        for call in parked {
            if call.send(HeldAnswer::Interrupt).is_err() {
                tracing::debug!(
                    thread_id = thread_id.as_str(),
                    "a parked Codex hook call stopped waiting before its denial"
                );
            }
        }
    }

    /// Holds an interrupted helper without reporting another transition when the call arrives.
    pub(crate) fn hold_interrupted(&self, thread_id: &str, pause: CodexHookPause) {
        let mut state = self.lock();
        let thread_id = thread_id.to_owned();
        state.pauses.pause(
            thread_id.clone(),
            pause.session_id,
            PausedRole::Helper,
            pause,
        );
        state.pauses.mark_taken_effect(&thread_id);
    }

    /// Takes a message back until the helper asks for its words.
    pub(crate) fn withdraw(&self, run_id: RunId, id: &QueueItemId) -> bool {
        self.lock()
            .words_by_thread_id
            .values_mut()
            .any(|waiting| waiting.run_id == run_id && waiting.withdraw(id))
    }

    /// Continues the conversation. Words deny a held call. Until a hook takes them they can be
    /// withdrawn, including when a continue arrived before the first hold.
    pub(crate) fn resume(
        &self,
        thread_id: &str,
        run: &CodexHookPause,
        messages: Vec<HelperMessage>,
        rank: SteerRank,
    ) -> Result<CodexEndedPause, SteerTurnEndedError> {
        let mut state = self.lock();
        // Retirement removes the route before clearing the hold. Check it under the same lock
        // so a slow attachment read can never leave words behind on a later run of the helper.
        if !self.run_control.is_run_live(&run.run_id) {
            return Err(SteerTurnEndedError { run_id: run.run_id });
        }
        let has_words = !messages.is_empty();
        if has_words {
            let waiting = state
                .words_by_thread_id
                .entry(thread_id.to_owned())
                .or_insert_with(|| HelperMessages::new(run.session_id, run.run_id));
            for message in messages {
                waiting.push(message, rank);
            }
        }
        if let Some(session_id) = state
            .pauses
            .get(&thread_id.to_owned())
            .map(|pause| *pause.session_id())
        {
            state
                .pauses
                .withdraw_held(&session_id, oneshot::Sender::is_closed);
        }
        let Some(EndedHookPause {
            held,
            had_taken_effect,
            mut had_lost_hold,
            ..
        }) = state.end_pause(thread_id)
        else {
            return Ok(CodexEndedPause::default());
        };
        // Dropping a sender lets the call go on to the next answerer, including the policy checks.
        if has_words
            && !held.is_empty()
            && let Some(messages) = state.words_by_thread_id.remove(thread_id)
            && let Some(reason) = messages.words()
        {
            // Parallel tools all receive the denial. Only the first live callback settles the ids.
            let receipt = Arc::new(Mutex::new(Some(messages)));
            for call in held {
                if call
                    .send(HeldAnswer::Steer {
                        reason: reason.clone(),
                        receipt: Arc::clone(&receipt),
                    })
                    .is_err()
                {
                    had_lost_hold = true;
                }
            }
        }
        Ok(CodexEndedPause {
            had_taken_effect,
            had_lost_hold,
        })
    }

    // Answers a pre-tool call: held while its conversation is paused, denied at once on a lead
    // whose interrupt was sent. `None` lets the next answerer answer.
    async fn hold_call(
        &self,
        thread_id: &str,
        token: &CancellationToken,
    ) -> Option<CodexHookAnswer> {
        let thread_id = &thread_id.to_owned();
        let run_id = self.lock().pauses.get(thread_id)?.detail().run_id;
        // A service that crashed or a session let go leaves its pause behind with no run to stop.
        if !self.run_control.is_run_live(&run_id) {
            self.lock().end_pause(thread_id);
            return None;
        }
        let (held_call, answered) = oneshot::channel();
        let took_effect = {
            let mut state = self.lock();
            let pause = state.pauses.get(thread_id)?;
            let session_id = *pause.session_id();
            if state.interrupt_sent_threads.contains(thread_id) {
                return Some(paused_denial());
            }
            // Calls that stopped waiting leave the hold, so a long pause keeps only live ones.
            state
                .pauses
                .withdraw_held(&session_id, oneshot::Sender::is_closed);
            let is_taking_effect = state.pauses.hold(thread_id, held_call)?;
            if is_taking_effect {
                state
                    .pauses
                    .get(thread_id)
                    .map(|pause| pause.detail().clone())
            } else {
                None
            }
        };
        if let Some(pause) = &took_effect {
            self.run_control.on_took_effect(pause);
        }
        // The hold ends by an answer, by the call no longer waiting, or by its pause letting go;
        // never by a timer, and the pause stays recorded against its run.
        tokio::select! {
            biased;
            () = token.cancelled() => None,
            answer = answered => match answer.ok()? {
                HeldAnswer::Interrupt => Some(paused_denial()),
                HeldAnswer::Steer { reason, receipt } => {
                    let messages = lock(&receipt).take();
                    if let Some(messages) = messages {
                        self.run_control.on_messages_taken(&messages);
                    }
                    Some(CodexHookAnswer::Deny { reason })
                }
            },
        }
    }

    // Answers a post-tool call with the words waiting for its conversation, once.
    fn take_words(&self, thread_id: &str) -> Option<CodexHookAnswer> {
        let waiting = {
            let mut state = self.lock();
            if state.pauses.get(&thread_id.to_owned()).is_some() {
                return None;
            }
            state.words_by_thread_id.remove(thread_id)?
        };
        if !self.run_control.is_run_live(&waiting.run_id) {
            return None;
        }
        let additional_context = waiting.words()?;
        self.run_control.on_messages_taken(&waiting);
        Some(CodexHookAnswer::Context { additional_context })
    }

    fn lock(&self) -> MutexGuard<'_, PauseState> {
        lock(&self.state)
    }
}

impl PauseState {
    /// A helper's queued messages and held calls end with its own run.
    pub(crate) fn forget_thread(&mut self, thread_id: &str) {
        self.end_pause(thread_id);
        self.words_by_thread_id.remove(thread_id);
    }

    /// Lets go of the session's holds and waiting words once the service drops its routes.
    pub(crate) fn forget_session(&mut self, session_id: &SessionId) {
        for (thread_id, _) in self.pauses.forget_session(session_id) {
            self.interrupt_sent_threads.remove(&thread_id);
        }
        self.words_by_thread_id
            .retain(|_, waiting| waiting.session_id != *session_id);
    }
}

impl CodexHookAnswerer for CodexRunPauses {
    /// A pre-tool call aimed at a held helper is denied, and any other is held or denied by its
    /// conversation's pause; a post-tool call takes the words waiting for it. Never fails.
    fn answer<'a>(
        &'a self,
        input: &'a CodexHookInput,
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
        match input.event {
            CodexHookEvent::PreToolUse => async move {
                if let Some(denial) = self.answer_aimed_call(input).await {
                    return Ok(Some(denial));
                }
                Ok(self.hold_call(&input.thread_id, token).await)
            }
            .boxed(),
            CodexHookEvent::PostToolUse => {
                let words = self.take_words(&input.thread_id);
                async move { Ok(words) }.boxed()
            }
        }
    }
}

impl PauseState {
    // Ends `thread_id`'s pause, the interrupt sent for it forgotten with it.
    fn end_pause(&mut self, thread_id: &str) -> Option<EndedHookPause<CodexHookPause, HeldCall>> {
        self.interrupt_sent_threads.remove(thread_id);
        self.pauses.resume(&thread_id.to_owned())
    }
}

// The answer a paused lead's call gets; the model reads the reason.
fn paused_denial() -> CodexHookAnswer {
    CodexHookAnswer::Deny {
        reason: PAUSED_REASON.to_owned(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use serde_json::{Map, Value};
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_provider::driver::hook_pauses::PausedRole;
    use sidekicks_provider::driver::test_registry::fixed_session_id;
    use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
    use sidekicks_std::port_registration::PortRegistration;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::{CodexHookPause, CodexPauseRunControl, CodexRunPauses, paused_denial};
    use crate::hooks::call_checks::{CodexCallRuns, CodexHookCallRun};
    use crate::hooks::server::{
        CodexHookAnswer, CodexHookAnswerer, CodexHookCall, CodexHookDispatch, CodexHookEvent,
        CodexHookInput,
    };

    const LEAD: &str = "thread-lead";
    const HELPER: &str = "thread-helper";

    /// Longer than any hold a timer could end.
    const FAR_AHEAD: Duration = Duration::from_secs(1_000_000_000);

    /// Counts the pauses that took effect, with every run live unless told otherwise.
    #[derive(Default)]
    pub(in crate::hooks) struct RecordingRunControl {
        took_effect: AtomicUsize,
        is_run_ended: AtomicBool,
    }

    impl CodexPauseRunControl for RecordingRunControl {
        fn on_messages_taken(&self, _messages: &super::HelperMessages) {}

        fn on_took_effect(&self, _pause: &CodexHookPause) {
            self.took_effect.fetch_add(1, Ordering::SeqCst);
        }

        fn is_run_live(&self, _run_id: &RunId) -> bool {
            !self.is_run_ended.load(Ordering::SeqCst)
        }
    }

    fn run_id() -> RunId {
        RunId::new("0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b5e").expect("a valid run id")
    }

    /// Every call's run is one run of the fixed session.
    struct OneSessionRuns;

    impl CodexCallRuns for OneSessionRuns {
        fn is_side_question(&self, _thread_id: &str) -> bool {
            false
        }

        fn find_call_session(&self, _thread_id: &str) -> Option<SessionId> {
            Some(fixed_session_id())
        }

        fn find_call_run(
            &self,
            _thread_id: &str,
            _turn_id: Option<&str>,
        ) -> Option<CodexHookCallRun> {
            Some(CodexHookCallRun {
                approval_policy: crate::permission_level::CodexApprovalPolicy::OnRequest,
                tools: None,
                session_id: fixed_session_id(),
                run_id: run_id(),
            })
        }

        fn read_limit_refusal(&self, _run: &CodexHookCallRun) -> Option<String> {
            None
        }
    }

    /// The pause of a run of the fixed session.
    pub(super) fn pause() -> CodexHookPause {
        CodexHookPause {
            session_id: fixed_session_id(),
            run_id: run_id(),
        }
    }

    /// Pauses over `agent_tree`, every call in the fixed session, with the run control they tell.
    pub(in crate::hooks) fn pauses_over(
        agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    ) -> (Arc<CodexRunPauses>, Arc<RecordingRunControl>) {
        let run_control = Arc::new(RecordingRunControl::default());
        let pauses = Arc::new(CodexRunPauses::new(
            run_control.clone(),
            agent_tree,
            Arc::new(OneSessionRuns),
            Arc::default(),
        ));
        (pauses, run_control)
    }

    fn pauses() -> (Arc<CodexRunPauses>, Arc<RecordingRunControl>) {
        pauses_over(Arc::new(PortRegistration::new("agent tree lookup")))
    }

    // One hook call on `thread_id` through a dispatch point whose only answerer is the pauses; the
    // arguments name the lead's thread as the session, so only `_meta` tells a helper's call.
    fn call(
        pauses: &Arc<CodexRunPauses>,
        event: CodexHookEvent,
        thread_id: &str,
    ) -> JoinHandle<Option<CodexHookAnswer>> {
        let dispatch = CodexHookDispatch::new(vec![pauses.clone()]);
        let event_name = match event {
            CodexHookEvent::PreToolUse => "PreToolUse",
            CodexHookEvent::PostToolUse => "PostToolUse",
        };
        let hook_call = CodexHookCall {
            arguments: Map::from_iter([
                ("hook_event_name".to_owned(), Value::from(event_name)),
                ("session_id".to_owned(), Value::from(LEAD)),
            ]),
            meta: Map::from_iter([("threadId".to_owned(), Value::from(thread_id))]),
        };
        tokio::spawn(async move {
            dispatch
                .answer(event, hook_call, &CancellationToken::new())
                .await
        })
    }

    async fn is_still_held<Answer>(call: &mut JoinHandle<Answer>) -> bool {
        tokio::time::timeout(FAR_AHEAD, call).await.is_err()
    }

    async fn settled<Answer>(call: JoinHandle<Answer>) -> Answer {
        tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("the call is answered")
            .expect("the call's task ends")
    }

    #[tokio::test(start_paused = true)]
    async fn a_parked_lead_call_is_denied_once_the_interrupt_is_sent() {
        let (pauses, run_control) = pauses();
        pauses.pause(LEAD, PausedRole::Lead, pause());

        let mut parked = call(&pauses, CodexHookEvent::PreToolUse, LEAD);
        assert!(is_still_held(&mut parked).await);
        assert_eq!(run_control.took_effect.load(Ordering::SeqCst), 1);

        pauses.interrupt_sent(LEAD);
        assert_eq!(settled(parked).await, Some(paused_denial()));
        let after_the_interrupt = call(&pauses, CodexHookEvent::PreToolUse, LEAD);
        assert_eq!(settled(after_the_interrupt).await, Some(paused_denial()));

        assert!(
            pauses
                .resume(LEAD, &pause(), Vec::new(), super::SteerRank::NextStep)
                .expect("the lead is live")
                .had_taken_effect
        );
        let after_continue = call(&pauses, CodexHookEvent::PreToolUse, LEAD);
        assert_eq!(settled(after_continue).await, Some(CodexHookAnswer::Pass));
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_call_ends_when_its_token_cancels_and_on_nothing_else() {
        let (pauses, _run_control) = pauses();
        pauses.pause(HELPER, PausedRole::Helper, pause());
        let token = CancellationToken::new();
        let mut held = tokio::spawn({
            let pauses = Arc::clone(&pauses);
            let token = token.clone();
            async move {
                let input = CodexHookInput {
                    event: CodexHookEvent::PreToolUse,
                    thread_id: HELPER.to_owned(),
                    session_id: None,
                    turn_id: None,
                    tool_name: None,
                    tool_use_id: None,
                    tool_input: None,
                    tool_response: None,
                    cwd: None,
                };
                pauses
                    .answer(&input, &token)
                    .await
                    .expect("the pauses never fail")
            }
        });
        assert!(is_still_held(&mut held).await);

        token.cancel();

        assert_eq!(settled(held).await, None);
        assert_eq!(pauses.thread_paused_for(&run_id()).as_deref(), Some(HELPER));
    }
}
