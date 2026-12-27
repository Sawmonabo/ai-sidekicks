//! The same organization arguments are read twice. A tool names sessions, then
//! its authenticated peer accepts only resolved targets in its own directory.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::PeerTarget;
use super::discovery::require_one_of;
use super::read::{SessionReference, text_field, text_limits};
use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::tag::TagList;
use crate::wire::text::FreeFormText;

/// A change to one session on the receiving computer.
pub type SessionPeerUpdateRequest = SessionUpdateArguments<PeerTarget>;

/// Group actions in one project on the receiving computer.
pub type SessionPeerGroupRequest = SessionGroupArguments<PeerTarget>;

/// The members of which an update names at least one.
const CHANGES: &[&str] = &[
    "name",
    "archived",
    "pinned",
    "add_tags",
    "remove_tags",
    "link",
    "unlink",
];

/// `session_update`'s arguments: the session and at least one change to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|arguments: &Self, (): &()| arguments.names_a_change()))]
#[schemars(transform = require_a_change)]
#[schemars(rename = "SessionPeerUpdateRequest")]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct SessionUpdateArguments<T = SessionReference> {
    /// The session to change.
    #[schemars(description = text_field(
        "A session name or id, or \"this\".",
        SESSION_NAME_MAX_LEN,
    ))]
    pub session: T,
    /// The session's new name.
    #[schemars(description = text_field("The new name.", SESSION_NAME_MAX_LEN))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub name: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Whether the session is archived.
    #[schemars(description = "true or false.")]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub archived: Option<bool>,
    /// Whether the session is pinned.
    #[schemars(description = "true or false.")]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub pinned: Option<bool>,
    /// Tags to add.
    #[schemars(description = tags_words())]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TagList")]
    #[garde(dive)]
    pub add_tags: Option<TagList>,
    /// Tags to remove.
    #[schemars(description = tags_words())]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "TagList")]
    #[garde(dive)]
    pub remove_tags: Option<TagList>,
    /// A session to mark as related.
    #[schemars(description = text_field(
        "A session name or id to mark as related, or to unmark.",
        SESSION_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "T")]
    pub link: Option<T>,
    /// A related session to unmark.
    #[schemars(description = text_field(
        "A session name or id to mark as related, or to unmark.",
        SESSION_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "T")]
    pub unlink: Option<T>,
}

impl<T> SessionUpdateArguments<T> {
    /// Resolve the session and both link ends before any change.
    pub fn resolve<U, E>(
        self,
        mut resolve: impl FnMut(T) -> Result<U, E>,
    ) -> Result<SessionUpdateArguments<U>, E> {
        Ok(SessionUpdateArguments {
            session: resolve(self.session)?,
            link: self.link.map(&mut resolve).transpose()?,
            unlink: self.unlink.map(resolve).transpose()?,
            name: self.name,
            archived: self.archived,
            pinned: self.pinned,
            add_tags: self.add_tags,
            remove_tags: self.remove_tags,
        })
    }

    /// Refuses an update that names no change.
    fn names_a_change(&self) -> garde::Result {
        let names_a_change = self.name.is_some()
            || self.archived.is_some()
            || self.pinned.is_some()
            || self.add_tags.is_some()
            || self.remove_tags.is_some()
            || self.link.is_some()
            || self.unlink.is_some();
        if names_a_change {
            Ok(())
        } else {
            Err(garde::Error::new("an update names at least one change"))
        }
    }
}

/// The words a model reads about a list of tags.
fn tags_words() -> String {
    format!(
        "Tags, lowercase, no spaces; \"/\" nests them (\"billing/stripe\"). Each at most \
         {SESSION_NAME_MAX_LEN} characters."
    )
}

/// States in the schema that an update names at least one change.
fn require_a_change(schema: &mut schemars::Schema) {
    require_one_of(schema, CHANGES);
}

/// The members of which a call names at least one, besides `delete`.
const ACTIONS: &[&str] = &["add", "remove", "rename_to"];

/// `session_group`'s arguments: a group and one thing to do to it. `delete: true` ungroups the
/// group and cannot be combined with another action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|arguments: &Self, (): &()| arguments.names_one_action()))]
#[schemars(transform = require_one_action)]
#[schemars(rename = "SessionPeerGroupRequest")]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct SessionGroupArguments<T = SessionReference> {
    /// The group.
    #[schemars(description = text_field("The group's name in the project.", SESSION_NAME_MAX_LEN))]
    pub group: FreeFormText<SESSION_NAME_MAX_LEN>,
    /// A project selector. Selecting a session here never changes its membership.
    #[schemars(description = text_field(
        "A session name or id to select its project without moving it, or \"this\".",
        SESSION_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "T")]
    pub project_session: Option<T>,
    /// Sessions to put in the group.
    #[schemars(description = sessions_words())]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<T>")]
    pub add: Option<Vec<T>>,
    /// Sessions to take out of the group.
    #[schemars(description = sessions_words())]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Vec<T>")]
    pub remove: Option<Vec<T>>,
    /// The group's new name.
    #[schemars(description = text_field("The new name.", SESSION_NAME_MAX_LEN))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub rename_to: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Whether to ungroup every session in the group.
    #[schemars(description = "true ungroups all its sessions. Use alone or with project_session.")]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "bool")]
    pub delete: Option<bool>,
}

impl<T> SessionGroupArguments<T> {
    /// Resolve the optional project selector and every member, preserving the order of adds.
    pub fn resolve<U, E>(
        self,
        mut resolve: impl FnMut(T) -> Result<U, E>,
    ) -> Result<SessionGroupArguments<U>, E> {
        Ok(SessionGroupArguments {
            project_session: self.project_session.map(&mut resolve).transpose()?,
            add: self
                .add
                .map(|list| list.into_iter().map(&mut resolve).collect::<Result<_, E>>())
                .transpose()?,
            remove: self
                .remove
                .map(|list| list.into_iter().map(resolve).collect::<Result<_, E>>())
                .transpose()?,
            group: self.group,
            rename_to: self.rename_to,
            delete: self.delete,
        })
    }

    /// Refuses a call that names no action, and `delete: true` beside another.
    fn names_one_action(&self) -> garde::Result {
        let names_another = self.add.is_some() || self.remove.is_some() || self.rename_to.is_some();
        let deletes = self.delete == Some(true);
        match (deletes, names_another) {
            (true, true) => Err(garde::Error::new(
                "delete: true cannot be combined with another action",
            )),
            (false, false) => Err(garde::Error::new(
                "name add, remove, rename_to or delete: true",
            )),
            (true, false) | (false, true) => Ok(()),
        }
    }
}

/// The words a model reads about a list of sessions.
fn sessions_words() -> String {
    format!(
        "Session names or ids; \"this\" means the session you are in. Each {}",
        text_limits(SESSION_NAME_MAX_LEN)
    )
}

/// A call needs an action. Deletion excludes other actions but allows a project selector.
fn require_one_action(schema: &mut schemars::Schema) {
    require_one_of(schema, ACTIONS);
    let deletes = json!({
        "type": "object",
        "required": ["delete"],
        "properties": { "delete": { "const": true } },
    });
    if let Some(serde_json::Value::Array(arms)) = schema.get_mut("anyOf") {
        arms.push(deletes.clone());
    }
    let others: Vec<serde_json::Value> = ACTIONS
        .iter()
        .map(|action| json!({ "type": "object", "required": [action] }))
        .collect();
    schema.insert("if".into(), deletes);
    schema.insert("then".into(), json!({ "not": { "anyOf": others } }));
}
