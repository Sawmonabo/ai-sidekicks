//! Cutting a Codex conversation in place or on a copied fork to before one of the person's
//! messages, its running turns stopped first, and, on the session's task, to before a turn too long
//! for the model's window, so the next message does not carry it again. Codex cuts only the
//! conversation; the files the cut turns wrote are the daemon's to restore.

use std::sync::Arc;

use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::subagent::SubagentId;
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_provider::driver::native_helpers::{HelperHistory, HelperRewind, HelperRewindResult};
use sidekicks_provider::driver::rewind::{
    RewindBoundary, RewindConversationParams, RewindConversationResult, RewindTargetPresence,
};

use crate::app_server_protocol::{THREAD_REVERT_METHOD, ThreadRevertParams};
use crate::notification_routing::CodexRoutedFrames;
use crate::run::control::interrupt_codex_run;
use crate::run::start::CodexRunStart;
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::session::calls::{
    CodexSessionCallDependencies, CodexSessionTask, call_codex_session, wait_for_codex_turns,
};
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::establishment::resumed_thread::ReopenTarget;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::fork::{CodexForkDependencies, establish_codex_fork};
use crate::session::history::{
    CodexSoughtMessage, CodexTurnListing, find_codex_turn, read_codex_turns,
};
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound, CodexSessionInboundSender};
use crate::session::slots::CodexSessionSlots;
use crate::session::state::CodexSessionRecord;
use crate::thread::view::{CodexThreadStatus, request_thread_reading};
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

/// The fallback a rewind takes for a message the conversation does not hold.
const REWIND_TARGET_UNKNOWN: &str = "rewind-target-not-a-recorded-boundary";

/// The fallback a rewind takes when a running turn did not stop in time.
const REWIND_TURN_IN_PROGRESS: &str = "rewind-deferred-turn-in-progress";

/// A turn id no Codex thread holds: Codex names a turn by a version 7 UUID, `auto-compact-<n>`
/// or, for a turn its history rebuilds, `rollout-<n>`, none with a colon. A cut sent before it
/// changes nothing: Codex brings its listing up to its own record, then refuses it `turn not
/// found`.
const CODEX_NO_TURN_ID: &str = "sidekicks:no-turn";

/// What the session recorded of the turn one of the person's messages started.
pub(crate) struct CodexMessageTurn {
    /// The connection the session's conversation is on, or why the service has none.
    pub(crate) connection: Result<Arc<CodexAppServerConnection>, CodexError>,
    /// The session's conversation.
    pub(crate) thread_id: String,
    /// The turn, `None` when the session recorded none still in the conversation.
    pub(crate) turn_id: Option<String>,
    /// Whether a cut of the session's conversation took the message.
    pub(crate) is_cut: bool,
}

/// Cuts sessions' conversations back in place, each cut inside its session's claimed slot.
pub(crate) struct CodexConversationRewind {
    slots: Arc<CodexSessionSlots>,
    config_forks: Arc<CodexConfigForks>,
    run_start: Arc<CodexRunStart>,
}

/// What a cut sent inside the session's claim came to.
enum CodexCut {
    /// `thread/revert` answered; `false` where the session moved to another conversation first.
    Sent {
        /// Whether the cut was sent on the session's conversation.
        is_cut: bool,
    },
    /// Codex holds no turn with the message: a cut it already made took it.
    AlreadyMade,
    /// The turn recovery was asked to keep is missing.
    MissingAgreedTurn,
    /// Nothing Codex lists names a turn to cut before.
    NoTurn,
}

// A recovery can encounter provider turns that have no entry in the daemon's transcript.
enum RecoveryTarget {
    Before { thread_id: String, turn_id: String },
    Aligned,
    Missing,
}

const MISSING_AGREED_TURN: &str = "Codex no longer has the last agreed turn.";

async fn recovery_target(
    inbound: &CodexSessionInboundSender,
    params: &RewindConversationParams,
) -> Result<RecoveryTarget, CodexError> {
    let reading = call_codex_session(inbound, |reply| CodexSessionCall::ReadSession {
        thread_id: None,
        reply,
    })
    .await?;
    let thread_id = reading.thread_id;
    let connection = reading.connection?;
    let mut turns = read_codex_turns(&connection, &thread_id).await?.into_iter();
    if params.boundary == RewindBoundary::AfterTurn {
        let agreed = if let Some(id) = &params.target_turn_id {
            id.as_str().to_owned()
        } else {
            let sought = CodexSoughtMessage {
                message_id: &params.target_message_id,
                opener_id: params.target_turn_opener_id.as_deref(),
                turn_id: None,
            };
            let CodexTurnListing::Listed { turn_id } =
                find_codex_turn(&connection, &thread_id, sought).await?
            else {
                return Ok(RecoveryTarget::Missing);
            };
            turn_id
        };
        if !turns.any(|turn| turn.id == agreed) {
            return Ok(RecoveryTarget::Missing);
        }
    }
    Ok(match turns.next() {
        Some(turn) => RecoveryTarget::Before {
            thread_id,
            turn_id: turn.id,
        },
        None => RecoveryTarget::Aligned,
    })
}

impl CodexConversationRewind {
    /// A rewind claiming each session's slot through `slots`, after the config forks in flight,
    /// and holding the session's turn starts through `run_start`.
    pub(crate) fn new(
        slots: Arc<CodexSessionSlots>,
        config_forks: Arc<CodexConfigForks>,
        run_start: Arc<CodexRunStart>,
    ) -> Self {
        Self {
            slots,
            config_forks,
            run_start,
        }
    }

    /// Cuts the conversation back to before one of the person's messages; a running turn is
    /// stopped and its end awaited first, up to the request deadline, and no turn starts from the
    /// stop until the cut is done. A message the session recorded no turn for is looked up in the
    /// conversation's history, and where Codex lists no turn holding it the cut goes before the
    /// turn the daemon's log names or, with none named, before a turn no thread holds. A cut Codex
    /// refuses for a turn its own record does not hold, which it reads having first brought its
    /// listing up to that record, is followed by the history read again: the turn holding the
    /// message is cut before, and a conversation that holds none is `TargetNotHeld`, the record
    /// then showing the cut Codex already made, with the turns it lists. Degrades on a legacy
    /// thread that shows no turn holding the message and for a turn that did not stop; fails with
    /// `CodexError::Transport` when the session was established anew meanwhile.
    pub(crate) async fn rewind(
        &self,
        params: &RewindConversationParams,
    ) -> Result<RewindConversationResult, CodexError> {
        self.config_forks.join(params.session_id).await;
        let inbound = self.slots.require_live(params.session_id)?;
        let target = if params.boundary == RewindBoundary::BeforeMessage {
            let Some(target) = self.read_message_turn(&inbound, params).await? else {
                return Ok(degraded(REWIND_TARGET_UNKNOWN));
            };
            Some(target)
        } else {
            None
        };
        // The turn starts are held before the claim, the order a turn start that forks takes them.
        let cut = self
            .run_start
            .send_apart_from_turn_starts(params.session_id, async {
                let _claim = self.slots.claim_establishing(params.session_id).await?;
                if !stop_running_turns(&inbound).await? {
                    return Ok(None);
                }
                let Some((thread_id, before_turn_id)) = target else {
                    // Read after the stop so the last provider-only turn has reached history.
                    let cut = match recovery_target(&inbound, params).await? {
                        RecoveryTarget::Before { thread_id, turn_id } => CodexCut::Sent {
                            is_cut: revert_before(&inbound, &thread_id, &turn_id).await?,
                        },
                        RecoveryTarget::Aligned => CodexCut::Sent { is_cut: true },
                        RecoveryTarget::Missing => CodexCut::MissingAgreedTurn,
                    };
                    return Ok(Some(cut));
                };
                let reverted = revert_before(&inbound, &thread_id, &before_turn_id).await;
                let cut = match reverted {
                    Err(error) if error.is_turn_not_found(&before_turn_id) => {
                        cut_after_refusal(&inbound, params, thread_id).await?
                    }
                    reverted => CodexCut::Sent { is_cut: reverted? },
                };
                Ok::<_, CodexError>(Some(cut))
            })
            .await?;
        match cut {
            None => Ok(degraded(REWIND_TURN_IN_PROGRESS)),
            Some(CodexCut::Sent { is_cut: true }) => {
                Ok(RewindConversationResult::Applied { fork: None })
            }
            Some(CodexCut::Sent { is_cut: false }) => Err(CodexError::Transport {
                detail: format!(
                    "Codex session \"{}\" was re-established while its turn was stopping.",
                    params.session_id
                ),
                cause: None,
            }),
            Some(CodexCut::AlreadyMade) => Ok(RewindConversationResult::TargetNotHeld {
                fallback_action: Some(REWIND_TARGET_UNKNOWN.to_owned()),
                // The undo adopts the cut Codex already made, so nothing restarts.
                can_restart_at_message: false,
            }),
            Some(CodexCut::NoTurn) => Ok(degraded(REWIND_TARGET_UNKNOWN)),
            Some(CodexCut::MissingAgreedTurn) => Ok(RewindConversationResult::MessageMissing(
                MISSING_AGREED_TURN,
            )),
        }
    }

    /// Whether the conversation still holds one of the person's messages: it reads cut away only
    /// where the session's record shows it taken by a cut Codex applied or by a refused cut that
    /// showed it made, each sent with Codex's listing first brought up to its own record. Any
    /// other is looked for in the turns Codex lists, read newest first with no items and stopped
    /// at the first turn started before the message's send: the turn the session recorded or the
    /// daemon's log named for it, or a turn holding the message's id or its turn opener's
    /// ([`find_codex_turn`]). Since the listing can lag Codex's own record, a message it does not
    /// show is not read as gone: it reads unconfirmed where a turn of it is known and held where
    /// none is, as on a conversation Codex lists no turn of, and the cut [`Self::rewind`] sends
    /// tells the two apart. A known turn is where the search looks first, never the proof of a
    /// cut, since a retry's fork drops it and sends the message again on a new turn. Fails with
    /// `CodexError::Transport` when the session is not live, and as a request fails.
    pub(crate) async fn read_target(
        &self,
        params: &RewindConversationParams,
    ) -> Result<RewindTargetPresence, CodexError> {
        let inbound = self.slots.require_live(params.session_id)?;
        if params.boundary != RewindBoundary::BeforeMessage {
            return Ok(match recovery_target(&inbound, params).await? {
                RecoveryTarget::Before { .. } => RewindTargetPresence::Held,
                RecoveryTarget::Aligned => RewindTargetPresence::CutAway,
                RecoveryTarget::Missing => {
                    RewindTargetPresence::MessageMissing(MISSING_AGREED_TURN)
                }
            });
        }
        let message_id = params.target_message_id.as_str();
        let recorded = call_codex_session(&inbound, |reply| CodexSessionCall::ReadMessageTurn {
            message_id: message_id.to_owned(),
            reply,
        })
        .await?;
        if recorded.is_cut {
            return Ok(RewindTargetPresence::CutAway);
        }
        // A revert whose answer was lost leaves the record as it was, so Codex is asked.
        let sought = CodexSoughtMessage {
            message_id,
            opener_id: params.target_turn_opener_id.as_deref(),
            turn_id: recorded
                .turn_id
                .as_deref()
                .or(params.target_turn_id.as_ref().map(ProviderTurnId::as_str)),
        };
        let listing = find_codex_turn(&*recorded.connection?, &recorded.thread_id, sought).await?;
        Ok(match listing {
            CodexTurnListing::Listed { turn_id } => {
                if recorded.turn_id.is_none() {
                    record_message_turn(&inbound, recorded.thread_id, message_id, turn_id);
                }
                RewindTargetPresence::Held
            }
            CodexTurnListing::Unlisted if sought.turn_id.is_some() => {
                RewindTargetPresence::UnconfirmedCut
            }
            CodexTurnListing::Unlisted
            | CodexTurnListing::Empty
            | CodexTurnListing::Indeterminate => RewindTargetPresence::Held,
        })
    }

    // The conversation and the turn the cut goes before for one of the person's messages: the
    // session's own record, else the conversation's history, which also serves a conversation this
    // daemon did not start or has forked, else, where Codex lists no turn holding it, the turn the
    // daemon's log names, else a turn no thread holds, whose refusal brings Codex's listing up to
    // its own record. `None` on a legacy thread whose turns show no message holding it.
    async fn read_message_turn(
        &self,
        inbound: &CodexSessionInboundSender,
        params: &RewindConversationParams,
    ) -> Result<Option<(String, String)>, CodexError> {
        let message_id = params.target_message_id.as_str();
        let recorded = call_codex_session(inbound, |reply| CodexSessionCall::ReadMessageTurn {
            message_id: message_id.to_owned(),
            reply,
        })
        .await?;
        if let Some(turn_id) = recorded.turn_id {
            return Ok(Some((recorded.thread_id, turn_id)));
        }
        let listing = find_codex_turn(
            &*recorded.connection?,
            &recorded.thread_id,
            CodexSoughtMessage {
                message_id,
                opener_id: params.target_turn_opener_id.as_deref(),
                turn_id: params.target_turn_id.as_ref().map(ProviderTurnId::as_str),
            },
        )
        .await?;
        let turn_id = match listing {
            CodexTurnListing::Listed { turn_id } => {
                record_message_turn(
                    inbound,
                    recorded.thread_id.clone(),
                    message_id,
                    turn_id.clone(),
                );
                turn_id
            }
            // Codex looks the turn up in its own record before it cuts, so the cut lands where
            // the turn is only missing from the listing, and is refused where a cut took it.
            CodexTurnListing::Empty | CodexTurnListing::Unlisted => params
                .target_turn_id
                .as_ref()
                .map_or(CODEX_NO_TURN_ID, ProviderTurnId::as_str)
                .to_owned(),
            CodexTurnListing::Indeterminate => return Ok(None),
        };
        Ok(Some((recorded.thread_id, turn_id)))
    }
}

/// What the session recorded of the turn `message_id` started, read on the session's task.
pub(crate) fn read_codex_message_turn(
    record: &CodexSessionRecord,
    message_id: &str,
) -> CodexMessageTurn {
    CodexMessageTurn {
        connection: record.service.connection(),
        thread_id: record.thread_id.clone(),
        turn_id: record
            .turn_id_by_client_message_id
            .get(message_id)
            .filter(|turn_id| record.turn_boundaries.contains(turn_id))
            .cloned(),
        is_cut: record.cut_client_message_ids.contains(message_id),
    }
}

/// Records the turn of the person's message `message_id` that `thread_id`'s history listed, on
/// the session's task; a session that moved to another conversation meanwhile records none.
pub(crate) fn record_codex_message_turn(
    record: &mut CodexSessionRecord,
    thread_id: &str,
    message_id: String,
    turn_id: String,
) {
    if record.thread_id == thread_id {
        record
            .turn_id_by_client_message_id
            .insert(message_id, turn_id);
    }
}

/// Brings the record to a cut of `thread_id` before the person's message `message_id` that Codex
/// already made, on the session's task: its turns become `listed_turn_ids`, oldest first, as Codex
/// lists them, and the message and every message of a turn no longer kept read cut away. A
/// session that moved to another conversation meanwhile adopts nothing.
pub(crate) fn adopt_codex_cut(
    record: &mut CodexSessionRecord,
    thread_id: &str,
    listed_turn_ids: Vec<String>,
    message_id: String,
) {
    if record.thread_id != thread_id {
        return;
    }
    record.turn_boundaries = listed_turn_ids;
    forget_cut_turns(record);
    record.cut_client_message_ids.insert(message_id);
}

async fn request_revert(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    turn_id: &str,
) -> Result<(), CodexError> {
    connection
        .request(
            THREAD_REVERT_METHOD,
            &ThreadRevertParams {
                thread_id: thread_id.to_owned(),
                before_turn_id: turn_id.to_owned(),
            },
        )
        .await?;
    Ok(())
}

/// A helper has its own thread. Neither the session's stop and fork fallback nor
/// the lead's message and context indexes apply to a cut on that thread.
pub(crate) async fn revert_helper(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexSessionCallDependencies,
    target: &HelperRewind,
    apply: bool,
) -> Result<HelperRewindResult, CodexError> {
    use HelperRewindResult::{Applied, Available, Unavailable};
    const CHANGED: &str =
        "Codex couldn’t verify this Sidekick’s conversation. Its changes stay in place.";
    let record = &mut *task.record;
    let id = target.helper.as_str();
    if record.session_id != target.session_id
        || record.provider_account_id != target.account
        || record.thread_id != target.root
        || ((apply || target.history.is_some())
            && record.binding_id.as_ref() != Some(&target.binding_id))
        || id == target.root
        || record.delivery.waiting_helper_thread_ids.contains(id)
        || record
            .delivery
            .child_run_by_thread_id
            .get(id)
            .into_iter()
            .chain(record.delivery.resting_helper_by_thread_id.get(id))
            .any(|child| {
                child
                    .bound
                    .as_ref()
                    .is_some_and(|run| run.child_run_id != target.run_id)
            })
    {
        return Ok(Unavailable(CHANGED));
    }
    let connection = record.service.connection()?;
    let service = Arc::clone(&record.service);
    let account = record.provider_account_id.clone();
    let call = CodexCall::new(&service, &account, &connection)?;
    let _payer = call.hold()?;
    let mut current = id;
    let mut cold = false;
    for parent in target
        .ancestors
        .iter()
        .map(SubagentId::as_str)
        .chain(std::iter::once(target.root.as_str()))
    {
        let Some(thread) =
            request_thread_reading(&connection, current, CODEX_REQUEST_TIMEOUT).await?
        else {
            return Ok(Unavailable(CHANGED));
        };
        if current == target.root
            || thread.id.as_deref() != Some(current)
            || thread.spawned_by.as_deref() != Some(parent)
        {
            return Ok(Unavailable(CHANGED));
        }
        if current == id {
            if !thread.can_accept_direct_input
                || thread.multi_agent_version
                    != crate::service::supervisor::routing::CodexMultiAgentVersion::V1
            {
                return Ok(Unavailable(
                    "Codex doesn’t allow direct changes to this Sidekick’s conversation.",
                ));
            }
            cold = thread.status == Some(CodexThreadStatus::NotLoaded);
            if (apply || target.history.is_some())
                && !cold
                && thread.status != Some(CodexThreadStatus::Idle)
            {
                return Ok(Unavailable(
                    "Codex can only undo this Sidekick’s work when it’s idle.",
                ));
            }
        }
        current = parent;
    }
    let Some(before) = target.turns.first() else {
        return Ok(Unavailable(
            "Codex can only undo a whole turn. The extra work needs its own turn.",
        ));
    };
    if apply && cold {
        Box::pin(record.reopen_thread(
            &dependencies.forks.services,
            &connection,
            id,
            crate::app_server_protocol::TurnItemsView::NotLoaded,
            ReopenTarget::ApprovedHelper(dependencies.runs.run_routes.helper_tree()),
        ))
        .await?;
        if !request_thread_reading(&connection, id, CODEX_REQUEST_TIMEOUT)
            .await?
            .is_some_and(|thread| {
                thread.id.as_deref() == Some(id)
                    && thread.status == Some(CodexThreadStatus::Idle)
                    && thread.can_accept_direct_input
            })
        {
            return Ok(Unavailable(CHANGED));
        }
    }
    let turns = super::history::record::helper_history(&connection, id)
        .await
        .map_err(CodexError::Driver)?;
    let digest = |turns: &[(String, Sha256Hex)]| {
        digest_canonical_json(&serde_json::json!(turns))
            .expect("turn ids and digests have bounded depth")
    };
    let original = digest(&turns);
    if !apply && let Some(expected) = &target.history {
        // This read only reconciles a saved authorization. A missing id alone
        // cannot tell us whether earlier work was also lost or a new turn arrived.
        if original == expected.retained {
            forget_helper_turns(record, target);
            return Ok(Applied);
        }
        if original != expected.original {
            return Ok(Unavailable(CHANGED));
        }
    }
    let Some(cut) = turns.iter().position(|(turn, _)| turn == before.as_str()) else {
        return Ok(Unavailable(CHANGED));
    };
    if !turns[cut..]
        .iter()
        .map(|(turn, _)| turn.as_str())
        .eq(target.turns.iter().map(ProviderTurnId::as_str))
    {
        return Ok(Unavailable(
            "Codex found other turns after this Sidekick’s last agreed turn.",
        ));
    }
    let history = HelperHistory {
        original,
        retained: digest(&turns[..cut]),
    };
    if !apply {
        return Ok(Available(history));
    }
    if target.history.as_ref() != Some(&history) {
        return Ok(Unavailable(CHANGED));
    }
    call.check()?;
    if !service.registered_on(&record.inbound, &target.root)
        || !service.registered_on(&record.inbound, id)
    {
        return Ok(Unavailable(CHANGED));
    }
    match request_revert(&connection, id, before.as_str()).await {
        Err(error) if error.needs_fork_for_revert() => {
            return Ok(Unavailable(
                "Codex can’t undo this Sidekick’s history without replacing its conversation.",
            ));
        }
        Err(error)
            if error.provider_refusal_words()
                == Some("ephemeral threads do not support thread/revert") =>
        {
            return Ok(Unavailable(
                "Codex can’t undo a temporary Sidekick conversation.",
            ));
        }
        Err(error)
            if error.is_standing_refusal()
                || error.is_service_overloaded()
                || error.is_service_draining() =>
        {
            return Ok(Unavailable(
                "Codex declined to undo this Sidekick’s conversation. Its changes stay in place.",
            ));
        }
        other => other?,
    }
    forget_helper_turns(record, target);
    Ok(Applied)
}

// A later helper message must not reuse an approval or hook for a removed turn.
fn forget_helper_turns(record: &mut CodexSessionRecord, target: &HelperRewind) {
    let id = target.helper.as_str();
    for child in record
        .delivery
        .child_run_by_thread_id
        .get_mut(id)
        .into_iter()
        .chain(record.delivery.resting_helper_by_thread_id.get_mut(id))
    {
        if child
            .hook_turn_id
            .as_ref()
            .is_some_and(|turn_id| target.turns.iter().any(|turn| turn.as_str() == turn_id))
        {
            child.hook_turn_id = None;
        }
    }
}

/// Cuts before a turn, using a copied fork when Codex refuses an in-place revert on that
/// history. Returns false if the record moved in the meantime. Fails on a refusal or lost reply.
pub(crate) async fn revert_codex_turns(
    task: &mut CodexSessionTask<'_>,
    dependencies: &CodexForkDependencies,
    thread_id: &str,
    turn_id: &str,
) -> Result<(bool, CodexRoutedFrames), CodexError> {
    if task.record.thread_id != thread_id {
        return Ok((false, CodexRoutedFrames::default()));
    }
    let connection = task.record.service.connection()?;
    let reverted = request_revert(&connection, thread_id, turn_id).await;
    if let Err(error) = reverted {
        if !error.needs_fork_for_revert() {
            return Err(error);
        }
        let binding = task.record.binding_id.clone();
        let routed = Box::pin(establish_codex_fork(
            task,
            dependencies,
            Some(turn_id),
            binding,
        ))
        .await?;
        return Ok((true, routed));
    }
    if let Some(cut) = task
        .record
        .turn_boundaries
        .iter()
        .position(|boundary| boundary == turn_id)
    {
        task.record.turn_boundaries.truncate(cut);
    }
    forget_cut_turns(task.record);
    Ok((true, CodexRoutedFrames::default()))
}

// Sends the cut before `turn_id` of `thread_id` on the session's task.
async fn revert_before(
    inbound: &CodexSessionInboundSender,
    thread_id: &str,
    turn_id: &str,
) -> Result<bool, CodexError> {
    call_codex_session(inbound, |reply| CodexSessionCall::RevertBefore {
        thread_id: thread_id.to_owned(),
        turn_id: turn_id.to_owned(),
        reply,
    })
    .await?
}

// After Codex refused a cut for a turn its own record lacks, which it reads having first brought
// its listing up to that record, reads the history again for the message: a turn holding it is cut
// before, recorded as the message's; a conversation listing no turn holding it has the cut adopted
// on the record with the turns it lists, the one list read the adoption takes, so the ask that
// follows the refusal reads it and reads the message before the point on that same listing. Fails
// as a request fails.
async fn cut_after_refusal(
    inbound: &CodexSessionInboundSender,
    params: &RewindConversationParams,
    thread_id: String,
) -> Result<CodexCut, CodexError> {
    let message_id = params.target_message_id.as_str();
    let recorded = call_codex_session(inbound, |reply| CodexSessionCall::ReadMessageTurn {
        message_id: message_id.to_owned(),
        reply,
    })
    .await?;
    let sought = CodexSoughtMessage {
        message_id,
        opener_id: params.target_turn_opener_id.as_deref(),
        turn_id: None,
    };
    let connection = recorded.connection?;
    Ok(
        match find_codex_turn(&connection, &thread_id, sought).await? {
            CodexTurnListing::Listed { turn_id } => {
                record_message_turn(inbound, thread_id.clone(), message_id, turn_id.clone());
                CodexCut::Sent {
                    is_cut: revert_before(inbound, &thread_id, &turn_id).await?,
                }
            }
            CodexTurnListing::Empty => {
                adopt_listed_turns(inbound, thread_id, Vec::new(), message_id);
                CodexCut::AlreadyMade
            }
            CodexTurnListing::Unlisted => {
                let listed = read_codex_turns(&connection, &thread_id).await?;
                let listed_turn_ids = listed.into_iter().map(|turn| turn.id).collect();
                adopt_listed_turns(inbound, thread_id, listed_turn_ids, message_id);
                CodexCut::AlreadyMade
            }
            CodexTurnListing::Indeterminate => CodexCut::NoTurn,
        },
    )
}

// Brings the record on the session's task to a cut Codex already made before `message_id` of
// `thread_id`, its turns those Codex lists; a session whose task ended keeps no turns to adopt.
fn adopt_listed_turns(
    inbound: &CodexSessionInboundSender,
    thread_id: String,
    listed_turn_ids: Vec<String>,
    message_id: &str,
) {
    let _unheard = inbound
        .push(CodexSessionInbound::Call(CodexSessionCall::AdoptCut {
            thread_id,
            listed_turn_ids,
            message_id: message_id.to_owned(),
        }))
        .is_ok();
}

// Records on the session's task the turn Codex listed holding `message_id` on `thread_id`; a
// session whose task ended keeps no turns to record.
fn record_message_turn(
    inbound: &CodexSessionInboundSender,
    thread_id: String,
    message_id: &str,
    turn_id: String,
) {
    let _unheard = inbound
        .push(CodexSessionInbound::Call(
            CodexSessionCall::RecordMessageTurn {
                thread_id,
                message_id: message_id.to_owned(),
                turn_id,
            },
        ))
        .is_ok();
}

// Interrupts every run whose turn runs and waits, within the request deadline, for each turn the
// interrupts stopped to end; `false` when one is still live or ending past it.
async fn stop_running_turns(inbound: &CodexSessionInboundSender) -> Result<bool, CodexError> {
    let reading = call_codex_session(inbound, |reply| CodexSessionCall::ReadSession {
        thread_id: None,
        reply,
    })
    .await?;
    let mut runs: Vec<RunId> = Vec::new();
    for run_id in reading.live_turn_runs {
        if !runs.contains(&run_id) {
            runs.push(run_id);
        }
    }
    if runs.is_empty() {
        return Ok(true);
    }
    for run_id in runs {
        interrupt_codex_run(inbound, run_id).await?;
    }
    let deadline = CodexTurnEndDeadline::for_request();
    let has_stopped =
        wait_for_codex_turns(inbound, CodexTurnWait::StoppedTurns, Some(&deadline)).await?;
    let after = call_codex_session(inbound, |reply| CodexSessionCall::ReadSession {
        thread_id: None,
        reply,
    })
    .await?;
    Ok(has_stopped && after.live_turn_runs.is_empty())
}

// Moves each of the person's messages whose turn `turn_boundaries` no longer keeps from the
// message-to-turn map to the messages a cut took.
fn forget_cut_turns(record: &mut CodexSessionRecord) {
    record.pending_context_cut = Some(record.turn_boundaries.len());
    let kept = &record.turn_boundaries;
    let cut = &mut record.cut_client_message_ids;
    record
        .turn_id_by_client_message_id
        .retain(|message_id, turn_id| {
            let is_kept = kept.contains(turn_id);
            if !is_kept {
                cut.insert(message_id.clone());
            }
            is_kept
        });
}

fn degraded(fallback_action: &str) -> RewindConversationResult {
    RewindConversationResult::Degraded {
        fallback_action: Some(fallback_action.to_owned()),
    }
}

#[cfg(test)]
mod tests;
