//! A terminal session's replies read from a transcript its watch follows as it is written: each
//! awaited message delivered as its record lands, and at its idle notice answered by the turn it
//! started, given nothing more where it joined a turn under way, or not delivered where it left no
//! record.

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_provider::driver::session_messages::{TerminalTurn, conversation_reference};
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_std::port_registration::PortRegistration;

use super::ClaudePeerReplies;
use crate::live_sessions::ClaudeLiveSession;
use crate::session::scripted::daemon_services::RecordingPorts;

const DELIVERY_WINDOW: Duration = Duration::from_secs(5);

const PROMPT: &str = "6f1c1e0a-0000-4000-8000-000000000001";
const PROMPT_REPLY: &str = "6f1c1e0a-0000-4000-8000-000000000002";
const MESSAGE_M: &str = "6f1c1e0a-0000-4000-8000-0000000000a1";
const MESSAGE_B: &str = "6f1c1e0a-0000-4000-8000-0000000000b1";
const MESSAGE_C: &str = "6f1c1e0a-0000-4000-8000-0000000000c1";
const QUEUED_B: &str = "6f1c1e0a-0000-4000-8000-000000000003";
const OUR_FIRST: &str = "6f1c1e0a-0000-4000-8000-000000000004";
const OUR_LAST: &str = "6f1c1e0a-0000-4000-8000-000000000005";
const MESSAGE_N: &str = "6f1c1e0a-0000-4000-8000-0000000000d1";
const THEIR_REPLY: &str = "6f1c1e0a-0000-4000-8000-000000000006";

// The publisher the replies publish to, recording each reading.
fn recording_replies() -> (Arc<ClaudePeerReplies>, Arc<RecordingPorts>) {
    let recording = Arc::new(RecordingPorts::default());
    let readings: Arc<PortRegistration<Arc<dyn SessionMessageReadingPublisher>>> =
        Arc::new(PortRegistration::new("session message readings"));
    readings
        .register(recording.clone())
        .expect("the readings register once");
    (Arc::new(ClaudePeerReplies::new(readings)), recording)
}

// A terminal session `session_id`, as its registry file under `config_folder` names it.
fn terminal_session(config_folder: &Path, session_id: &str) -> ClaudeLiveSession {
    ClaudeLiveSession {
        session_id: Some(session_id.to_owned()),
        name: None,
        socket: None,
        host_session_id: None,
        registry_file: config_folder.join("sessions").join("4101.json"),
        process_id: 4101,
    }
}

// Appends each record to `transcript` as one JSON line.
fn append(transcript: &Path, records: &[Value]) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(transcript)
        .expect("the transcript opens");
    for record in records {
        writeln!(file, "{record}").expect("the record is written");
    }
}

// A `user` record a peer's message started a turn with.
fn peer_start(uuid: &str, parent: &str, merged: &[&str]) -> Value {
    json!({
        "type": "user", "uuid": uuid, "parentUuid": parent, "isMeta": true,
        "turnOrigin": "peer", "promptSource": "system", "mergedSendUuids": merged,
        "message": {"role": "user", "content": "a peer's message"},
    })
}

// An `assistant` record of message `message_id` holding one text block.
fn reply(uuid: &str, parent: &str, message_id: &str, text: &str) -> Value {
    json!({
        "type": "assistant", "uuid": uuid, "parentUuid": parent,
        "message": {"id": message_id, "content": [{"type": "text", "text": text}]},
    })
}

fn delivered(message_id: &str, turn_record: Option<&str>) -> SessionMessageReading {
    SessionMessageReading::Delivered {
        message_id: message_id.to_owned(),
        turn_record: turn_record.map(str::to_owned),
    }
}

// The answer to `message_id` from the turn the record `turn_record` started.
fn answered(message_id: &str, turn_record: &str, answer: &str) -> SessionMessageReading {
    SessionMessageReading::Answered {
        message_id: message_id.to_owned(),
        turn_record: turn_record.to_owned(),
        answer: Some(answer.to_owned()),
    }
}

// Killed by pairing the answer by order (M would read "theirs"), by pairing by the nearest peer
// ancestor (B's attachment would take M's answer), by an answer for an absorbed message, by idle
// with no record reading anything but `NotDelivered`, by one assistant message's blocks not
// joined ("s" alone), and by a notice no wait awaits being taken.
#[tokio::test]
async fn a_watched_transcript_answers_the_turn_each_message_started_and_no_other() {
    let scratch = tempfile::tempdir().expect("a scratch folder is made");
    let config_folder = scratch.path().join("config");
    let project_folder = config_folder.join("projects").join("-work-app");
    std::fs::create_dir_all(&project_folder).expect("the project folder is made");
    let session_id = "0d9e8f7a-1111-4222-8333-444455556666";
    let transcript = project_folder.join(format!("{session_id}.jsonl"));
    append(
        &transcript,
        &[
            json!({"type": "user", "uuid": PROMPT, "parentUuid": null,
                   "message": {"role": "user", "content": "the person's prompt"}}),
            reply(PROMPT_REPLY, PROMPT, "msg-prompt", "the prompt's answer"),
        ],
    );
    let (replies, recording) = recording_replies();
    let receiver = terminal_session(&config_folder, session_id);
    let mut waits = Vec::new();
    for (message_id, notice_id) in [(MESSAGE_M, "n-m"), (MESSAGE_B, "n-b"), (MESSAGE_C, "n-c")] {
        waits.push(
            replies
                .await_reply(&receiver, None, message_id.to_owned(), notice_id.to_owned())
                .await
                .expect("the reply is awaited"),
        );
    }

    append(&transcript, &[peer_start(MESSAGE_M, PROMPT_REPLY, &[])]);
    tokio::time::timeout(DELIVERY_WINDOW, recording.wait_for_message_readings(1))
        .await
        .expect("the first message arrives while the turn is running");
    append(
        &transcript,
        &[
            json!({"type": "attachment", "uuid": QUEUED_B, "parentUuid": MESSAGE_M,
                 "attachment": {"type": "queued_command", "source_uuid": MESSAGE_B}}),
        ],
    );
    tokio::time::timeout(DELIVERY_WINDOW, recording.wait_for_message_readings(2))
        .await
        .expect("both deliveries arrive before the idle notices");
    // One assistant message in two records, the second split across two writes.
    let last = reply(OUR_LAST, OUR_FIRST, "msg-ours", "s").to_string();
    let (last_head, last_tail) = last.split_at(last.len() / 2);
    append(
        &transcript,
        &[reply(OUR_FIRST, QUEUED_B, "msg-ours", "our")],
    );
    std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .and_then(|mut file| file.write_all(last_head.as_bytes()))
        .expect("half a record is written");
    // The idle notice for C drains the transcript while the last record is incomplete.
    assert!(replies.take_idle_notice("n-c").await);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .and_then(|mut file| writeln!(file, "{last_tail}"))
        .expect("the record's rest is written");
    append(
        &transcript,
        &[
            peer_start(MESSAGE_N, OUR_LAST, &[]),
            reply(THEIR_REPLY, MESSAGE_N, "msg-theirs", "theirs"),
        ],
    );

    assert!(!replies.take_idle_notice("n-unknown").await);
    for notice_id in ["n-m", "n-b"] {
        assert!(replies.take_idle_notice(notice_id).await);
    }
    let provider = crate::DESCRIPTOR.provider_id();
    let reference = conversation_reference(&provider, None, &config_folder, session_id);
    let turn = TerminalTurn::record(provider, reference, session_id, MESSAGE_M);
    assert_eq!(
        recording.message_readings(),
        vec![
            delivered(MESSAGE_M, Some(&turn)),
            delivered(MESSAGE_B, None),
            SessionMessageReading::NotDelivered {
                message_id: MESSAGE_C.to_owned(),
            },
            answered(MESSAGE_M, &turn, "ours"),
        ]
    );
}
