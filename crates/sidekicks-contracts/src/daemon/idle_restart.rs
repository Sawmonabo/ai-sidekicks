//! The local updater waits for work before asking the service to end as a restart.
//! The last frame is the point beyond which closing the subscription cannot cancel it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::SessionId;
use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;
use crate::workflow::definition::document::WorkflowName;
use crate::workflow::run::id::WorkflowRunId;

/// The work line links the first three titles and counts the rest.
pub const WORK_TITLE_LIMIT: usize = 3;

/// A destination where a person can finish the work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum DaemonWorkTitle {
    /// One session, even when several agents are working in it.
    Session {
        /// The session to open.
        session_id: SessionId,
        /// Its current name.
        title: FreeFormText<SESSION_NAME_MAX_LEN>,
    },
    /// One workflow run.
    Workflow {
        /// The run to open.
        workflow_run_id: WorkflowRunId,
        /// Its workflow's name.
        title: WorkflowName,
    },
}

/// Running work that holds an update. Queued work and idle prompts survive a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonWorkInFlight {
    /// Running sessions and workflow runs, in display order.
    pub titles: BoundedVec<DaemonWorkTitle, 0, WORK_TITLE_LIMIT>,
    /// Further sessions and workflow runs.
    pub more_count: SafeInt<0>,
    /// Working conversations a person typed in a provider's shared terminal service.
    pub terminal_provider_session_count: SafeInt<0>,
    /// Shells in use, including those with input or an unknown prompt.
    pub terminal_count: SafeInt<0>,
}

/// The latest work, then one final confirmation that admission has closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum DaemonIdleRestartNotification {
    /// Work may still start and the wait can still be canceled.
    Waiting {
        /// Work the service cannot carry through a restart.
        waiting_on: DaemonWorkInFlight,
    },
    /// Admission closed. Wait for the identified process to exit before installing.
    Closed {},
}

methods! {
    /// The update's cancellable request to end the service on reaching idle.
    pub const DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS = [
        /// Follows the work in flight and ends the service as a restart when none remains.
        DaemonIdleRestartSubscribe = subscription "daemon.idleRestart.subscribe" {
            mutating: true,
            params: EmptyPayload,
            result: SubscribeAcknowledgmentResponse,
            emission: DaemonIdleRestartNotification,
            refusals: [],
        },
    ];
}

/// The topic's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "daemon/idle-restart",
    doc: "Work that holds an update, and the service's admission closing at idle.",
    definitions: &[
        Definition::read::<DaemonWorkTitle>(),
        Definition::read::<DaemonWorkInFlight>(),
        Definition::read::<DaemonIdleRestartNotification>(),
    ],
    constants: &[],
    method_tables: &[&DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS],
};
