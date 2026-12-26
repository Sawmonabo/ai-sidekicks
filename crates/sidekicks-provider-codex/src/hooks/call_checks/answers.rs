//! A pre-tool hook can rewrite its own command or patch, unlike a server approval request.

use std::sync::Arc;

use serde_json::Value;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::permission_ask::{
    DECLINED_REFUSAL, ProviderAskAction, ProviderPermissionAnswer,
};

use super::{CodexCallChecks, CodexHookAnswer, CodexHookCallRun, CodexHookInput, patch_file_name};
use crate::session::errors::{CodexError, answer_delivery_failure};

/// The exact conversation, turn and input held until this hook is answered.
pub(super) struct HookTarget {
    pub(super) run: CodexHookCallRun,
    thread: String,
    turn: String,
    editable: Option<Editable>,
}

enum Editable {
    Command,
    Patch(String),
}

impl HookTarget {
    pub(super) fn new(
        input: &CodexHookInput,
        run: CodexHookCallRun,
        action: &ProviderAskAction,
        tool_input: &Value,
    ) -> Self {
        let editable = match action {
            ProviderAskAction::Command { .. } => Some(Editable::Command),
            ProviderAskAction::FileChange { paths } if paths.len() == 1 => tool_input
                .get("command")
                .and_then(Value::as_str)
                .map(|patch| Editable::Patch(patch.to_owned())),
            _ => None,
        };
        Self {
            run,
            thread: input.thread_id.clone(),
            turn: input
                .turn_id
                .clone()
                .expect("only an attributed turn holds a hook"),
            editable,
        }
    }
}

impl CodexCallChecks {
    /// Deliver only to this live admission. An unrelated request goes to the server request
    /// handler. A closed receiver or a replacement refusal must never report a successful edit.
    pub(crate) async fn settle(
        &self,
        run_id: RunId,
        request_id: &str,
        answer: &ProviderPermissionAnswer,
    ) -> Result<bool, DriverError> {
        let Some(target) = self
            .lock()
            .get(request_id)
            .map(|held| Arc::clone(&held.target))
        else {
            return Ok(false);
        };
        let withdrawn = || CodexError::Transport {
            detail: "This run no longer holds the Codex hook.".to_owned(),
            cause: None,
        };
        if run_id != target.run.run_id {
            return Err(withdrawn().into());
        }
        let outcome = match answer {
            ProviderPermissionAnswer::Refuse { reason, .. } => Ok(CodexHookAnswer::Deny {
                reason: reason
                    .clone()
                    .unwrap_or_else(|| DECLINED_REFUSAL.to_owned()),
            }),
            ProviderPermissionAnswer::Allow { correction, .. } => {
                let update = match correction {
                    None => Ok(CodexHookAnswer::Pass),
                    Some(edit) => self.correct(&target, &edit.edited_action).await,
                };
                let runs = &self.dependencies.runs;
                if runs.find_call_run(target.run.session_id, &target.thread, &target.turn)
                    != Some(target.run)
                {
                    Err("The original Codex turn is no longer available.".to_owned())
                } else if let Some(reason) = runs.read_limit_refusal(&target.run) {
                    Err(reason)
                } else {
                    update
                }
            }
        };
        let held = self.lock().remove(request_id).ok_or_else(withdrawn)?;
        let (reply, failure) = match outcome {
            Ok(reply) => (reply, None),
            Err(reason) => (
                CodexHookAnswer::Deny {
                    reason: reason.clone(),
                },
                Some(reason),
            ),
        };
        held.answer.send(reply).map_err(|_| withdrawn())?;
        if let Some(reason) = failure {
            return Err(answer_delivery_failure(
                "The Codex hook refused the action instead of applying the approval.",
                CodexError::Transport {
                    detail: reason,
                    cause: None,
                },
            ));
        }
        Ok(true)
    }

    async fn correct(&self, target: &HookTarget, edit: &str) -> Result<CodexHookAnswer, String> {
        let command = match &target.editable {
            Some(Editable::Command) => {
                if let Some(reason) = self
                    .refuse_shell_command(edit.to_owned(), self.tools_for(Some(&target.run)))
                    .await
                {
                    return Err(reason);
                }
                Some(edit.to_owned())
            }
            Some(Editable::Patch(patch)) => corrected_patch(patch, edit),
            None => None,
        };
        command
            .map(|command| CodexHookAnswer::Rewrite { command })
            .ok_or_else(|| "The approved edit could not be applied to this call.".to_owned())
    }
}

// Use the same header that supplied the card. Change exactly its path, never a matching
// occurrence in a hunk. Line breaks could add another change to this approval.
fn corrected_patch(patch: &str, edit: &str) -> Option<String> {
    if edit.trim() != edit || edit.is_empty() || edit.contains(['\r', '\n']) {
        return None;
    }
    let mut offset = 0;
    let mut destination = None;
    for line in patch.split_inclusive('\n') {
        if let Some(name) = patch_file_name(line) {
            if name.is_empty() || destination.is_some() {
                return None;
            }
            let end = offset + line.trim_end().len();
            destination = Some(end - name.len()..end);
        }
        offset += line.len();
    }
    let mut corrected = patch.to_owned();
    corrected.replace_range(destination?, edit);
    Some(corrected)
}
