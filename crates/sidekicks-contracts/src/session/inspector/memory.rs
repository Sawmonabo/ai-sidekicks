//! Memory store paths, requested Auto memory settings and the provider's current answer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::free_form_string::FilesystemPath;
use crate::session::id::SessionId;
use crate::wire::Never;
use crate::wire::text::ComposedText;

/// Whether a memory path is a file or a folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionMemoryEntryKind {
    /// A file.
    File,
    /// A folder.
    Folder,
}

/// One memory path reported by the provider or actively granted to this project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionMemoryEntry {
    /// The path.
    pub path: FilesystemPath,
    /// Whether it is a file or a folder.
    pub kind: SessionMemoryEntryKind,
    /// This folder holds app notes for this project across accounts in this installation.
    #[serde(default, skip_serializing_if = "<&bool as std::ops::Not>::not")]
    pub shared_project: bool,
}

/// The provider's own answer behind the `Auto memory` switch: `read` with whether it is on,
/// whether the provider lets it change and the provider's words for its state;
/// `listedAtNextStart` for a session whose provider has answered nothing since the daemon started;
/// `unread` where the provider's answer could not be read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionAutoMemoryReading {
    /// The provider's answer.
    Read {
        /// Whether it is on.
        enabled: bool,
        /// Whether the provider takes a change of it.
        can_change: bool,
        /// The provider's words for its state, where it gives any.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ComposedText")]
        status: Option<ComposedText>,
    },
    /// No answer yet: the provider answers at the session's next start, as the response's
    /// `listedAtNextStart` says of its rows.
    ListedAtNextStart {
        /// Never present: no answer carries it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        enabled: Option<Never>,
        /// Never present: no answer carries it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        can_change: Option<Never>,
        /// Never present: no answer carries it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        status: Option<Never>,
    },
    /// The provider's answer could not be had or read.
    Unread {
        /// Never present: no answer carries it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        enabled: Option<Never>,
        /// Never present: no answer carries it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        can_change: Option<Never>,
        /// Never present: no answer carries it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "Never")]
        status: Option<Never>,
    },
}

/// The `Auto memory` switch: the provider's answer, with the value it takes from the session's
/// next turn while a change waits for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionAutoMemory {
    /// The provider's answer.
    pub reading: SessionAutoMemoryReading,
    /// The saved session choice or shared app default, even when it cannot apply.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub requested: Option<bool>,
    /// The value it takes from the session's next turn, while a change waits for it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub enabled_at_next_turn: Option<bool>,
}

/// Whether the store is shared across the provider's accounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionMemoryHomeScope {
    /// The store belongs to the session's account alone.
    Account,
    /// The store is shared across the provider's accounts.
    SharedAcrossAccounts,
}

/// The inspector's `Memory` section: the home the session's conversation runs in, whether its
/// store is shared across accounts, the `Auto memory` switch and the memory paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionMemoryReadResponse {
    /// The session.
    pub session_id: SessionId,
    /// The home the session's conversation runs in, whose store holds the memory.
    pub home: FilesystemPath,
    /// Whether that store is shared across the provider's accounts.
    pub home_scope: SessionMemoryHomeScope,
    /// The `Auto memory` switch.
    pub auto_memory: SessionAutoMemory,
    /// The memory paths.
    pub entries: Vec<SessionMemoryEntry>,
    /// True for a session with no conversation running since the daemon started, whose provider
    /// has reported no rows yet.
    pub listed_at_next_start: bool,
}

/// Turns the session's `Auto memory` switch on or off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAutoMemoryUpdateRequest {
    /// The session.
    pub session_id: SessionId,
    /// Whether it is on.
    pub enabled: bool,
}

/// When the saved Auto memory choice takes effect, or why it could not be applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "camelCase", deny_unknown_fields)]
pub enum SessionAutoMemoryAppliesAt {
    /// The provider took the change immediately.
    Now {},
    /// The next turn will use the new choice.
    NextTurn {},
    /// The preference is saved, but the provider could not apply it.
    Unavailable {
        /// The restriction to explain at the control that requested the change.
        reason: ComposedText,
    },
}

/// The saved choice and the provider's answer to this press.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionAutoMemoryUpdateResponse {
    /// The session.
    pub session_id: SessionId,
    /// Whether the session requested Auto memory. Read the inspector for effective state.
    pub enabled: bool,
    /// When the change takes effect.
    pub applies_at: SessionAutoMemoryAppliesAt,
}

/// The stage at which a change could no longer be confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum SessionAutoMemoryFailure {
    /// The choice was not saved and the previous mode could not be verified.
    MemoryRestoreUnconfirmed,
    /// The choice was saved but its handoff to the live session failed.
    MemoryHandoffFailed,
}
