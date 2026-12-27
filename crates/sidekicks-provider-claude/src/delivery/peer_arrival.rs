//! A message another session sent, as a hosted session's stream shows it: Claude Code replays each
//! message it takes in from its inbox as a `user` frame whose `origin.kind` is `peer`, under the
//! `uuid` its writer sent, the daemon's own id for a message it sent. Several queued messages from
//! one sender drain into one turn as one frame under the last one's `uuid` and the first one's
//! `msg_id`, so an arrival is keyed by the frame's `uuid`, never the sender's id.

use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageKind, SessionMessageSender,
};
use sidekicks_provider::run::turn_end::TurnOutcome;
use sidekicks_std::mutex_lock::lock;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::lenient_json::{Lenient as _, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageArrival, SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_std::port_registration::PortRegistration;

use crate::delivery::messages::ClaudeMessageFrame;

/// The `origin` kind of a message another session sent.
const PEER_ORIGIN_KIND: &str = "peer";

/// Where a `user` frame's message came from, each member read leniently.
#[derive(Deserialize)]
pub(crate) struct ClaudeMessageOrigin {
    #[serde(default, deserialize_with = "read_lenient")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    from: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    msg_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(rename = "fromSession", default, deserialize_with = "read_lenient")]
    from_session: Option<String>,
    #[serde(rename = "hopChain", default, deserialize_with = "read_lenient")]
    hop_chain: Option<LenientList<String>>,
    // Read as any value, so a number out of range or of another type reads as absent.
    #[serde(rename = "verifiedPeerPid", default)]
    verified_peer_pid: Option<Value>,
    #[serde(default, deserialize_with = "read_lenient")]
    body: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    members: Option<LenientList<ClaudeOriginMember>>,
}

// One message a merged frame drains.
#[derive(Deserialize)]
struct ClaudeOriginMember {
    #[serde(default, deserialize_with = "read_lenient")]
    msg_id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    body: Option<String>,
}

lenient_object!(ClaudeMessageOrigin, ClaudeOriginMember);

/// A frame's `origin` member, read leniently and boxed; `None` for a value of another shape.
pub(crate) fn read_boxed_origin<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Box<ClaudeMessageOrigin>>, D::Error> {
    Ok(ClaudeMessageOrigin::read(deserializer)?.map(Box::new))
}

/// The arrival `frame` tells on `session_id` under `run_id`, the run holding the turn: only a
/// peer message with a sender and the frame's `uuid`, `None` for any other frame. Its body is the
/// origin's own, else a merged frame's last message's, the one its `uuid` names.
pub(crate) fn read_peer_arrival(
    frame: &ClaudeMessageFrame,
    session_id: SessionId,
    run_id: Option<RunId>,
    is_turn_start: bool,
) -> Option<SessionMessageArrival> {
    let origin = frame.origin()?;
    if origin.kind.as_deref() != Some(PEER_ORIGIN_KIND) {
        return None;
    }
    let from = origin.from.clone().filter(|from| !from.is_empty())?;
    let message_id = frame.uuid()?.to_owned();
    let body = origin.body.clone().or_else(|| {
        origin
            .members
            .as_ref()
            .and_then(|LenientList(members)| members.last())
            .and_then(|member| member.body.clone())
    });
    Some(SessionMessageArrival {
        session_id,
        run_id,
        message_id,
        sender_message_id: origin.msg_id.clone(),
        from,
        from_session: origin.from_session.clone(),
        from_name: origin.name.clone(),
        hop_chain: origin
            .hop_chain
            .as_ref()
            .map_or_default(|LenientList(hops)| hops.clone()),
        sender_process_id: origin
            .verified_peer_pid
            .as_ref()
            .and_then(Value::as_u64)
            .and_then(|process_id| u32::try_from(process_id).ok()),
        body,
        attachments: Vec::new(),
        is_turn_start,
        peer_turn_number: None,
    })
}

/// The frames written to each hosted session until its stream takes or refuses them.
#[derive(Default)]
pub(crate) struct ClaudeHostedMessages {
    pending: Mutex<HashMap<String, Sent>>,
}

struct Sent {
    session_id: SessionId,
    run_id: Option<RunId>,
    delivery: SessionMessageDelivery,
    held: bool,
}

/// A turn's arrivals before its run opens, and the answer owed to its opening messages.
#[derive(Default)]
pub(crate) struct ClaudePeerTurn {
    early: Vec<SessionMessageArrival>,
    opening: Vec<String>,
    mixed_opening: bool,
    assistant: Option<String>,
    reply: String,
}

impl ClaudeHostedMessages {
    /// Remembers a message before the receiver can echo it, keeping merged members distinct.
    pub(crate) fn sending(
        &self,
        session_id: SessionId,
        run_id: Option<RunId>,
        delivery: &SessionMessageDelivery,
    ) {
        lock(&self.pending).insert(
            delivery.message_id.to_string(),
            Sent {
                session_id,
                run_id,
                delivery: delivery.clone(),
                held: false,
            },
        );
    }

    /// A held message awaits the person's decision through the end of the current turn.
    pub(crate) fn hold(&self, id: &str, held: bool) {
        if let Some(sent) = lock(&self.pending).get_mut(id) {
            if sent.held && !held {
                sent.run_id = None;
            }
            sent.held = held;
        }
    }

    /// Forgets the frame a hand-off or a policy refused.
    pub(crate) fn forget(&self, id: &str) {
        lock(&self.pending).remove(id);
    }

    /// A failed forward names a peer-supplied id. Only the intended inbox can settle it.
    pub(crate) fn forget_for(&self, session_id: SessionId, id: &str) -> bool {
        take_for(&mut lock(&self.pending), session_id, id).is_some()
    }

    /// Publishes the messages with no record at the end of the turn or at session close.
    pub(crate) fn settle(
        &self,
        session_id: SessionId,
        run: Option<RunId>,
        publisher: Option<&Arc<dyn SessionMessageReadingPublisher>>,
    ) {
        let missed: Vec<_> = lock(&self.pending)
            .extract_if(|_, sent| {
                sent.session_id == session_id
                    && (run.is_none()
                        || (!sent.held && (sent.run_id.is_none() || sent.run_id == run)))
            })
            .map(|(id, _)| id)
            .collect();
        if let Some(publisher) = publisher {
            for message_id in missed {
                publisher.publish(SessionMessageReading::NotDelivered { message_id });
            }
        }
    }

    /// Each frame names the last message by uuid and the first by sender id.
    pub(crate) fn arrivals(
        &self,
        frame: &ClaudeMessageFrame,
        arrival: SessionMessageArrival,
        turn: &mut ClaudePeerTurn,
    ) -> Vec<SessionMessageArrival> {
        let mut pending = lock(&self.pending);
        let mut ids = Vec::new();
        let mut include = |id: &String| {
            let sent = pending
                .get(id)
                .filter(|sent| sent.session_id == arrival.session_id);
            if arrival.is_turn_start
                && !sent.is_some_and(|sent| {
                    matches!(&sent.delivery.sender, SessionMessageSender::Session(_))
                        && matches!(&sent.delivery.kind, SessionMessageKind::Message { .. })
                })
            {
                turn.mixed_opening = true;
            }
            if sent.is_some() && !ids.contains(id) {
                ids.push(id.clone());
            }
        };
        let mut incomplete = false;
        if let Some(first) = &arrival.sender_message_id {
            include(first);
        }
        if let Some(LenientList(merged)) = &frame.merged_send_uuids {
            for id in merged {
                include(id);
            }
        }
        if let Some(LenientList(members)) =
            frame.origin().and_then(|origin| origin.members.as_ref())
        {
            for member in members {
                if let Some(id) = member.uuid.as_ref().or(member.msg_id.as_ref()) {
                    include(id);
                    incomplete |= member.msg_id.as_ref().is_some_and(|first| first != id);
                } else {
                    incomplete = true;
                }
            }
        }
        include(&arrival.message_id);
        turn.mixed_opening |= arrival.is_turn_start && incomplete;
        if !ids.contains(&arrival.message_id) {
            ids.push(arrival.message_id.clone());
        }
        let mut arrivals = Vec::new();
        for id in ids {
            let mut item = arrival.clone();
            item.message_id.clone_from(&id);
            if let Some(sent) = take_for(&mut pending, arrival.session_id, &id) {
                item.attachments = sent.delivery.attachments;
                let answers = sent.delivery.sender.session_id().is_some();
                if let SessionMessageSender::External {
                    address,
                    message_id,
                } = sent.delivery.sender
                {
                    item.from = address;
                    item.from_name = Some(sent.delivery.sender_name);
                    item.from_session = None;
                    item.sender_message_id = Some(message_id);
                    item.sender_process_id = None;
                }
                match sent.delivery.kind {
                    SessionMessageKind::Message {
                        body, hop_chain, ..
                    } => {
                        item.body = Some(body);
                        item.hop_chain = hop_chain;
                        if item.is_turn_start && answers {
                            turn.opening.push(id);
                        }
                    }
                    SessionMessageKind::Answer { body }
                    | SessionMessageKind::TaskResult { body } => item.body = Some(body),
                    SessionMessageKind::Webhook(_)
                    | SessionMessageKind::WakeUp(_)
                    | SessionMessageKind::Reminder { .. } => {}
                }
            }
            if item.run_id.is_some() {
                arrivals.push(item);
            } else {
                turn.early.push(item);
            }
        }
        arrivals
    }
}

impl ClaudePeerTurn {
    /// A person's addressed message can merge with a tool call from the same sender.
    /// Resolve the whole opening before publishing any member of it.
    pub(crate) fn peers_only(&self) -> bool {
        !self.mixed_opening && !self.opening.is_empty()
    }

    /// Attaches peer frames that came before the first system frame to the run it opened.
    pub(crate) fn open(&mut self, run_id: RunId) -> Vec<SessionMessageArrival> {
        let mut arrivals = std::mem::take(&mut self.early);
        for arrival in &mut arrivals {
            arrival.run_id = Some(run_id);
        }
        arrivals
    }

    /// Joins consecutive blocks of just the last assistant message.
    pub(crate) fn assistant(&mut self, frame: &ClaudeMessageFrame) {
        if self.opening.is_empty() {
            return;
        }
        if self.assistant.as_deref() != frame.provider_message_id() {
            self.assistant = frame.provider_message_id().map(str::to_owned);
            self.reply.clear();
        }
        self.reply.push_str(&frame.prompt_text());
    }

    /// Sends each opening message the same turn record. A partial answer never survives failure.
    pub(crate) fn finish(
        self,
        run_id: RunId,
        outcome: &TurnOutcome,
        frame: &Value,
        publisher: &dyn SessionMessageReadingPublisher,
    ) {
        for message_id in self.opening {
            let turn_record = run_id.to_string();
            publisher.publish(match outcome {
                TurnOutcome::Completed => SessionMessageReading::Answered {
                    message_id,
                    turn_record,
                    answer: (!self.reply.is_empty()).then(|| self.reply.clone()),
                },
                TurnOutcome::Failed(_) => SessionMessageReading::Failed {
                    message_id,
                    turn_record,
                    notice: super::turn_end::describe_turn_failure(frame.as_object()),
                },
                TurnOutcome::Interrupted(_) => return,
            });
        }
    }
}

fn take_for(pending: &mut HashMap<String, Sent>, session_id: SessionId, id: &str) -> Option<Sent> {
    if pending.get(id)?.session_id != session_id {
        return None;
    }
    pending.remove(id)
}

/// Publishes each arrival on the run that received it.
pub(crate) fn publish_peer_arrivals(
    readings: &PortRegistration<Arc<dyn SessionMessageReadingPublisher>>,
    arrivals: Vec<SessionMessageArrival>,
    peer_turn_number: Option<SafeInt<1>>,
) {
    if let Some(publisher) = readings.port() {
        for mut arrival in arrivals {
            if arrival.is_turn_start {
                arrival.peer_turn_number = peer_turn_number;
            }
            publisher.publish(SessionMessageReading::Arrived(arrival));
        }
    }
}
