//! The session controls Codex carries on the conversation itself: its permission level, moved
//! from its next turn; Build or Plan as its collaboration mode, sent with the session's model and
//! the session's requested effort; and `Allow once` on a block its reviewer made at Reviewed,
//! which starts no turn: Codex adds the approval to the turn running on the conversation or, with
//! none running, to the conversation's history.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::controls::methods::SessionMode;
use sidekicks_provider::driver::run_control::OverrideDenialParams;
use sidekicks_provider::driver::session_control::UpdatePermissionLevelParams;

use crate::app_server_protocol::{
    THREAD_APPROVE_GUARDIAN_DENIED_ACTION_METHOD, THREAD_SETTINGS_UPDATE_METHOD,
    THREAD_SETTINGS_UPDATED_METHOD, ThreadApproveGuardianDeniedActionParams,
};
use crate::lifecycle::CodexDriverParts;
use crate::notification_routing::CodexRoutedFrames;
use crate::permission_level::{
    CodexApprovalPolicy, compose_codex_approval_policy, compose_codex_level_settings,
};
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::session::calls::{CodexSessionTask, call_codex_session, wait_for_codex_turns};
use crate::session::errors::CodexError;
use crate::session::fork::fork_onto_settings;
use crate::session::inbound::{CodexSessionCall, CodexSessionInboundSender};
use crate::session::slots::CodexSessionSlots;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::{
    CodexThreadSettingsUpdateParams, compose_codex_collaboration_mode, compose_codex_level_config,
};
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};

// The members of a `thread/settings/updated` the effort's read reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SettingsUpdatedFrame {
    thread_id: Option<String>,
    thread_settings: Option<EffortSettings>,
}

#[derive(Deserialize)]
struct EffortSettings {
    effort: Option<String>,
}

/// Sends `Allow once` on the blocks Codex's reviewer made.
pub(crate) struct CodexSessionControls {
    slots: Arc<CodexSessionSlots>,
}

/// Moves the conversation `thread_id` to `mode` from its next turn, as Codex's own collaboration
/// mode on `model` at `reasoning_effort`, with the mode's built-in instructions; the level and its
/// profile stay as they are. Fails as the request fails.
pub(crate) async fn update_codex_session_mode(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    mode: SessionMode,
    model: &str,
    reasoning_effort: Option<&str>,
) -> Result<(), CodexError> {
    connection
        .request(
            THREAD_SETTINGS_UPDATE_METHOD,
            &CodexThreadSettingsUpdateParams {
                thread_id: thread_id.to_owned(),
                collaboration_mode: Some(compose_codex_collaboration_mode(
                    mode,
                    model.to_owned(),
                    reasoning_effort,
                )),
                permissions: None,
                approval_policy: None,
                approvals_reviewer: None,
                service_tier: None,
            },
        )
        .await?;
    Ok(())
}

impl CodexSessionRecord {
    /// The approval policy a new turn inherits, including a managed profile fallback.
    pub(crate) fn approval_policy(&self) -> CodexApprovalPolicy {
        compose_codex_approval_policy(self.fallback_level.unwrap_or(self.thread_settings.level))
    }

    /// Leaving requested or reported full access requires new profile names.
    pub(super) fn leaves_full_access(&self, next: PermissionLevel) -> bool {
        next != PermissionLevel::Yolo
            && (self.thread_settings.level == PermissionLevel::Yolo
                || self.fallback_level == Some(PermissionLevel::Yolo))
    }
}

/// Changes the level from the next turn. Leaving full access waits for an idle conversation and
/// a confirmed fork under fresh names, with the old binding and level retained on failure.
pub(crate) async fn move_codex_permission_level(
    task: &mut CodexSessionTask<'_>,
    parts: &CodexDriverParts,
    params: &UpdatePermissionLevelParams,
) -> Result<CodexRoutedFrames, CodexError> {
    let level = params.execution_posture.permission_level();
    let record = &mut *task.record;
    if !params.is_provider_reported && record.leaves_full_access(level) {
        // A settings update would select a name the project could have written while at YOLO.
        if record.is_turn_in_flight(None) {
            return Err(CodexError::SessionTurnInFlight {
                session_id: record.session_id,
            });
        }
        let binding = record.binding_id.clone();
        let routed = fork_onto_settings(task, &parts.calls.forks, None, binding, level)
            .await
            .map_err(|error| {
                error.refused_as(
                    RefusalCode::SessionPermissionLevelNotOffered,
                    "Codex refused the permission level",
                )
            })?;
        task.record.execution_posture = params.execution_posture.clone();
        task.record.is_config_fork_owed = false;
        return Ok(routed);
    }
    let folders = &record.thread_settings.profile_folders;
    let posture = compose_codex_level_settings(level, folders);
    let config_before = compose_codex_level_config(record.thread_settings.level, folders);
    let config_after = compose_codex_level_config(level, folders);
    let is_coming_back = record.service.is_coming_back();
    if !is_coming_back && !params.is_provider_reported {
        record.permission_profiles.note_asked(&posture.permissions);
        record
            .service
            .connection()?
            .request(
                THREAD_SETTINGS_UPDATE_METHOD,
                &CodexThreadSettingsUpdateParams {
                    thread_id: record.thread_id.clone(),
                    collaboration_mode: None,
                    permissions: Some(posture.permissions),
                    approval_policy: Some(posture.approval_policy.into()),
                    approvals_reviewer: Some(posture.approvals_reviewer.into()),
                    service_tier: None,
                },
            )
            .await
            .map_err(|error| {
                error.refused_as(
                    RefusalCode::SessionPermissionLevelNotOffered,
                    "Codex refused the permission level",
                )
            })?;
    }
    // A resume after a crash sends the level the record holds, and a turn the daemon starts runs
    // at its posture. A move made settles a fallback: the daemon stored it, or the person chose
    // another level.
    record.thread_settings.level = level;
    record.fallback_level = None;
    record.is_fallback_level_owed = false;
    record.execution_posture = params.execution_posture.clone();
    if config_before != config_after {
        if is_coming_back {
            record.is_config_fork_owed = true;
        } else {
            parts.config_forks.owe(record);
        }
    }
    Ok(CodexRoutedFrames::default())
}

/// Keeps the reasoning effort a `thread/settings/updated` of the session's own conversation names,
/// none when it names none, so a mode move sends it back; any other frame changes nothing.
pub(crate) fn observe_codex_reasoning_effort(
    record: &mut CodexSessionRecord,
    method: &str,
    params: &RawValue,
) {
    if method != THREAD_SETTINGS_UPDATED_METHOD {
        return;
    }
    let Some(updated) = read_codex_object::<SettingsUpdatedFrame>(params.get()) else {
        return;
    };
    if updated.thread_id.as_deref() != Some(record.thread_id.as_str()) {
        return;
    }
    let Some(settings) = updated.thread_settings else {
        return;
    };
    record.reasoning_effort = settings.effort.filter(|effort| !effort.is_empty());
}

impl CodexSessionControls {
    /// Controls reaching each session through `slots`.
    pub(crate) fn new(slots: Arc<CodexSessionSlots>) -> Self {
        Self { slots }
    }

    /// Sends `Allow once` for a block Codex's reviewer made, with the review Codex sent as the
    /// block, on the conversation it was made in, which Codex adds to the turn running there or,
    /// with none, to the conversation's history, starting no turn. A conversation the service has
    /// not loaded is resumed first. On the session's own conversation a turn the daemon is stopping
    /// is waited out first, within the request deadline, past which this fails with
    /// `CodexError::SessionTurnInFlight`, nothing sent. Fails as the requests fail.
    pub(crate) async fn override_denial(
        &self,
        params: OverrideDenialParams,
    ) -> Result<(), CodexError> {
        let event: Value = serde_json::from_str(params.provider_denial.get()).map_err(|error| {
            CodexError::Transport {
                detail: "The stored reviewer block does not read as JSON.".to_owned(),
                cause: Some(Box::new(error)),
            }
        })?;
        let session_id = params.session_id;
        let inbound = self.slots.require_live(session_id)?;
        let denial_thread_id = event
            .get("threadId")
            .and_then(Value::as_str)
            .filter(|thread_id| !thread_id.is_empty())
            .map(str::to_owned);
        let read_session = |thread_id: Option<String>| {
            call_codex_session(&inbound, |reply| CodexSessionCall::ReadSession {
                thread_id,
                reply,
            })
        };
        let mut reading = read_session(denial_thread_id.clone()).await?;
        let thread_id = denial_thread_id.unwrap_or_else(|| reading.thread_id.clone());
        if thread_id == reading.thread_id {
            // Sent into a turn the daemon is stopping, the approval would go with the input that
            // turn drops as it ends.
            let has_stopped = wait_for_codex_turns(
                &inbound,
                CodexTurnWait::StoppedTurns,
                Some(&CodexTurnEndDeadline::for_request()),
            )
            .await?;
            if !has_stopped {
                return Err(CodexError::SessionTurnInFlight { session_id });
            }
            reading = read_session(Some(thread_id.clone())).await?;
        }
        let is_helper = thread_id != reading.thread_id;
        let sent = send_approval(
            &*reading.connection?,
            thread_id.clone(),
            event,
            !reading.is_thread_loaded,
            &inbound,
        )
        .await;
        // A helper Codex no longer holds is let go whole on its session; a session that ended
        // meanwhile let it go with everything else, and the approval's own failure is the answer.
        if is_helper
            && let Err(error) = &sent
            && error.is_thread_not_found()
            && let Err(let_go_error) =
                call_codex_session(&inbound, |reply| CodexSessionCall::LetGoHelper {
                    helper_thread_id: thread_id,
                    reply,
                })
                .await
        {
            tracing::debug!(
                %session_id,
                error = &let_go_error as &(dyn std::error::Error + 'static),
                "a helper codex no longer holds went with its ended session"
            );
        }
        sent
    }
}

// Sends the approval of `event` on `thread_id`, the conversation resumed first where the service
// has not loaded it, carrying the session's memory switch.
async fn send_approval(
    connection: &CodexAppServerConnection,
    thread_id: String,
    event: Value,
    needs_resume: bool,
    inbound: &CodexSessionInboundSender,
) -> Result<(), CodexError> {
    if needs_resume {
        call_codex_session(inbound, |reply| CodexSessionCall::ReopenThread {
            thread_id: thread_id.clone(),
            register_helper: false,
            reply,
        })
        .await??;
    }
    connection
        .request(
            THREAD_APPROVE_GUARDIAN_DENIED_ACTION_METHOD,
            &ThreadApproveGuardianDeniedActionParams { event, thread_id },
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::json;
    use serde_json::value::RawValue;
    use sidekicks_provider::driver::run_control::OverrideDenialParams;
    use sidekicks_provider::driver::test_registry::new_run_id;

    use super::CodexSessionControls;
    use crate::session::test_fixture::messages::{
        answer_loaded_servers_reads, answer_personal_permissions_reads,
    };
    use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

    // Kills: the resume dropped, which Codex answers with "thread not found"; the resume sent with
    // no `config`, which loads the conversation under the home's own memory settings; and `Allow
    // once` on the session's idle conversation opened as a run waiting for a turn Codex never
    // starts, since Codex records the approval there with no new turn.
    #[tokio::test]
    async fn allow_once_reaches_the_blocked_conversation_and_starts_no_turn() {
        let mut session = TestCodexSession::start().await;
        session.task.record.thread_settings.auto_memory = Some(true);
        let controls = CodexSessionControls::new(Arc::clone(&session.slots));
        let denial = json!({
            "threadId": "thread-left",
            "turnId": "turn-3",
            "action": {"type": "command", "command": "rm -rf build"},
        });
        let allow = controls.override_denial(OverrideDenialParams {
            session_id: session.task.record.session_id,
            run_id: new_run_id(),
            provider_denial: RawValue::from_string(denial.to_string()).expect("the denial is JSON"),
        });
        let task = &mut session.task;
        let script = &mut session.scripted.script;
        let flow = async {
            answer_personal_permissions_reads(script).await;
            answer_loaded_servers_reads(script).await;
            let resumed = script.next_sent().await;
            assert_eq!(
                resumed["method"], "thread/resume",
                "the conversation is loaded first"
            );
            assert_eq!(resumed["params"]["threadId"], "thread-left");
            let config = &resumed["params"]["config"];
            assert_eq!(config["memories.use_memories"], true);
            assert_eq!(config["memories.generate_memories"], true);
            assert_eq!(config["features.memories"], true);
            assert_eq!(
                config["default_permissions"],
                resumed["params"]["permissions"]
            );
            let cwd = resumed["params"]["cwd"]
                .as_str()
                .expect("the session folder");
            assert_eq!(config["projects"][cwd]["trust_level"], "trusted");
            script.answer(
                &resumed,
                &json!({"thread": {"id": "thread-left", "sessionId": "codex-session"}}),
            );
            let approved = script.next_sent().await;
            assert_eq!(approved["method"], "thread/approveGuardianDeniedAction");
            assert_eq!(approved["params"]["threadId"], "thread-left");
            assert_eq!(
                approved["params"]["event"], denial,
                "the stored block goes as sent"
            );
            script.answer(&approved, &json!({}));
        };
        let (allowed, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(task.drive(allow), flow) }),
        )
        .await
        .expect("the approval settles");
        allowed.expect("Codex takes the approval");

        let idle_denial = json!({"threadId": TEST_THREAD, "turnId": "turn-4"});
        let allow_idle = controls.override_denial(OverrideDenialParams {
            session_id: session.task.record.session_id,
            run_id: new_run_id(),
            provider_denial: RawValue::from_string(idle_denial.to_string())
                .expect("the denial is JSON"),
        });
        let script = &mut session.scripted.script;
        let service = async {
            let approved = script.next_sent().await;
            assert_eq!(approved["method"], "thread/approveGuardianDeniedAction");
            assert_eq!(approved["params"]["threadId"], TEST_THREAD);
            script.answer(&approved, &json!({}));
        };
        let (allowed_idle, ()) = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(async { tokio::join!(session.task.drive(allow_idle), service) }),
        )
        .await
        .expect("the approval on the idle conversation answers at once, waiting for no turn");
        allowed_idle.expect("Codex records the approval on the idle conversation");
    }
}
