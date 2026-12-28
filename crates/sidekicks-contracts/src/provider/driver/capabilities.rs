//! What a driver offers a client: its models and modes, the legs it may withhold, and the
//! execution posture a run starts under. The `provider.model.list` and `provider.mode.list` replies
//! that carry them are in the driver's methods.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use crate::provider::driver::methods::{PROVIDER_WIRE_HANDLE_MAX_LEN, PROVIDER_WIRE_TOKEN_MAX_LEN};
use crate::provider::driver::output_speed::ProviderOutputSpeedLevel;
use crate::session::controls::methods::PermissionLevel;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::FreeFormText;

/// One selectable model of one provider, normalized at the driver's boundary. A model's default
/// row and its larger-window row share the model's id, so a row is found by its id and its
/// `largerWindow` together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderModel {
    /// The model's id.
    pub id: FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>,
    /// The model's name.
    pub name: FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>,
    /// What the model can do, in the provider's words.
    pub capabilities: Vec<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    /// The provider's caution on the full-access row for this model.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub yolo_note: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    /// A model change requests automatic review when present. These are the provider's
    /// warning words for a confirmed move. Only the service can apply the default.
    #[serde(skip)]
    pub review_on_selection: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
    /// The readable effort levels the installed build offers. Absent when none can be shown.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>")]
    pub effort_levels: Option<Vec<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>>,
    /// Only a fresh driver read decides whether missing levels can retire a previous choice.
    /// This evidence stays with the service when it sends the picker its readable levels.
    #[serde(skip)]
    pub effort_levels_incomplete: bool,
    /// A session effort command and its return choice, including when already active
    /// on a model that no longer offers the command.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderEffortToggle")]
    pub effort_toggle: Option<ProviderEffortToggle>,
    /// Named levels this model offers on the selected account, including the standard reset.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<ProviderOutputSpeedLevel>")]
    pub output_speed_levels: Option<Vec<ProviderOutputSpeedLevel>>,
    /// A speed ID the driver accepts as a typed shortcut. Omit it from picker suggestions.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
    pub unlisted_output_speed: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
    /// Whether this row is the model's larger window, offered beside its default row.
    pub larger_window: bool,
    /// Whether the provider's own catalog marks this model as the one a new session starts on, a
    /// mark apart from the window; at most one row of a catalog is marked.
    pub is_default: bool,
    /// The window in tokens as the provider reports it; absent until a reading arrives.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SafeInt<1>")]
    pub context_window: Option<SafeInt<1>>,
}

impl ProviderModel {
    /// The name the provider accepts for this row. Its picker id can be a display alias.
    pub fn native_id(&self) -> &FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN> {
        self.effort_toggle
            .as_ref()
            .map_or(&self.id, |toggle| &toggle.model)
    }
}

/// A provider's session-only effort toggle. Both directions use the normal effort operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderEffortToggle {
    /// The provider's model name for this operation. A picker id may be an alias.
    pub model: FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>,
    /// The effort to select when turning the command on.
    pub level: FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>,
    /// Whether the model can be offered when enabling the command.
    pub can_enable: bool,
    /// When this model is current, the command requires confirmed recovery of ordinary usage.
    pub requires_ordinary_usage: bool,
    /// Restore the previous effort for this mode if still listed. Otherwise use this
    /// provider fallback. Keep the current selection when neither is available.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>")]
    pub fallback: Option<FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>>,
}

/// Prefer the model's native slug, then a picker id, within the selected window.
pub fn find_provider_model_row<'rows>(
    rows: &'rows [ProviderModel],
    model_id: &str,
    larger_window: bool,
) -> Option<&'rows ProviderModel> {
    let mut matching = rows.iter().filter(|row| row.larger_window == larger_window);
    matching
        .clone()
        .find(|row| {
            row.effort_toggle
                .as_ref()
                .is_some_and(|toggle| toggle.model.as_str() == model_id)
        })
        .or_else(|| matching.find(|row| row.id.as_str() == model_id))
}

/// One provider mode, including a temporarily unavailable choice and the provider's reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderMode {
    /// The mode's id.
    pub id: FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>,
    /// The mode's name.
    pub name: FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>,
    /// The provider's refusal when the level is visible but cannot currently be selected.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>")]
    pub unavailable_reason: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

/// A part of the product a provider serves from its own service and its driver may withhold. A
/// call to a withheld one is refused `provider.capability.unsupported` naming it as `leg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum ProviderLeg {
    /// Sending work to the provider's own cloud.
    CloudTasks,
    /// Turning a recording into a message's words.
    Dictation,
    /// A spoken call with the agent.
    VoiceCall,
}

/// The name of the credential deny list handed to the provider, a reference so the list itself is
/// never embedded.
pub type CredentialPolicyRef = FreeFormText<PROVIDER_WIRE_HANDLE_MAX_LEN>;

/// Declares the execution posture: each permission level's arm repeats the credential policy, then
/// adds its writable roots.
macro_rules! execution_posture {
    (
        $(#[doc = $doc:literal])+
        pub enum $name:ident {
            $($(#[doc = $arm_doc:literal])+ $arm:ident { $($extra:tt)* },)+
        }
    ) => {
        $(#[doc = $doc])+
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(
            tag = "mode",
            rename_all = "camelCase",
            rename_all_fields = "camelCase",
            deny_unknown_fields
        )]
        pub enum $name {$(
            $(#[doc = $arm_doc])+
            $arm {
                /// The credential deny list handed to the provider on every level.
                credential_policy_ref: CredentialPolicyRef,
                $($extra)*
            },
        )+}
    };
}

execution_posture! {
    /// How a run may touch the machine, tagged on `mode`, the permission level: `readonly` and
    /// `yolo` carry no writable roots, so only `ask`, `reviewed` and `sandboxed` name the folders a
    /// run may write.
    pub enum ExecutionPosture {
        /// Reads only.
        Readonly {
            /// Always empty.
            writable_roots: BoundedVec<FilesystemPath, 0, 0>,
        },
        /// Asks before every change.
        Ask {
            /// The folders a run may write.
            writable_roots: Vec<FilesystemPath>,
        },
        /// Asks before a reviewed change.
        Reviewed {
            /// The folders a run may write.
            writable_roots: Vec<FilesystemPath>,
        },
        /// Runs inside the sandbox without asking.
        Sandboxed {
            /// The folders a run may write.
            writable_roots: Vec<FilesystemPath>,
        },
        /// Runs without asking.
        Yolo {
            /// Always empty.
            writable_roots: BoundedVec<FilesystemPath, 0, 0>,
        },
    }
}

impl ExecutionPosture {
    /// The credential deny list handed to the provider, the same member on every level.
    pub fn credential_policy_ref(&self) -> &CredentialPolicyRef {
        match self {
            Self::Readonly {
                credential_policy_ref,
                ..
            }
            | Self::Ask {
                credential_policy_ref,
                ..
            }
            | Self::Reviewed {
                credential_policy_ref,
                ..
            }
            | Self::Sandboxed {
                credential_policy_ref,
                ..
            }
            | Self::Yolo {
                credential_policy_ref,
                ..
            } => credential_policy_ref,
        }
    }

    /// The permission level the posture runs at, its `mode`.
    pub fn permission_level(&self) -> PermissionLevel {
        match self {
            Self::Readonly { .. } => PermissionLevel::Readonly,
            Self::Ask { .. } => PermissionLevel::Ask,
            Self::Reviewed { .. } => PermissionLevel::Reviewed,
            Self::Sandboxed { .. } => PermissionLevel::Sandboxed,
            Self::Yolo { .. } => PermissionLevel::Yolo,
        }
    }

    /// The folders a run may write: empty on `readonly` and `yolo`.
    pub fn writable_roots(&self) -> &[FilesystemPath] {
        match self {
            Self::Readonly { writable_roots, .. } | Self::Yolo { writable_roots, .. } => {
                writable_roots.as_slice()
            }
            Self::Ask { writable_roots, .. }
            | Self::Reviewed { writable_roots, .. }
            | Self::Sandboxed { writable_roots, .. } => writable_roots,
        }
    }
}

/// The TypeScript module of what a driver offers.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/driver/capabilities",
    doc: "What a driver offers a client: its models and modes, the legs it may withhold, and the \
          execution posture a run starts under.",
    definitions: &[
        Definition::read::<ProviderModel>(),
        Definition::read::<ProviderEffortToggle>(),
        Definition::read::<ProviderMode>(),
        Definition::read::<ProviderLeg>(),
        Definition::read::<ExecutionPosture>(),
    ],
    constants: &[],
    method_tables: &[],
};

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::{ProviderModel, find_provider_model_row};

    /// The case table: one catalog and the choices made against it.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct CaseTable {
        rows: Vec<ProviderModel>,
        cases: Vec<Case>,
    }

    /// One choice and the row it must find, by index, or none.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Case {
        name: String,
        model_id: String,
        larger_window: bool,
        expected_index: Option<usize>,
    }

    #[test]
    fn finds_the_row_by_model_id_and_window() {
        let table: CaseTable = serde_json::from_str(include_str!(
            "../../../tests/fixtures/provider-model-row.json"
        ))
        .expect("the case table parses");
        for case in &table.cases {
            let found = find_provider_model_row(&table.rows, &case.model_id, case.larger_window)
                .map(|row| {
                    table
                        .rows
                        .iter()
                        .position(|candidate| std::ptr::eq(candidate, row))
                        .expect("the found row is one of the rows")
                });
            assert_eq!(found, case.expected_index, "{}", case.name);
        }
    }
}
