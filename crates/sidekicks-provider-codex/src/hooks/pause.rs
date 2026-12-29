//! Each paused turn holds its own pre-tool calls. A lead takes instructions through turn/steer.
//! Only helpers without direct input take words in a denial or their next post-tool hook.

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

use crate::hooks::server::{CodexHookAnswer, CodexHookAnswerer, CodexHookEvent, CodexHookInput};
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;

mod reports;
pub(crate) mod targets;

/// The run a conversation's pause stops.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexHookPause {
    /// The session the conversation belongs to.
    session_id: SessionId,
    /// The run the pause stops.
    run_id: RunId,
    /// A lead pauses one live turn. A helper may be paused before its first turn.
    lead_turn: Option<String>,
    // A persisted hook hold on this same live lead turn lost its previous callback.
    lost_callback: bool,
}

impl CodexHookPause {
    /// A helper's hold can precede the first turn on its thread.
    pub(crate) fn helper(session_id: SessionId, run_id: RunId) -> Self {
        Self {
            session_id,
            run_id,
            lead_turn: None,
            lost_callback: false,
        }
    }
}

/// What the pauses tell run control and ask of it.
pub(crate) trait CodexPauseRunControl: Send + Sync {
    /// Reports the pause on the first held call.
    fn on_took_effect<'a>(&'a self, owner: &'a Conversation, turn_id: &'a str)
    -> BoxFuture<'a, ()>;

    /// Reports a message when a live hook takes its answer.
    fn on_messages_taken(&self, messages: &HelperMessages);

    /// A hook can take a pause or its waiting words only for the run it belongs to.
    fn owns_run(&self, owner: &Conversation, run_id: RunId, turn_id: Option<&str>) -> bool;
}

type Conversation = (SessionId, String);

struct HeldCall {
    turn_id: String,
    token: CancellationToken,
    reply: oneshot::Sender<HeldAnswer>,
}

impl HeldCall {
    fn is_closed(&self) -> bool {
        self.token.is_cancelled() || self.reply.is_closed()
    }
}

/// A direct steer has already sent the person's words to Codex. Its
/// held calls still need a denial, without repeating the message.
pub(crate) enum HelperResume {
    /// The exact native turn acknowledged the steer.
    Steered,
    /// Continue with any messages waiting for a tool hook.
    Hook(Vec<HelperMessage>, SteerRank),
}

enum HeldAnswer {
    Release,
    Interrupt,
    Steer {
        reason: String,
        receipt: Arc<Mutex<Option<HelperMessages>>>,
    },
}

/// The pauses in force, the turns whose interrupt was sent, and the words waiting,
/// keyed by the session and thread together.
#[derive(Default)]
pub(crate) struct PauseState {
    pauses: HookPauses<Conversation, CodexHookPause, HeldCall>,
    interrupt_sent_threads: HashSet<Conversation>,
    words: HashMap<Conversation, HelperMessages>,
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
    /// Never held across an await.
    state: Arc<Mutex<PauseState>>,
}

impl CodexRunPauses {
    /// Pauses that tell `run_control` when each takes effect, resolving a collaboration call's
    /// target through `agent_tree` in the registered session.
    pub(crate) fn new(
        run_control: Arc<dyn CodexPauseRunControl>,
        agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
        state: Arc<Mutex<PauseState>>,
    ) -> Self {
        Self {
            run_control,
            agent_tree,
            state,
        }
    }

    /// Pauses a live conversation at its next tool call. A helper interrupted
    /// individually is already held and needs no second transition report.
    pub(crate) fn pause(
        &self,
        thread_id: &str,
        role: PausedRole,
        pause: CodexHookPause,
        is_interrupted: bool,
    ) -> Result<(), SteerTurnEndedError> {
        let owner = (pause.session_id, thread_id.to_owned());
        let mut state = self.lock();
        if !self
            .run_control
            .owns_run(&owner, pause.run_id, pause.lead_turn.as_deref())
        {
            return Err(SteerTurnEndedError {
                run_id: pause.run_id,
            });
        }
        state.arm(&owner, role, pause);
        if is_interrupted {
            state.pauses.mark_taken_effect(&owner);
            let _already_interrupted = state.pauses.report_effect(&owner);
        }
        Ok(())
    }

    /// The conversation `run_id`'s pause is on, or `None` when none is.
    pub(crate) fn thread_paused_for(&self, run_id: &RunId) -> Option<String> {
        self.lock()
            .pauses
            .find(|pause| pause.role() == PausedRole::Helper && pause.detail().run_id == *run_id)
            .map(|(_, thread)| thread.clone())
    }

    /// A turn interrupt has been sent. Deny parked calls so they cannot run past the stop.
    pub(crate) fn interrupt_sent(&self, session: SessionId, thread_id: &str, run_id: RunId) {
        let owner = (session, thread_id.to_owned());
        let parked = {
            let mut state = self.lock();
            if state
                .pauses
                .get(&owner)
                .is_none_or(|pause| pause.detail().run_id != run_id)
            {
                return;
            }
            state.pauses.mark_taken_effect(&owner);
            state.interrupt_sent_threads.insert(owner.clone());
            state.pauses.take_held(&owner)
        };
        deny_parked(thread_id, parked);
    }

    /// Takes a message back until the helper asks for its words.
    pub(crate) fn withdraw(&self, run_id: RunId, id: &QueueItemId) -> bool {
        self.lock()
            .words
            .values_mut()
            .any(|waiting| waiting.run_id == run_id && waiting.withdraw(id))
    }

    /// Continues the conversation. Words deny a held call. Until a hook takes them they can be
    /// withdrawn, including when a continue arrived before the first hold.
    pub(crate) fn resume(
        &self,
        thread_id: &str,
        run: &CodexHookPause,
        input: HelperResume,
    ) -> Result<CodexEndedPause, SteerTurnEndedError> {
        let mut state = self.lock();
        // Retirement removes the route before clearing the hold. Check it under the same lock
        // so a slow attachment read can never leave words behind on a later run of the helper.
        let owner = (run.session_id, thread_id.to_owned());
        if !self
            .run_control
            .owns_run(&owner, run.run_id, run.lead_turn.as_deref())
        {
            return Err(SteerTurnEndedError { run_id: run.run_id });
        }
        if state
            .pauses
            .get(&owner)
            .is_some_and(|old| old.detail() != run)
        {
            state.retire_pause(&owner);
        }
        if state
            .words
            .get(&owner)
            .is_some_and(|old| old.run_id != run.run_id)
        {
            state.words.remove(&owner);
        }
        let has_words = matches!(&input, HelperResume::Hook(messages, _) if !messages.is_empty());
        let steered = matches!(input, HelperResume::Steered);
        if let HelperResume::Hook(messages, rank) = input
            && has_words
        {
            let waiting = state
                .words
                .entry(owner.clone())
                .or_insert_with(|| HelperMessages::new(run.session_id, run.run_id));
            for message in messages {
                waiting.push(message, rank);
            }
        }
        if let Some(session_id) = state.pauses.get(&owner).map(|pause| *pause.session_id()) {
            state.pauses.withdraw_held(&session_id, HeldCall::is_closed);
        }
        let Some(EndedHookPause {
            held,
            had_taken_effect,
            mut had_lost_hold,
            ..
        }) = state.end_pause(&owner)
        else {
            return Ok(CodexEndedPause::default());
        };
        // Parallel tools all receive the denial. Only the first live callback settles the ids.
        let steering = (has_words && !held.is_empty())
            .then(|| state.words.remove(&owner))
            .flatten()
            .and_then(|messages| Some((messages.words()?, Arc::new(Mutex::new(Some(messages))))));
        for call in held {
            let answer = match &steering {
                Some((reason, receipt)) => HeldAnswer::Steer {
                    reason: reason.clone(),
                    receipt: Arc::clone(receipt),
                },
                None if steered => HeldAnswer::Interrupt,
                None => HeldAnswer::Release,
            };
            had_lost_hold |= call.is_closed() || call.reply.send(answer).is_err();
        }
        Ok(CodexEndedPause {
            had_taken_effect,
            had_lost_hold,
        })
    }

    // Controls may target a helper before its first turn starts. A hook taking
    // its hold or queued messages must already belong to that exact turn.
    fn owns_call(&self, owner: &Conversation, run_id: RunId, input: &CodexHookInput) -> bool {
        input.turn_id.as_deref().is_some_and(|turn| {
            !turn.trim().is_empty() && self.run_control.owns_run(owner, run_id, Some(turn))
        })
    }

    // Hold the call while paused, or deny it after the interrupt was sent.
    async fn hold_call(
        &self,
        input: &CodexHookInput,
        token: &CancellationToken,
    ) -> Option<CodexHookAnswer> {
        let owner = (input.owner.session_id, input.thread_id.clone());
        let turn_id = input.turn_id.as_deref()?;
        let (reply, answered) = oneshot::channel();
        let took_effect = {
            let mut state = self.lock();
            let pause = state.pauses.get(&owner)?;
            let run_id = pause.detail().run_id;
            if pause
                .detail()
                .lead_turn
                .as_deref()
                .is_some_and(|turn| turn != turn_id)
                || !self.owns_call(&owner, run_id, input)
            {
                return None;
            }
            let session_id = *pause.session_id();
            if state.interrupt_sent_threads.contains(&owner) {
                return Some(paused_denial());
            }
            // Calls that stopped waiting leave the hold, so a long pause keeps only live ones.
            state.pauses.withdraw_held(&session_id, HeldCall::is_closed);
            let first = !state
                .pauses
                .get(&owner)?
                .held()
                .iter()
                .any(|call| call.turn_id == turn_id);
            state.pauses.hold(
                &owner,
                HeldCall {
                    turn_id: turn_id.to_owned(),
                    token: token.clone(),
                    reply,
                },
            )?;
            first && state.pauses.reported(&owner).is_none()
        };
        // The hold ends by an answer, by the call no longer waiting, or by its pause letting go;
        // never by a timer, and the pause stays recorded against its run.
        tokio::select! {
            biased;
            () = token.cancelled() => None,
            answer = async {
                if took_effect {
                    self.run_control.on_took_effect(&owner, turn_id).await;
                }
                answered.await
            } => match answer.unwrap_or(HeldAnswer::Interrupt) {
                HeldAnswer::Release => None,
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
    fn take_words(&self, input: &CodexHookInput) -> Option<CodexHookAnswer> {
        let owner = (input.owner.session_id, input.thread_id.clone());
        let waiting = {
            let mut state = self.lock();
            let run_id = state.words.get(&owner)?.run_id;
            if state.pauses.get(&owner).is_some() || !self.owns_call(&owner, run_id, input) {
                return None;
            }
            state.words.remove(&owner)?
        };
        let additional_context = waiting.words()?;
        self.run_control.on_messages_taken(&waiting);
        Some(CodexHookAnswer::Context { additional_context })
    }

    fn lock(&self) -> MutexGuard<'_, PauseState> {
        lock(&self.state)
    }
}

impl PauseState {
    /// Arm the selected lead before the session accepts any further frames.
    pub(crate) fn arm_lead(
        &mut self,
        record: &CodexSessionRecord,
        turn: &str,
        run_id: RunId,
        lost_callback: bool,
    ) {
        self.arm(
            &(record.session_id, record.thread_id.clone()),
            PausedRole::Lead,
            CodexHookPause {
                session_id: record.session_id,
                run_id,
                lead_turn: Some(turn.to_owned()),
                lost_callback,
            },
        );
    }

    /// A parked call and the last parallel completion can arrive in either order.
    /// A lost callback or a stale turn can never confirm another hold.
    pub(crate) fn confirm(
        &mut self,
        record: &CodexSessionRecord,
        thread: &str,
        turn: &str,
        run: RunId,
    ) -> bool {
        let owner = (record.session_id, thread.to_owned());
        self.pauses.get(&owner).is_some_and(|pause| {
            pause.detail().run_id == run
                && pause
                    .held()
                    .iter()
                    .any(|call| call.turn_id == turn && !call.is_closed())
        }) && !record.delivery.has_open_tool(thread, turn, run)
            && self.pauses.report_effect(&owner).is_some()
    }

    /// Release only this turn. Directed instructions already went through turn/steer.
    /// Return whether a parked callback stopped waiting before the release.
    pub(crate) fn release_lead(
        &mut self,
        record: &CodexSessionRecord,
        turn: &str,
        run_id: RunId,
        steered: bool,
    ) -> Result<bool, SteerTurnEndedError> {
        let owner = (record.session_id, record.thread_id.clone());
        let ended = SteerTurnEndedError { run_id };
        if !self.pauses.get(&owner).is_some_and(|pause| {
            pause.detail().run_id == run_id && pause.detail().lead_turn.as_deref() == Some(turn)
        }) {
            return Err(ended);
        }
        let pause = self.end_pause(&owner).ok_or(ended)?;
        let mut lost = pause.had_lost_hold || pause.detail.lost_callback;
        for call in pause.held {
            let answer = if steered {
                HeldAnswer::Interrupt
            } else {
                HeldAnswer::Release
            };
            lost |= call.is_closed() || call.reply.send(answer).is_err();
        }
        Ok(lost)
    }

    /// An ended lead turn can no longer release its parked calls.
    pub(crate) fn forget_turn(&mut self, session: SessionId, thread: &str, turn: &str) {
        let owner = (session, thread.to_owned());
        if self
            .pauses
            .get(&owner)
            .is_some_and(|pause| pause.detail().lead_turn.as_deref() == Some(turn))
        {
            self.retire_pause(&owner);
        }
    }

    fn arm(&mut self, owner: &Conversation, role: PausedRole, pause: CodexHookPause) {
        if self
            .pauses
            .get(owner)
            .is_some_and(|old| old.detail() != &pause)
        {
            self.retire_pause(owner);
        }
        self.pauses
            .pause(owner.clone(), pause.session_id, role, pause);
    }

    /// A helper's queued messages and held calls end with its own run.
    pub(crate) fn forget_thread(&mut self, session: SessionId, thread_id: &str, run: RunId) {
        let owner = (session, thread_id.to_owned());
        if self
            .pauses
            .get(&owner)
            .is_some_and(|pause| pause.detail().run_id == run)
        {
            self.retire_pause(&owner);
        }
        if self
            .words
            .get(&owner)
            .is_some_and(|words| words.run_id == run)
        {
            self.words.remove(&owner);
        }
    }

    /// Lets go of the session's holds and waiting words once the service drops its routes.
    pub(crate) fn forget_session(&mut self, session_id: &SessionId) {
        for (owner, pause) in self.pauses.forget_session(session_id) {
            self.interrupt_sent_threads.remove(&owner);
            deny_parked(&owner.1, pause.held);
        }
        self.words
            .retain(|_, waiting| waiting.session_id != *session_id);
    }
}

impl CodexHookAnswerer for CodexRunPauses {
    /// Check the target even for a copy. Only the conversation running a turn can take
    /// its own pause or waiting words. Never fails.
    fn answer<'a>(
        &'a self,
        input: &'a CodexHookInput,
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
        match input.event {
            CodexHookEvent::PreToolUse => async move {
                if !input.owner.is_side_question
                    && let Some(answer) = self.hold_call(input, token).await
                {
                    return Ok(Some(answer));
                }
                // The target can itself have been paused while the caller waited.
                Ok(self.answer_aimed_call(input).await)
            }
            .boxed(),
            CodexHookEvent::PostToolUse if input.owner.is_side_question => {
                std::future::ready(Ok(None)).boxed()
            }
            CodexHookEvent::PostToolUse => {
                let words = self.take_words(input);
                async move { Ok(words) }.boxed()
            }
        }
    }
}

impl PauseState {
    // Retirement can reach the hook before the turn interrupt reply. Letting
    // a parked call proceed past that point would release a stopped tool.
    fn retire_pause(&mut self, owner: &Conversation) {
        if let Some(pause) = self.end_pause(owner) {
            deny_parked(&owner.1, pause.held);
        }
    }

    // Ends `thread_id`'s pause, the interrupt sent for it forgotten with it.
    fn end_pause(
        &mut self,
        owner: &Conversation,
    ) -> Option<EndedHookPause<CodexHookPause, HeldCall>> {
        self.interrupt_sent_threads.remove(owner);
        self.pauses.resume(owner)
    }
}

// Each held call receives its own answer. No provider request runs under the pause lock.
fn deny_parked(thread_id: &str, parked: Vec<HeldCall>) {
    for call in parked {
        if call.reply.send(HeldAnswer::Interrupt).is_err() {
            tracing::debug!(thread_id, "a parked Codex hook call stopped waiting");
        }
    }
}

// The answer a paused call gets; the model reads the reason.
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
    use sidekicks_provider::driver::hook_pauses::PausedRole;
    use sidekicks_provider::driver::test_registry::fixed_session_id;
    use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
    use sidekicks_std::port_registration::PortRegistration;
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use super::{CodexHookPause, CodexPauseRunControl, CodexRunPauses, paused_denial};
    use crate::hooks::collaboration::CollaborationTools;
    use crate::hooks::server::{
        CodexHookAnswer, CodexHookAnswerer, CodexHookCall, CodexHookDispatch, CodexHookEvent,
        CodexHookInput, CodexHookOwner,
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

        fn on_took_effect<'a>(
            &'a self,
            _: &'a super::Conversation,
            _: &'a str,
        ) -> super::BoxFuture<'a, ()> {
            self.took_effect.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(()))
        }

        fn owns_run(&self, _: &super::Conversation, _: RunId, _: Option<&str>) -> bool {
            !self.is_run_ended.load(Ordering::SeqCst)
        }
    }

    fn run_id() -> RunId {
        RunId::new("0190a5d2-7c1e-7d3a-9b2f-4c8e6a1f3b5e").expect("a valid run id")
    }

    /// The pause of a run of the fixed session.
    pub(super) fn pause() -> CodexHookPause {
        CodexHookPause::helper(fixed_session_id(), run_id())
    }

    /// Pauses over `agent_tree`, every call in the fixed session, with the run control they tell.
    pub(in crate::hooks) fn pauses_over(
        agent_tree: Arc<PortRegistration<Arc<dyn AgentTreeLookup>>>,
    ) -> (Arc<CodexRunPauses>, Arc<RecordingRunControl>) {
        let run_control = Arc::new(RecordingRunControl::default());
        let pauses = Arc::new(CodexRunPauses::new(
            run_control.clone(),
            agent_tree,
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
            owner: CodexHookOwner {
                session_id: fixed_session_id(),
                is_side_question: false,
            },
            arguments: Map::from_iter([
                ("hook_event_name".to_owned(), Value::from(event_name)),
                ("session_id".to_owned(), Value::from(LEAD)),
                ("turn_id".to_owned(), Value::from("turn-1")),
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
        pauses
            .pause(LEAD, PausedRole::Lead, pause(), false)
            .expect("the lead is live");

        let mut parked = call(&pauses, CodexHookEvent::PreToolUse, LEAD);
        assert!(is_still_held(&mut parked).await);
        assert_eq!(run_control.took_effect.load(Ordering::SeqCst), 1);

        pauses.interrupt_sent(fixed_session_id(), LEAD, run_id());
        assert_eq!(settled(parked).await, Some(paused_denial()));
        let after_the_interrupt = call(&pauses, CodexHookEvent::PreToolUse, LEAD);
        assert_eq!(settled(after_the_interrupt).await, Some(paused_denial()));

        assert!(
            pauses
                .resume(
                    LEAD,
                    &pause(),
                    super::HelperResume::Hook(Vec::new(), super::SteerRank::NextStep)
                )
                .expect("the lead is live")
                .had_taken_effect
        );
        let after_continue = call(&pauses, CodexHookEvent::PreToolUse, LEAD);
        assert_eq!(settled(after_continue).await, Some(CodexHookAnswer::Pass));
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_call_ends_when_its_token_cancels_and_on_nothing_else() {
        let (pauses, _run_control) = pauses();
        pauses
            .pause(HELPER, PausedRole::Helper, pause(), false)
            .expect("the helper is live");
        let token = CancellationToken::new();
        let mut held = tokio::spawn({
            let pauses = Arc::clone(&pauses);
            let token = token.clone();
            async move {
                let input = CodexHookInput {
                    owner: CodexHookOwner {
                        session_id: fixed_session_id(),
                        is_side_question: false,
                    },
                    event: CodexHookEvent::PreToolUse,
                    thread_id: HELPER.to_owned(),
                    root_thread_id: None,
                    turn_id: Some("turn-1".to_owned()),
                    collaboration: CollaborationTools::default(),
                    tool_name: None,
                    tool_use_id: None,
                    tool_input: None,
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
