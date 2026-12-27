//! `session_update`: renames, archives, pins, tags and links one session, several changes in one
//! call.

use std::fmt;

pub use sidekicks_contracts::session::peer::organize::SessionUpdateArguments;

use crate::tools::gate::CallbackToolGate;
use crate::tools::session::ToolDescription;

/// How `session_update` is gated: it acts, so the calling run's level decides it.
pub const GATE: CallbackToolGate = CallbackToolGate::Level;

/// What a model reads about `session_update`.
pub const DESCRIPTION: ToolDescription = ToolDescription {
    name: "session_update",
    summary: "Rename, archive, unarchive, pin or unpin a session; add or remove tags; link it to \
              a related session.",
    body: "{\"session\": \"tax-fix\", \"archived\": true}\n{\"session\": \"this\", \"add_tags\": \
           [\"billing/stripe\"], \"link\": \"stripe-webhook\"}\n\n\"this\" means the session you \
           are in. Name at least one change. Both ends of a link must be on the same computer.",
};

/// One change `session_update` made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionChange {
    /// Renamed.
    Renamed {
        /// The new name.
        to: String,
    },
    /// Archived.
    Archived,
    /// Taken out of the archive.
    Unarchived,
    /// Pinned.
    Pinned,
    /// Unpinned.
    Unpinned,
    /// Tags added.
    Tagged(Vec<String>),
    /// Tags removed.
    Untagged(Vec<String>),
    /// Marked as related to a session.
    Linked {
        /// The related session's name.
        session: String,
    },
    /// No longer marked as related to a session.
    Unlinked {
        /// The session's name.
        session: String,
    },
}

/// What `session_update` did to one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionUpdateResult {
    /// The session's name after the update.
    pub name: String,
    /// The session's id.
    pub id: String,
    /// The changes made, in the order made.
    pub changes: Vec<SessionChange>,
}

impl fmt::Display for SessionChange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Renamed { to } => write!(formatter, "renamed to {to}"),
            Self::Archived => formatter.write_str("archived"),
            Self::Unarchived => formatter.write_str("unarchived"),
            Self::Pinned => formatter.write_str("pinned"),
            Self::Unpinned => formatter.write_str("unpinned"),
            Self::Tagged(tags) => write!(formatter, "tagged {}", tags.join(", ")),
            Self::Untagged(tags) => write!(formatter, "untagged {}", tags.join(", ")),
            Self::Linked { session } => write!(formatter, "linked to {session}"),
            Self::Unlinked { session } => write!(formatter, "unlinked from {session}"),
        }
    }
}

impl fmt::Display for SessionUpdateResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let changes: Vec<String> = self.changes.iter().map(ToString::to_string).collect();
        write!(
            formatter,
            "Updated {} · {}: {}.",
            self.name,
            self.id,
            changes.join(", ")
        )
    }
}
