//! The person's move of a Codex helper to the background. A v2 helper's parent waits on every
//! live helper of its conversation and wakes on input steered into its turn, so the move steers
//! one note into the turn whose wait is open, and once Codex takes it each of the conversation's
//! live helpers is recorded as in the background. The note is the app's, not a message: no queue,
//! draft or undo point holds it, and its id has a form of its own, so whatever reads Codex's
//! record of the conversation knows it without the daemon's memory. A move of a helper of the
//! older multi-agent tools is refused, since the app does not steer a wait those tools run.

use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::command::helper_background::{
    HelperBackgroundParams, helper_move_unsupported,
};
use sidekicks_provider::driver::contract::error::DriverError;
use uuid::{Builder, Uuid};

use crate::attachments::compose_codex_text_input;
use crate::delivery::frames::CodexFrameDelivery;
use crate::run::control::CodexRunControl;
use crate::run::steer::{
    CodexSteerSend, CodexSteeredTurn, register_codex_steer_on_turn, send_registered_codex_steer,
};
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::calls::call_codex_session;
use crate::session::inbound::CodexSessionCall;
use crate::session::state::{CodexSessionRecord, CodexSteerContent};

/// The note steered into a waiting turn when the person moves its helpers to the background.
const CODEX_HELPER_MOVE_NOTE: &str = "The user moved the agents you were waiting on to the \
                                      background. Carry on without waiting for them; they keep \
                                      running.";

/// The 12 bits a note's id carries in its `UUIDv8` `custom_b` field, which no other id of the
/// app's carries, since every other id it mints is a `UUIDv7`.
const HELPER_MOVE_NOTE_ID_MARKER: u16 = 0x6B7;

/// A move begun on the session's task: the note's steer, registered on the waiting turn, and the
/// note's id, under which the wait it steers is held.
pub(crate) struct CodexHelperMove {
    /// The note's steer.
    send: CodexSteerSend,
    /// The note's id.
    note_id: QueueItemId,
}

impl CodexRunControl {
    /// Moves the helper `params` names to the background: steers the note into the turn whose
    /// wait waits on it and, once Codex takes it, records every live helper of that conversation
    /// as in the background. A steer Codex never answered may have been taken, so its move stays
    /// pending on the wait and the note's echo records it. Answers `false` when no wait is open on
    /// it, a move's note already went into that wait, or its turn ended first. Fails with
    /// `provider.capability.unsupported` for a helper of the older multi-agent tools, with
    /// Codex's own refusal of the steer, and with the unanswered request's refusal.
    pub(crate) async fn move_helper_to_background(
        &self,
        params: HelperBackgroundParams,
    ) -> Result<bool, DriverError> {
        let inbound = self.dependencies.slots.require_live(params.session_id)?;
        let begun = call_codex_session(&inbound, |reply| CodexSessionCall::BeginHelperMove {
            params,
            reply,
        })
        .await??;
        let Some(CodexHelperMove { send, note_id }) = begun else {
            return Ok(false);
        };
        let input = async {
            Ok(vec![compose_codex_text_input(
                CODEX_HELPER_MOVE_NOTE.to_owned(),
            )])
        };
        let sent = send_registered_codex_steer(&inbound, send, input).await;
        let is_taken = match &sent {
            Ok(_acknowledged) => Some(true),
            Err(DriverError::Unanswered(_unanswered)) => None,
            Err(_refused) => Some(false),
        };
        if let Some(is_taken) = is_taken {
            call_codex_session(&inbound, |reply| CodexSessionCall::SettleHelperMove {
                note_id,
                is_taken,
                reply,
            })
            .await?;
        }
        match sent {
            Ok(_acknowledged) => Ok(true),
            Err(DriverError::SteerTurnEnded(_ended)) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Whether `message_id` is the id of a note the app steered into a waiting turn when the person
/// moved its helpers to the background: what reads Codex's echo or record of a user message the
/// note became skips it, since the person never wrote it.
pub(crate) fn is_codex_helper_move_note(message_id: QueueItemId) -> bool {
    let uuid = Uuid::from(message_id);
    let bytes = uuid.as_bytes();
    uuid.get_version_num() == 8
        && u16::from_be_bytes([bytes[6] & 0x0F, bytes[7]]) == HELPER_MOVE_NOTE_ID_MARKER
}

/// Begins the move of the helper `params` names, on the session's task: takes the wait open on
/// its parent's conversation, registers the note's steer on that wait's turn and holds the move
/// pending on the wait. Answers `None` for a helper no longer live, no wait open, a wait a move
/// already steered, or a turn an interrupt is stopping. Fails with
/// `provider.capability.unsupported` for a helper of the older multi-agent tools, and as the
/// service's connection fails.
pub(crate) fn begin_codex_helper_move(
    record: &mut CodexSessionRecord,
    params: &HelperBackgroundParams,
) -> Result<Option<CodexHelperMove>, DriverError> {
    // A Codex helper's id is its own conversation's.
    let Some(child) = record
        .delivery
        .child_run_by_thread_id
        .get(params.subagent_id.as_str())
    else {
        return Ok(None);
    };
    if child.multi_agent_version == CodexMultiAgentVersion::V1 {
        return Err(helper_move_unsupported(params).into());
    }
    let Some(wait) = record
        .delivery
        .helper_waits
        .steerable(&child.parent_thread_id)
    else {
        return Ok(None);
    };
    let note_id = mint_helper_move_note_id();
    let turn = CodexSteeredTurn {
        run_id: params.run_id,
        thread_id: wait.thread_id.clone(),
        turn_id: wait.turn_id.clone(),
        targeted_turn_id: wait.turn_id.clone(),
    };
    match register_codex_steer_on_turn(record, turn, note_id, CodexSteerContent::HelperMoveNote) {
        Ok(send) => {
            record.delivery.helper_waits.begin_move(note_id, wait);
            Ok(Some(CodexHelperMove { send, note_id }))
        }
        Err(DriverError::SteerTurnEnded(_ended)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Settles a move on the session's task once Codex answered its note: a note Codex took records
/// the conversation's live helpers as in the background, unless its echo already did, and one it
/// refused lets a later move steer the same wait.
pub(crate) async fn settle_codex_helper_move(
    record: &mut CodexSessionRecord,
    delivery: &CodexFrameDelivery,
    note_id: QueueItemId,
    is_taken: bool,
) {
    if is_taken {
        delivery.record_helper_move(record, note_id).await;
    } else {
        record.delivery.helper_waits.release_move(note_id);
    }
}

// A note's id: a UUIDv8 whose `custom_a` and `custom_c` fields keep a fresh UUIDv7's time and
// random bits, and whose `custom_b` field is the note's marker.
fn mint_helper_move_note_id() -> QueueItemId {
    let mut bytes = mint_uuid_v7().into_bytes();
    let [marker_high, marker_low] = HELPER_MOVE_NOTE_ID_MARKER.to_be_bytes();
    bytes[6] = marker_high;
    bytes[7] = marker_low;
    QueueItemId::try_from(Builder::from_custom_bytes(bytes).into_uuid())
        .expect("a UUIDv8 with the RFC variant is a queue item id")
}
