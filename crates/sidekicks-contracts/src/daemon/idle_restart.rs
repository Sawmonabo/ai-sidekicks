//! The local updater waits for work before asking the service to end as a restart.
//! A closed frame is the point beyond which closing the subscription cannot cancel it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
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

/// The desktop saves windows between two observations of the same service.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum DaemonIdleRestartMode {
    /// Wait for idle without closing admission.
    Prepare,
    /// Close only if still idle. Return current work instead of waiting with windows frozen.
    IfIdle,
}

/// An omitted mode waits and closes in one operation, for callers without windows to save.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct DaemonIdleRestartRequest {
    /// Which part of the desktop handoff to perform.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "DaemonIdleRestartMode")]
    pub mode: Option<DaemonIdleRestartMode>,
}

/// Work and the outcome of the requested idle check.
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
    /// The preparation wait ended. Admission stays open for saving.
    Ready {},
    /// Admission closed. Wait for the identified process to exit before installing.
    Closed {},
}

methods! {
    /// The update's cancellable request to end the service on reaching idle.
    pub const DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS = [
        /// Follow current work and prepare or commit a restart at idle.
        DaemonIdleRestartSubscribe = subscription "daemon.idleRestart.subscribe" {
            mutating: true,
            params: DaemonIdleRestartRequest,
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
        Definition::read::<DaemonIdleRestartMode>(),
        Definition::read::<DaemonIdleRestartRequest>(),
        Definition::read::<DaemonIdleRestartNotification>(),
    ],
    constants: &[],
    method_tables: &[&DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS],
};
