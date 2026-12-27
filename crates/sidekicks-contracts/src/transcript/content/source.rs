//! The source named by every page of a transcript body read.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::command::CommandOutputId;
use crate::event::version::EVENT_FIELD_MAX_LEN;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

/// A stored event or the output already published by one running command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TranscriptBodySource {
    /// The event a row renders.
    Stored {
        /// Its event id.
        row_id: FreeFormText<EVENT_FIELD_MAX_LEN>,
    },
    /// Read the same prefix across all parts, even as the command prints more.
    RunningCommand {
        /// The occurrence in the session's current running set.
        output_id: CommandOutputId,
        /// The exclusive UTF-8 byte offset of the last output frame seen.
        end_offset: SafeInt<0>,
    },
}
