//! The copy of the file a Claude Code file-changing call names, kept before its pre-tool hook is
//! answered.

use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{PathRules, resolve_path_against};
use sidekicks_provider::port::edit_checkpoint::{
    EditCaller, EditCapture, EditCheckpoint, EditCheckpointRequest, WRITE_COPY_BOUND,
};
use sidekicks_provider::record_readers::filter_non_empty;

use crate::delivery::file_tool_writes::{ClaudeFileTool, ClaudeFileToolWrites, EditSlot};
use crate::hooks::callbacks::answer_claude_request;
use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::inbound::ClaudeInboundRequestId;

/// A denied or withdrawn call has no missing copy to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeEdit {
    /// The file resolved to a path the checkpoint service can capture.
    Named(ClaudeFileTool, EditCheckpointRequest),
    /// The hook identified an edit but supplied no usable path.
    Unnamed {
        /// The session whose transcript may need a missing-copy notice.
        session_id: SessionId,
        /// The file-changing tool from the hook.
        tool: ClaudeFileTool,
        /// The native call identifier, if the hook supplied one.
        tool_use_id: Option<String>,
    },
}

/// A reserved slot and its original hook.
pub(crate) struct HeldEdit {
    edit: ClaudeEdit,
    confirmation: Option<EditSlot>,
}

impl ClaudeEdit {
    /// Reserve the slot before another frame or a detached copy task can run.
    pub(crate) fn begin(self, writes: Option<&ClaudeFileToolWrites>) -> HeldEdit {
        let confirmation = match &self {
            Self::Named(tool, edit) => writes.and_then(|writes| writes.begin_edit(*tool, edit)),
            Self::Unnamed { .. } => None,
        };
        HeldEdit {
            edit: self,
            confirmation,
        }
    }
}

/// The tool-specific file resolved against the hook's own working folder.
pub(super) fn read_claude_edit(
    session_id: &SessionId,
    tool_name: &str,
    file_path: Option<&str>,
    notebook_path: Option<&str>,
    cwd: Option<&str>,
    tool_use_id: Option<&str>,
    distribution: Option<&WslPlace>,
) -> Option<ClaudeEdit> {
    let tool = ClaudeFileTool::of(tool_name)?;
    let rules = distribution.map_or(PathRules::NATIVE, |_| PathRules::Posix);
    let path = tool.select_path(file_path, notebook_path).and_then(|path| {
        if rules.names_complete_location(path) {
            return Some(path.to_owned());
        }
        let cwd = filter_non_empty(cwd).filter(|base| rules.names_complete_location(base))?;
        if rules == PathRules::NATIVE {
            resolve_path_against(cwd, path).ok()
        } else {
            Some(rules.join(cwd, path))
        }
    });
    Some(match path {
        Some(path) => ClaudeEdit::Named(
            tool,
            EditCheckpointRequest {
                session_id: *session_id,
                caller: EditCaller::Unidentified,
                distribution: distribution.cloned(),
                path: PathBuf::from(path),
                tool_call_id: tool_use_id.and_then(|id| ToolCallId::new(id.to_owned()).ok()),
            },
        ),
        None => ClaudeEdit::Unnamed {
            session_id: *session_id,
            tool,
            tool_use_id: tool_use_id.map(str::to_owned),
        },
    })
}

/// Answer only once the copy is kept. Release the receipt to its own result
/// only if the provider was told to proceed. Return whether the answer reached it.
pub(crate) async fn keep_copy_then_answer(
    edit_checkpoint: Option<&Arc<dyn EditCheckpoint>>,
    channel: &dyn ClaudeProcessChannel,
    provider_account_id: &ProviderAccountId,
    request_id: ClaudeInboundRequestId,
    mut held: HeldEdit,
) -> bool {
    let (session_id, receipt, unnamed) = match held.edit {
        ClaudeEdit::Named(_, edit) => {
            let session_id = edit.session_id;
            let receipt = match edit_checkpoint {
                Some(service) => {
                    let path = edit.path.clone();
                    match service.admit(edit).await {
                        Some(accepted) => {
                            // Wait only for results already seen. Waiting for another
                            // in-flight tool could deadlock a parallel tool group.
                            if let Some(slot) = &mut held.confirmation {
                                let prior = async {
                                    for earlier in &mut slot.earlier {
                                        earlier.changed().await.expect_err(
                                            "a recording closes its signal without sending",
                                        );
                                    }
                                };
                                if tokio::time::timeout(WRITE_COPY_BOUND, prior).await.is_err() {
                                    tracing::warn!(
                                        %session_id,
                                        "a preceding file result is still pending"
                                    );
                                }
                            }
                            (accepted.record)(EditCapture::Keep {
                                path,
                                copy_source: None,
                            })
                            .await
                        }
                        None => None,
                    }
                }
                None => None,
            };
            (session_id, receipt, None)
        }
        ClaudeEdit::Unnamed {
            session_id,
            tool,
            tool_use_id,
        } => (session_id, None, Some((tool, tool_use_id))),
    };
    if !answer_claude_request(
        channel,
        &session_id,
        provider_account_id,
        request_id,
        &ClaudeHookAnswer::Pass,
    )
    .await
    {
        return false;
    }
    if let Some((tool, tool_use_id)) = unnamed {
        tracing::warn!(
            %session_id,
            ?tool,
            tool_use_id = tool_use_id.as_deref(),
            "a file-changing call has no usable path and was allowed to run without a copy"
        );
    }
    if let Some((confirmation, receipt)) = held.confirmation.zip(receipt) {
        // The turn can have ended while the copy was being made.
        if confirmation.receipt.send(receipt).is_err() {
            tracing::debug!(%session_id, "the tool result ended before the copy was ready");
        }
    }
    true
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use sidekicks_provider::port::edit_checkpoint::{
        AdmittedEdit, EditCheckpoint, EditCheckpointRequest,
    };
    use sidekicks_std::mutex_lock::lock;
    use tokio::sync::{Notify, oneshot};

    use crate::session::scripted::channel::{ScriptedChannel, ScriptedWrite};

    /// A copy service that records each request and holds its answer until its gate opens.
    pub(crate) struct GatedEditCheckpoint {
        requests: Mutex<Vec<EditCheckpointRequest>>,
        gate: Mutex<Option<oneshot::Receiver<()>>>,
        // Wakes a wait for a request on each one recorded.
        recorded: Notify,
    }

    impl GatedEditCheckpoint {
        /// The service, and the gate that lets its copies answer when it fires or drops.
        pub(crate) fn gated() -> (Arc<Self>, oneshot::Sender<()>) {
            let (open, gate) = oneshot::channel();
            let service = Arc::new(Self {
                requests: Mutex::default(),
                gate: Mutex::new(Some(gate)),
                recorded: Notify::new(),
            });
            (service, open)
        }

        /// The requests recorded so far, in order.
        pub(crate) fn requests(&self) -> Vec<EditCheckpointRequest> {
            lock(&self.requests).clone()
        }

        /// Waits until `count` requests are recorded.
        pub(crate) async fn wait_for_requests(&self, count: usize) {
            loop {
                let recorded = self.recorded.notified();
                if lock(&self.requests).len() >= count {
                    return;
                }
                recorded.await;
            }
        }
    }

    impl EditCheckpoint for GatedEditCheckpoint {
        fn admit(&self, request: EditCheckpointRequest) -> BoxFuture<'_, Option<AdmittedEdit<'_>>> {
            lock(&self.requests).push(request);
            self.recorded.notify_waiters();
            let gate = lock(&self.gate).take();
            async move {
                if let Some(gate) = gate {
                    // A dropped sender opens the gate too.
                    gate.await.unwrap_or(());
                }
                None
            }
            .boxed()
        }
    }

    /// Whether `channel` holds an answer to `request_id`.
    pub(crate) fn is_answered(channel: &ScriptedChannel, request_id: &str) -> bool {
        channel.writes().iter().any(|write| {
            matches!(
                write,
                ScriptedWrite::Answer { request_id: answered, .. } if answered == request_id
            )
        })
    }
}
