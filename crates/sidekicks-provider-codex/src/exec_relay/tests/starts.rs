//! A command's start through the relay: wrapped where a session's wrapper runs it, unwrapped with
//! no way to ask for a side question's copy, and its row ended at its process's end once its
//! service started again.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::command::CommandId;
use sidekicks_provider::command::running_set::unbound_running_command_sets;
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_workspace::git::process::environment::NO_PROMPT_ENVIRONMENT;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{
    CALL, COPY_THREAD, EXECUTOR_PROCESS, THREAD, command_id, conversation, relay_reporting_to,
    session_threads,
};
use crate::exec_relay::session_environments::{SessionEnvironment, SessionEnvironmentKind};

// A session's start runs under the wrapper even where it asks the executor for its own snapshot,
// which it then no longer asks for; a side question's copy's start runs unwrapped with the whole
// no-prompt environment and no askpass; a start the executor refuses is not kept. Killed by
// skipping the wrapper for a start that carries `shellSnapshot`, by wrapping a copy's start or
// giving it the askpass, by setting only git's terminal prompt off, and by keeping a refused start.
#[tokio::test]
async fn wraps_a_sessions_start_and_gives_a_copy_s_start_no_way_to_ask() {
    let folder = tempfile::tempdir().expect("a test folder");
    let session_id = new_session_id();
    let relay = relay_reporting_to(
        folder.path(),
        Some(unbound_running_command_sets()),
        session_threads(session_id),
    );
    let (executor, connection, _answers, mut fake) = conversation(&relay, session_id).await;
    let copy = SessionEnvironment {
        session_id,
        kind: SessionEnvironmentKind::Copy,
    };
    let (client, _copies) = mpsc::channel(16);
    let (_, copy_connection) = relay
        .attach_client(
            client,
            CancellationToken::new(),
            copy.environment_id().into(),
            Some(copy),
        )
        .expect("the copy attaches to its own environment");
    let _folders = relay.reserve_channel(session_id, None);
    let start = |id: u64, thread: &str, call: &str, process: &str, is_tty: bool| {
        json!({ "id": id, "method": "process/start", "params": {
            "processId": process,
            "argv": ["/usr/bin/git", "fetch"],
            "cwd": "file:///tmp",
            "env": { "KEPT": "1" },
            "tty": is_tty,
            "pipeStdin": !is_tty,
            "arg0": null,
            "shellSnapshot": {
                "scopeId": "scope-1",
                "shell": { "name": "bash", "path": "/bin/bash" },
            },
            "metadata": { "threadId": thread, "toolCallId": call },
        }})
        .to_string()
    };

    let session_start = tokio::spawn(Arc::clone(&relay).forward_process_start(
        Arc::clone(&executor),
        start(1, THREAD, CALL, EXECUTOR_PROCESS, true),
        true,
        connection,
    ));
    let wrapped = fake.next_sent().await;
    let copy_start = tokio::spawn(Arc::clone(&relay).forward_process_start(
        Arc::clone(&executor),
        start(2, COPY_THREAD, "call-copy", "8-copy", true),
        true,
        copy_connection,
    ));
    let unwrapped = fake.next_sent().await;
    fake.write(&json!({
        "id": unwrapped["id"],
        "error": { "code": -32603, "message": "spawn failed" },
    }))
    .await;
    copy_start.await.expect("the copy's start is passed on");

    let params = &wrapped["params"];
    assert_eq!(
        params["argv"][0],
        json!(std::env::current_exe().expect("the wrapper stand-in's path"))
    );
    assert_eq!(params["argv"][4], EXECUTOR_PROCESS);
    assert!(params.get("shellSnapshot").is_none(), "{params}");
    assert_eq!(
        params["env"]["GIT_ASKPASS"],
        json!(folder.path().join("askpass"))
    );
    let params = &unwrapped["params"];
    assert_eq!(params["argv"], json!(["/usr/bin/git", "fetch"]));
    let environment = params["env"].as_object().expect("an environment");
    for (name, value) in NO_PROMPT_ENVIRONMENT {
        assert_eq!(environment[name], value, "{name}");
    }
    assert!(!environment.contains_key("SSH_ASKPASS"), "{environment:?}");
    let copy_call = CommandId::new("call-copy".to_owned()).expect("a call id");
    assert_eq!(relay.relayed_command(session_id, &copy_call), None);
    assert!(relay.relayed_command(session_id, &command_id()).is_some());
    session_start.abort();

    let pipe_start = tokio::spawn(Arc::clone(&relay).forward_process_start(
        executor,
        start(3, THREAD, "call-pipe", "9-pipe", false),
        true,
        connection,
    ));
    let piped = fake.next_sent().await;
    assert_eq!(piped["params"]["argv"][0], wrapped["params"]["argv"][0]);
    assert_eq!(piped["params"]["pipeStdin"], true);
    fake.write(&json!({
        "id": piped["id"],
        "error": { "code": -32603, "message": "spawn failed" },
    }))
    .await;
    pipe_start.await.expect("the piped start is passed on");
}
