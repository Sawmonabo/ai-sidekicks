//! `session_group`: puts sessions in a named group of their project, takes them out, renames a
//! group or ungroups it.

use std::fmt;

pub use sidekicks_contracts::session::peer::organize::SessionGroupArguments;

use crate::tools::gate::CallbackToolGate;
use crate::tools::session::ToolDescription;

/// How `session_group` is gated: it acts, so the calling run's level decides it.
pub const GATE: CallbackToolGate = CallbackToolGate::Level;

/// What a model reads about `session_group`.
pub const DESCRIPTION: ToolDescription = ToolDescription {
    name: "session_group",
    summary: "Put sessions in a named group of their project, take them out, rename a group or \
              ungroup it. A session sits in one group at a time; the group is created when you \
              first add to it.",
    body: "{\"group\": \"auth work\", \"add\": [\"login refactor\", \"token rotation\", \
           \"this\"]}\n{\"group\": \"auth work\", \"rename_to\": \"auth\"}\n\nUngrouping \
           archives nothing. Its sessions go back loose. Name at least one of add, remove, \
           rename_to or delete. To choose a project without moving a session, use \
           project_session.",
};

/// What `session_group` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionGroupResult {
    /// Sessions put in the group.
    Added {
        /// The group's name.
        group: String,
        /// How many sessions moved in.
        count: usize,
    },
    /// Sessions taken out of the group.
    Removed {
        /// The group's name.
        group: String,
        /// How many sessions came out.
        count: usize,
    },
    /// The group renamed.
    Renamed {
        /// Its old name.
        from: String,
        /// Its new name.
        to: String,
    },
    /// The group ungrouped, its sessions back loose.
    Ungrouped {
        /// The group's name.
        group: String,
        /// How many sessions went back loose.
        count: usize,
    },
}

impl fmt::Display for SessionGroupResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added { group, count } => {
                write!(formatter, "{group} · {} added.", sessions(*count))
            }
            Self::Removed { group, count } => {
                write!(formatter, "{group} · {} removed.", sessions(*count))
            }
            Self::Renamed { from, to } => write!(formatter, "{from} · renamed to {to}."),
            Self::Ungrouped { group, count } => {
                write!(formatter, "{group} · {} ungrouped.", sessions(*count))
            }
        }
    }
}
/// `count` sessions, in words.
fn sessions(count: usize) -> String {
    if count == 1 {
        "1 session".to_owned()
    } else {
        format!("{count} sessions")
    }
}
