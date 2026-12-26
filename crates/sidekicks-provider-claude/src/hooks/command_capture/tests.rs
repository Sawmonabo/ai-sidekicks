use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_provider::command::channel::records::NotedWrapperCalls as _;
use sidekicks_provider::driver::test_registry::{fixed_session_id, new_session_id};
use sidekicks_provider::port::command_capture::{
    CaptureCall, CommandWindowEnd, held_capture, next_call, no_call,
};
use sidekicks_provider::process_identity::{ProviderProcessIdentity, TEST_PROVIDER_PROCESS};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{mpsc, watch};

use super::{ClaudeCommandClosing, ClaudeCommandLeg, ClaudeCommandTarget, ClaudeCommandWindows};
use crate::hooks::edit_checkpoint::tests::is_answered;
use crate::session::scripted::channel::ScriptedChannel;
use crate::session::transport::inbound::ClaudeInboundRequestId;

// The account every test answers as.
fn account() -> ProviderAccountId {
    ProviderAccountId::new("account-1".to_owned()).expect("an account id")
}

// A `PowerShell` call `tool_use_id` by the lead.
fn powershell_target(tool_use_id: &str) -> ClaudeCommandTarget {
    ClaudeCommandTarget {
        tool_use_id: tool_use_id.to_owned(),
        command: "Get-ChildItem".to_owned(),
        agent_id: None,
        executing_run_id: None,
        leg: ClaudeCommandLeg::Hook,
    }
}

// Opens the window of a lead's tool call and waits until the capture begins.
async fn open_target(
    windows: &ClaudeCommandWindows,
    called: &mut mpsc::UnboundedReceiver<CaptureCall>,
    process: ProviderProcessIdentity,
    target: ClaudeCommandTarget,
) {
    let opening = windows.begin_open(fixed_session_id(), process, target);
    let channel = ScriptedChannel::default();
    windows
        .open_then_answer(
            opening,
            &channel,
            &account(),
            ClaudeInboundRequestId::new("r-open".to_owned()),
        )
        .await;
    assert!(matches!(next_call(called).await, CaptureCall::Open(_)));
    assert!(matches!(
        next_call(called).await,
        CaptureCall::Began(_, true)
    ));
}

// Windows over a capture that lets every open through.
fn open_windows() -> (ClaudeCommandWindows, mpsc::UnboundedReceiver<CaptureCall>) {
    let (_opens, held) = watch::channel(Some(true));
    let (capture, called) = held_capture(held);
    (ClaudeCommandWindows::new(capture), called)
}

// Closes what a closer answered, as the session's task does.
fn close_all(
    windows: &ClaudeCommandWindows,
    closing: impl IntoIterator<Item = ClaudeCommandClosing>,
) {
    for closing in closing {
        windows.close(closing);
    }
}

// The window ended untold whose open was the `window`th.
fn untold(window: usize) -> CaptureCall {
    CaptureCall::Close(window, CommandWindowEnd::Untold)
}

// Killed by a window left open by a closer that ran while it opened.
#[tokio::test]
async fn a_result_closes_its_window_once_the_window_opens() {
    let (opens, held) = watch::channel(None);
    let (capture, mut called) = held_capture(held);
    let windows = Arc::new(ClaudeCommandWindows::new(capture));
    let channel = Arc::new(ScriptedChannel::default());
    let (session_id, process) = (fixed_session_id(), TEST_PROVIDER_PROCESS);
    let opening = windows.begin_open(session_id, process, powershell_target("toolu_1"));
    let answering = tokio::spawn({
        let windows = Arc::clone(&windows);
        let channel = Arc::clone(&channel);
        async move {
            windows
                .open_then_answer(
                    opening,
                    &*channel,
                    &account(),
                    ClaudeInboundRequestId::new("r1".to_owned()),
                )
                .await;
        }
    });
    assert_eq!(next_call(&mut called).await, CaptureCall::Open(1));

    assert!(
        windows
            .take_tool_result(session_id, "toolu_1", false)
            .is_none(),
        "an opening window cannot yet close"
    );
    opens.send(Some(true)).expect("the open waits on the test");
    answering.await.expect("the answer's task ends");

    assert_eq!(next_call(&mut called).await, CaptureCall::Began(1, true));
    assert_eq!(next_call(&mut called).await, untold(1));
    no_call(&mut called, "a window closed twice").await;
    assert!(is_answered(&channel, "r1"));
    assert!(lock(&windows.windows).is_empty());
}

// A shell call `tool_use_id` by the lead running `command`, which the wrapper runs, in the
// background where `is_background` says.
fn shell_target(tool_use_id: &str, command: &str, is_background: bool) -> ClaudeCommandTarget {
    ClaudeCommandTarget {
        tool_use_id: tool_use_id.to_owned(),
        command: command.to_owned(),
        agent_id: None,
        executing_run_id: None,
        leg: ClaudeCommandLeg::Wrapper { is_background },
    }
}

// Takes `target`'s pre-tool hook in `session_id` as the session's task does, and checks the hook
// was answered with no decision.
async fn take_pre_tool_hook(
    windows: &ClaudeCommandWindows,
    session_id: super::SessionId,
    target: ClaudeCommandTarget,
) {
    let opening = windows.begin_open(session_id, TEST_PROVIDER_PROCESS, target);
    let channel = ScriptedChannel::default();
    windows
        .open_then_answer(
            opening,
            &channel,
            &account(),
            ClaudeInboundRequestId::new("r-hook".to_owned()),
        )
        .await;
    assert_eq!(channel.answer_to("r-hook").await, json!({}));
}

// An equal line cannot identify two concurrent callers. A unique line still pairs after the
// shell's redirection rewrite, and the other session's note remains untouched.
#[tokio::test]
async fn a_wrapper_start_names_only_a_unique_call_of_its_line() {
    let (windows, mut called) = open_windows();
    let (session_id, other_session_id) = (fixed_session_id(), new_session_id());
    for (noted_session_id, tool_use_id, command) in [
        (session_id, "toolu_1", "ls"),
        (session_id, "toolu_2", "ls"),
        (session_id, "toolu_3", "dir > nul"),
        (other_session_id, "toolu_4", "ls"),
    ] {
        take_pre_tool_hook(
            &windows,
            noted_session_id,
            shell_target(tool_use_id, command, false),
        )
        .await;
    }
    no_call(&mut called, "a window opened for a noted call").await;
    let call = |tool_use_id: &str| Some(ToolCallId::new(tool_use_id.to_owned()).expect("an id"));

    assert_eq!(windows.pair_started_wrapper(session_id, "ls"), None);
    assert_eq!(windows.pair_started_wrapper(session_id, "ls"), None);
    assert_eq!(
        windows
            .pair_started_wrapper(session_id, "dir > /dev/null")
            .map(|call| call.tool_call_id),
        call("toolu_3")
    );

    close_all(
        &windows,
        windows.take_tool_result(session_id, "toolu_1", false),
    );
    close_all(
        &windows,
        windows.take_tool_result(session_id, "toolu_2", false),
    );
    no_call(&mut called, "a paired call recorded uncovered").await;
    assert!(lock(&windows.windows).contains_key(&(other_session_id, "toolu_4".to_owned())));
}

#[tokio::test]
async fn a_refused_call_closes_its_open_window_without_recording_a_result() {
    let (windows, mut called) = open_windows();
    let (session_id, process) = (fixed_session_id(), TEST_PROVIDER_PROCESS);
    let target = ClaudeCommandTarget {
        leg: ClaudeCommandLeg::Hook,
        ..shell_target("toolu_1", "ls", false)
    };
    open_target(&windows, &mut called, process, target).await;

    close_all(
        &windows,
        windows.take_refused(session_id, process, None, "toolu_1"),
    );
    assert_eq!(
        next_call(&mut called).await,
        CaptureCall::Close(1, CommandWindowEnd::Unrun)
    );
    close_all(
        &windows,
        windows.take_tool_result(session_id, "toolu_1", false),
    );

    no_call(&mut called, "a refused call took an after-capture").await;
    assert!(lock(&windows.windows).is_empty());
}
