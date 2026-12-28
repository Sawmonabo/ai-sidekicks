//! The editor choices a linked console reads from this machine's desktop.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::settings::MACHINE_SETTINGS_NAME_MAX_LEN;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::list::{ListKey, UniqueList};
use crate::wire::text::{BoundedText, NonEmptyText};

/// A catalog entry. The location of an installed editor stays in the desktop process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EditorEntry {
    /// The value saved in the machine's editor setting.
    pub id: BoundedText<1, MACHINE_SETTINGS_NAME_MAX_LEN>,
    /// The name shown in the picker.
    pub label: NonEmptyText,
    /// Whether this machine has the editor.
    pub installed: bool,
}

impl ListKey for EditorEntry {
    type Key = BoundedText<1, MACHINE_SETTINGS_NAME_MAX_LEN>;
    const KEY_MEMBER: Option<&'static str> = Some("id");

    fn list_key(&self) -> Self::Key {
        self.id.clone()
    }

    fn validate_item(&self, _parent: &mut dyn FnMut() -> garde::Path, _report: &mut garde::Report) {
    }
}

/// The desktop's catalog in picker order, including absent editors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MachineEditorListResponse {
    /// Each editor appears once.
    #[garde(dive)]
    pub editors: UniqueList<EditorEntry, 0, { usize::MAX }>,
}

methods! {
    /// The console asks the service, which asks its current desktop host.
    pub const MACHINE_EDITOR_METHOD_DESCRIPTORS = [
        /// Read this machine's editor choices.
        MachineEditorList = query "machine.editor.list" {
            mutating: false,
            params: EmptyPayload,
            result: MachineEditorListResponse,
            refusals: [MachineEditorListUnavailable],
        },
    ];
}

/// The TypeScript contracts for listing a machine's editors.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "machine/editor",
    doc: "The selected computer's editor choices.",
    definitions: &[
        Definition::read::<EditorEntry>(),
        Definition::read::<MachineEditorListResponse>(),
    ],
    constants: &[],
    method_tables: &[&MACHINE_EDITOR_METHOD_DESCRIPTORS],
};
