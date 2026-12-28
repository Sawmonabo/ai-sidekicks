//! A local view of a machine on the current account. The subscription owns the
//! selection. A generation identifies exactly one initialized remote link.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::id::MachineId;
use crate::account::sign_in::AccountSelection;
use crate::jsonrpc::negotiation::ConnectionInitializeResponse;
use crate::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::trust_statement::TrustStatementHash;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::SafeInt;
use crate::wire::text::NonEmptyText;

/// The verified machine to select for this view.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineConnectionSubscribeRequest {
    /// The target on the signed-in account.
    pub machine_id: MachineId,
    /// The account that supplied this device list.
    pub account: AccountSelection,
    /// The verified statement head that authorized the selection.
    pub statement_head: TrustStatementHash,
}

/// Wake a connecting destination already held by this local transport.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct MachineConnectionReconnectRequest {
    /// The selection subscription to retry.
    pub subscription_id: SubscriptionId,
}

/// The selected machine's current state.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum MachineConnectionState {
    /// Connecting or reconnecting.
    Connecting,
    /// The authenticated link completed its handshake.
    Connected {
        /// Changes on every new initialization.
        generation: SafeInt<1>,
        /// The selected machine's actual answer, including compatibility.
        initialize_response: ConnectionInitializeResponse,
    },
    /// The selection ended.
    Refused {
        /// The refusal's wire code.
        code: NonEmptyText,
    },
}

methods! {
    /// Local controls for selected machines.
    pub const MACHINE_CONNECTION_METHOD_DESCRIPTORS = [
        /// Hold this destination while the subscription is open.
        MachineConnectionSubscribe = subscription "machine.connection.subscribe" {
            mutating: false,
            params: MachineConnectionSubscribeRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: MachineConnectionState,
            refusals: [AuthCallerRefused, AccountNotSignedIn, DeviceStatementRefused, MachinePermissionDenied, MachineRemoteControlOff],
        },
        /// Retry an existing connection without changing its authority.
        MachineConnectionReconnect = mutation "machine.connection.reconnect" {
            mutating: false,
            params: MachineConnectionReconnectRequest,
            result: EmptyPayload,
            refusals: [AuthCallerRefused, MachinePermissionDenied],
        },
    ];
}

/// The TypeScript contracts for selecting and reconnecting to a machine.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "machine/connection",
    doc: "This desktop's authenticated selections.",
    definitions: &[
        Definition::read::<MachineConnectionSubscribeRequest>().checked(),
        Definition::read::<MachineConnectionReconnectRequest>(),
        Definition::read::<MachineConnectionState>().checked(),
    ],
    constants: &[],
    method_tables: &[&MACHINE_CONNECTION_METHOD_DESCRIPTORS],
};
