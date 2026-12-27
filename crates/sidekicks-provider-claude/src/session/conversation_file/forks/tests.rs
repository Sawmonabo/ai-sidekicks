use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use super::resolve_claude_message;

// Writes conversation `id` into project folder `project` under `config`, one entry per line.
fn write_conversation(config: &Path, project: &str, id: &str, entries: &[Value]) {
    let folder = config.join("projects").join(project);
    fs::create_dir_all(&folder).expect("the project folder is made");
    let lines: Vec<String> = entries.iter().map(Value::to_string).collect();
    fs::write(folder.join(format!("{id}.jsonl")), lines.join("\n")).expect("the file is written");
}

// An entry a fork copied from entry `message_uuid` of conversation `session_id`.
fn copy(uuid: &str, parent_uuid: Option<&str>, session_id: &str, message_uuid: &str) -> Value {
    json!({
        "type": "user",
        "uuid": uuid,
        "parentUuid": parent_uuid,
        "forkedFrom": { "sessionId": session_id, "messageUuid": message_uuid },
    })
}

// A prompt taken mid-turn and sent as `s`, which a fork's copy keeps.
fn queued_prompt(uuid: &str, parent_uuid: &str) -> Value {
    json!({
        "type": "attachment",
        "uuid": uuid,
        "parentUuid": parent_uuid,
        "attachment": { "type": "queued_command", "source_uuid": "s", "prompt": "steer" },
    })
}

// `a` holds `m1 → m2 → m3` and the prompt `q` sent as `s`; `b` forks `a` whole and adds its own
// `n1`; `c` forks `b` whole; `d` forks `b` cut before `m2`'s copy; `e` forks a conversation whose
// file is gone; `f` and `g` each name the other as their source.
fn write_forks(config: &Path) {
    write_conversation(
        config,
        "-project-a",
        "a",
        &[
            json!({"type": "user", "uuid": "m1", "parentUuid": null, "message": {"content": "hi"}}),
            json!({"type": "assistant", "uuid": "m2", "parentUuid": "m1"}),
            json!({"type": "user", "uuid": "m3", "parentUuid": "m2", "message": {"content": "go"}}),
            queued_prompt("q", "m3"),
        ],
    );
    let mut b_entries = vec![
        copy("b1", None, "a", "m1"),
        copy("b2", Some("b1"), "a", "m2"),
        copy("b3", Some("b2"), "a", "m3"),
    ];
    let mut b_queued = queued_prompt("bq", "b3");
    b_queued["forkedFrom"] = json!({ "sessionId": "a", "messageUuid": "q" });
    b_entries.push(b_queued);
    b_entries.push(json!({"type": "user", "uuid": "n1", "parentUuid": "bq"}));
    write_conversation(config, "-project-b", "b", &b_entries);
    let mut c_queued = queued_prompt("cq", "c3");
    c_queued["forkedFrom"] = json!({ "sessionId": "b", "messageUuid": "bq" });
    write_conversation(
        config,
        "-project-a",
        "c",
        &[
            copy("c1", None, "b", "b1"),
            copy("c2", Some("c1"), "b", "b2"),
            copy("c3", Some("c2"), "b", "b3"),
            c_queued,
            copy("cn1", Some("cq"), "b", "n1"),
        ],
    );
    write_conversation(config, "-project-b", "d", &[copy("d1", None, "b", "b1")]);
    write_conversation(config, "-project-b", "e", &[copy("e1", None, "gone", "m1")]);
    write_conversation(config, "-project-b", "f", &[copy("f1", None, "g", "g1")]);
    write_conversation(config, "-project-b", "g", &[copy("g1", None, "f", "f1")]);
}

#[tokio::test]
async fn a_message_is_found_through_each_fork_and_a_queued_prompt_by_its_source_id() {
    let config = tempfile::tempdir().expect("a scratch folder");
    write_forks(config.path());

    assert!(matches!(
        resolve_claude_message(config.path(), "e", "m2", None).await,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ));

    for (conversation, message, expected) in [
        ("c", "m2", Some(("c2", true))),
        ("a", "s", Some(("q", false))),
        ("c", "s", Some(("cq", true))),
        ("d", "m2", None),
        ("f", "m2", None),
    ] {
        let found = tokio::time::timeout(
            Duration::from_secs(5),
            resolve_claude_message(config.path(), conversation, message, None),
        )
        .await
        .expect("the walk ends")
        .expect("the files read");

        let found = found
            .as_ref()
            .map(|entry| (entry.uuid.as_str(), entry.needs_resend));
        assert_eq!(found, expected, "{conversation}/{message}");
    }
}
