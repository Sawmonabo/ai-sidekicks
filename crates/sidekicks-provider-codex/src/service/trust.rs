//! Trust for the daemon's two command hooks on the terminal service the daemon starts on the
//! person's own Codex folder, the read of the hooks a running service's command line set, and the
//! check that a conversation lists the hook rows its config sent as trusted. Codex runs a hook only
//! once its hash is recorded as trusted and skips an untrusted one without a word, so the daemon
//! lists the hooks, records the hash of each of its own that is not yet trusted, and lists again
//! to confirm before any conversation; a conversation's rows carry their trust in its config, so
//! they are only listed before its first turn.

use serde_json::{Map, Value, json};
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;

use crate::app_server_protocol::{
    CONFIG_VALUE_WRITE_METHOD, ConfigValueWriteParams, MergeStrategy,
};
use crate::service::command_line::{CodexHookCommands, CodexListedHook};
use crate::service::hook_listing::{
    CodexHookListTarget, HooksListReply, HooksListRow, SESSION_FLAGS_HOOK_SOURCE, is_daemon_hook,
    list_hooks,
};
use crate::session::errors::CodexError;
use crate::thread::settings::hook_rows::{CodexHookRow, codex_hook_row_keys};
use crate::transport::connection::CodexAppServerConnection;

/// Where Codex keeps each hook's trusted hash, by the hook's key.
const HOOK_STATE_KEY_PATH: &str = "hooks.state";

// One of the daemon's hooks as the service lists it.
struct DaemonHook {
    key: String,
    current_hash: String,
    is_trusted: bool,
}

/// Records the trusted hash of each of the daemon's `hook_commands` the terminal service lists
/// untrusted, in one upsert, then lists the hooks again. Fails with `CodexError::Transport` when
/// the service does not list a daemon hook with its key and hash, its reply cannot be read, or a
/// daemon hook is still untrusted after the write, since an untrusted hook never runs; a failed
/// request fails as the connection reports it.
pub(crate) async fn trust_codex_daemon_hooks(
    connection: &CodexAppServerConnection,
    hook_commands: &CodexHookCommands,
) -> Result<(), CodexError> {
    let reply = list_hooks(connection, CodexHookListTarget::ServiceFolder).await?;
    // Each untrusted hook's key, naming its trusted hash, merged into what the config holds.
    let untrusted: Map<String, Value> = read_daemon_hooks(&reply, hook_commands)?
        .into_iter()
        .filter(|hook| !hook.is_trusted)
        .map(|hook| (hook.key, json!({ "trusted_hash": hook.current_hash })))
        .collect();
    if untrusted.is_empty() {
        return Ok(());
    }
    connection
        .request(
            CONFIG_VALUE_WRITE_METHOD,
            &ConfigValueWriteParams {
                key_path: HOOK_STATE_KEY_PATH.to_owned(),
                value: Value::Object(untrusted),
                merge_strategy: MergeStrategy::Upsert,
                file_path: None,
                expected_version: None,
            },
        )
        .await?;
    let relisted = list_hooks(connection, CodexHookListTarget::ServiceFolder).await?;
    if read_daemon_hooks(&relisted, hook_commands)?
        .iter()
        .any(|hook| !hook.is_trusted)
    {
        return Err(CodexError::Transport {
            detail: "The Codex service still lists a daemon hook as untrusted after its hash was \
                     recorded, so the hook would never run."
                .to_owned(),
            cause: None,
        });
    }
    Ok(())
}

/// Every hook the service's command line set, with its event as the daemon's hooks name it
/// (`PreToolUse`), for the comparison with the hooks this daemon would start the service with; a
/// member the reply leaves out reads empty, so the hook still counts. Fails as the connection's
/// request does, and with `CodexError::Transport` for an unreadable reply.
pub(crate) async fn list_codex_hooks(
    connection: &CodexAppServerConnection,
) -> Result<Vec<CodexListedHook>, CodexError> {
    let reply = list_hooks(connection, CodexHookListTarget::ServiceFolder).await?;
    Ok(reply
        .data
        .iter()
        .flat_map(super::hook_listing::HooksListEntry::listed_hooks)
        .filter(|hook| hook.source.as_deref() == Some(SESSION_FLAGS_HOOK_SOURCE))
        .map(|hook| CodexListedHook {
            event_name: hook_event_name(&hook.event_name.unwrap_or_default()),
            command: hook.command.unwrap_or_default(),
            timeout_seconds: hook.timeout_sec.unwrap_or_default(),
        })
        .collect())
}

// The event as a hook's config names it: `hooks/list` writes `preToolUse`, the config
// `PreToolUse`.
fn hook_event_name(listed: &str) -> String {
    let mut characters = listed.chars();
    characters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(characters).collect()
    })
}

/// Checks only the rows sent on this conversation, including a read-only copy's narrower set.
pub(crate) async fn confirm_codex_hook_rows(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    rows: &[CodexHookRow],
) -> Result<(), CodexError> {
    if rows.is_empty() {
        return Ok(());
    }
    let reply = list_hooks(connection, CodexHookListTarget::Conversation(thread_id)).await?;
    let listed: Vec<HooksListRow> = reply
        .data
        .iter()
        .flat_map(super::hook_listing::HooksListEntry::listed_hooks)
        .collect();
    for (row, key) in rows.iter().zip(codex_hook_row_keys(rows)) {
        let daemon_tool = row.handler.get("server").and_then(Value::as_str)
            == Some(DAEMON_HOOKS_TOOL_SERVER_NAME);
        let status = listed
            .iter()
            .find(|hook| {
                // The daemon has one tool per event, independent of the agent's hook positions.
                if daemon_tool {
                    is_daemon_hook(hook, None)
                        && hook
                            .event_name
                            .as_deref()
                            .is_some_and(|event| event.eq_ignore_ascii_case(&row.event))
                        && hook.tool.as_deref() == row.handler.get("tool").and_then(Value::as_str)
                } else {
                    hook.source.as_deref() == Some(SESSION_FLAGS_HOOK_SOURCE)
                        && hook.key.as_deref() == Some(key.as_str())
                }
            })
            // A row the person's hook state switched off reads as disabled whatever its trust.
            .map(|hook| match hook.enabled {
                Some(false) => "disabled",
                Some(true) | None => hook.trust_status.as_deref().unwrap_or_default(),
            });
        if matches!(status, Some("trusted" | "managed")) {
            continue;
        }
        let provider_words: Vec<&str> = reply
            .data
            .iter()
            .flat_map(|entry| {
                entry
                    .warnings
                    .iter()
                    .map(String::as_str)
                    .chain(entry.errors.iter().map(|error| error.message.as_str()))
            })
            .collect();
        let state = status.map_or_else(
            || "does not list it".to_owned(),
            |status| format!("lists it as \"{status}\""),
        );
        return Err(CodexError::Transport {
            detail: format!(
                "Codex {state} for the hook row \"{key}\" its conversation was started with, so \
                 the hook would never run. Codex says: {}",
                if provider_words.is_empty() {
                    "nothing more".to_owned()
                } else {
                    provider_words.join("; ")
                }
            ),
            cause: None,
        });
    }
    Ok(())
}

// The daemon's two hooks in `reply`, the pre-tool one first; fails when either is not listed as
// a command-line hook with its key and hash.
fn read_daemon_hooks(
    reply: &HooksListReply,
    hook_commands: &CodexHookCommands,
) -> Result<[DaemonHook; 2], CodexError> {
    let find = |command: &str| {
        reply
            .data
            .iter()
            .flat_map(super::hook_listing::HooksListEntry::listed_hooks)
            .find_map(|hook| read_daemon_hook(hook, hook_commands, command))
            .ok_or_else(|| CodexError::Transport {
                detail: "The Codex service does not list a hook the daemon started it with, so it \
                         cannot be trusted and would never run."
                    .to_owned(),
                cause: None,
            })
    };
    Ok([
        find(&hook_commands.pre_tool_use)?,
        find(&hook_commands.post_tool_use)?,
    ])
}

// `hook` read as the daemon's hook running `command`, one of `hook_commands`, when the listing's
// own test names it the daemon's, which needs its `handlerType` to read `command`, and it has a
// key and a hash. Codex runs a `managed` hook as it runs a trusted one, so both count, though a
// hook from the session's flags is never managed.
fn read_daemon_hook(
    hook: HooksListRow,
    hook_commands: &CodexHookCommands,
    command: &str,
) -> Option<DaemonHook> {
    if !is_daemon_hook(&hook, Some(hook_commands)) || hook.command.as_deref() != Some(command) {
        return None;
    }
    let is_trusted = matches!(hook.trust_status.as_deref(), Some("trusted" | "managed"));
    Some(DaemonHook {
        key: hook.key.filter(|key| !key.is_empty())?,
        current_hash: hook
            .current_hash
            .filter(|current_hash| !current_hash.is_empty())?,
        is_trusted,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Value, json};

    use super::confirm_codex_hook_rows;
    use crate::service::supervisor::test_service::listed_daemon_hook_rows;
    use crate::session::errors::CodexError;
    use crate::thread::settings::hook_rows::codex_daemon_hook_rows;
    use crate::transport::connection::scripted_service::scripted_connection;

    /// The conversation the check lists the hooks of.
    const THREAD_ID: &str = "thread-1";

    // The listed hook of the daemon's row on `event`, from the session flags under `trust`.
    fn listed_row(event: &str, trust: &str) -> Value {
        let mut listed = listed_daemon_hook_rows()
            .find(|row| row["eventName"] == event)
            .expect("a daemon hook on this event");
        listed["key"] = json!(format!("other-position-{event}"));
        listed["trustStatus"] = json!(trust);
        listed
    }

    // The daemon's row on `event`, trusted, that the person's hook state switched off.
    fn disabled_row(event: &str) -> Value {
        let mut row = listed_row(event, "trusted");
        row["enabled"] = json!(false);
        row
    }

    // A conversation starts only when it lists every row its config sent as trusted, and a start
    // that fails says which row and carries Codex's own words. Killed by the check skipped, by a
    // listing of the service's hooks in place of the conversation's, by an untrusted row counted
    // as listed, and by a trusted row that is switched off counted as listed.
    #[rstest]
    #[case::every_row_trusted(
        vec![
            listed_row("preToolUse", "trusted"),
            listed_row("postToolUse", "trusted"),
            listed_row("preModelRequest", "trusted"),
            listed_row("postModelRequest", "trusted"),
            listed_row("subagentStop", "trusted"),
            listed_row("stop", "trusted"),
        ],
        None
    )]
    #[case::a_row_missing(
        vec![listed_row("preToolUse", "trusted")],
        Some("does not list it for the hook row \"/<session-flags>/config.toml:post_tool_use:0:0\"")
    )]
    #[case::a_row_untrusted(
        vec![listed_row("preToolUse", "untrusted"), listed_row("postToolUse", "trusted")],
        Some("lists it as \"untrusted\" for the hook row \"/<session-flags>/config.toml:pre_tool")
    )]
    #[case::a_row_disabled(
        vec![
            listed_row("preToolUse", "trusted"),
            listed_row("postToolUse", "trusted"),
            listed_row("preModelRequest", "trusted"),
            disabled_row("postModelRequest"),
        ],
        Some("lists it as \"disabled\" for the hook row \"/<session-flags>/config.toml:post_model_request")
    )]
    #[tokio::test]
    async fn a_conversation_starts_only_with_every_sent_hook_row_listed_and_trusted(
        #[case] hooks: Vec<Value>,
        #[case] refusal: Option<&str>,
    ) {
        let (connection, mut script, _frames) = scripted_connection();
        let answering = async {
            let request = script.next_sent().await;
            assert_eq!(request["method"], "hooks/list");
            assert_eq!(request["params"]["threadId"], THREAD_ID);
            script.answer(
                &request,
                &json!({ "data": [{
                    "cwd": "/work/app",
                    "hooks": hooks,
                    "warnings": ["a hook file is unreadable"],
                    "errors": [{ "path": "/work/app/.codex/hooks.json", "message": "bad matcher" }],
                }]}),
            );
        };
        let (confirmed, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            let rows = codex_daemon_hook_rows();
            tokio::join!(
                confirm_codex_hook_rows(&connection, THREAD_ID, &rows),
                answering
            )
        })
        .await
        .expect("the check settles");
        match (confirmed, refusal) {
            (Ok(()), None) => {}
            (Err(CodexError::Transport { detail, .. }), Some(refusal)) => {
                assert!(detail.contains(refusal), "{detail}");
                assert!(
                    detail.contains("a hook file is unreadable; bad matcher"),
                    "{detail}"
                );
            }
            (confirmed, refusal) => panic!("checked {confirmed:?}, expected {refusal:?}"),
        }
    }
}
