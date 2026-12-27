//! A session's one-line summary as seen locally and across an authenticated channel.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// What a listed session is doing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SessionListState {
    /// Running a turn.
    Working {
        /// What the turn is doing, in a few words.
        doing: String,
    },
    /// Between turns.
    Idle,
    /// Stopped on a question or an approval for the person.
    WaitingOnPerson {
        /// What it is asking.
        what: String,
    },
    /// A session typed in a terminal whose provider's service has been away past its reconnect
    /// window.
    NotReachable,
    /// A session typed in a terminal whose provider reports a status word the daemon does not
    /// read, as the provider wrote it, or none at all.
    Reported {
        /// The provider's word; `None` where it gave none.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "String")]
        status: Option<String>,
    },
}

impl fmt::Display for SessionListState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Working { doing } => write!(formatter, "working: {doing}"),
            Self::Idle => formatter.write_str("idle"),
            Self::WaitingOnPerson { what } => write!(formatter, "needs the person: {what}"),
            Self::NotReachable => formatter.write_str("not reachable"),
            Self::Reported {
                status: Some(status),
            } => write!(formatter, "status: {status}"),
            Self::Reported { status: None } => formatter.write_str("status not reported"),
        }
    }
}

/// One session as `session_list` prints it; `session_search` prints its hits the same way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionListLine {
    /// The session's name.
    pub name: String,
    /// The session's id.
    pub id: String,
    /// The provider's name as the person reads it.
    pub provider: String,
    /// The model's name as the person reads it; `None` where the provider does not say.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub model: Option<String>,
    /// The session's project; `None` for a chat and for a session typed in a terminal whose
    /// provider names no folder.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub project: Option<String>,
    /// The computer the session runs on.
    pub computer: String,
    /// What the session is doing.
    pub state: SessionListState,
    /// The session's last message, where it has one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub last_message: Option<String>,
    /// Whether this is the calling session, whose line drops its state and last message.
    pub is_calling_session: bool,
}

impl fmt::Display for SessionListLine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} · {} · ", self.name, self.id)?;
        self.write_details(formatter)
    }
}

impl SessionListLine {
    /// One visible session line. The id disambiguates sessions that share a name.
    pub fn transcript_line(&self, shared: bool) -> String {
        let mut line = if shared {
            format!("@{} · {} · ", self.name, self.id)
        } else {
            format!("@{} · ", self.name)
        };
        self.write_details(&mut line).expect("writing to a string");
        line
    }

    fn write_details(&self, formatter: &mut impl fmt::Write) -> fmt::Result {
        formatter.write_str(&self.provider)?;
        if let Some(model) = &self.model {
            write!(formatter, " {model}")?;
        }
        if let Some(project) = &self.project {
            write!(formatter, " · {project}")?;
        }
        write!(formatter, " · {}", self.computer)?;
        if self.is_calling_session {
            return formatter.write_str(" · this session");
        }
        write!(formatter, " · {}", self.state)?;
        match &self.last_message {
            Some(last_message) => write!(formatter, " · last: \"{last_message}\""),
            None => Ok(()),
        }
    }
}
