//! A search keeps the same tool arguments on each computer. The source matches
//! hits to that computer's verified directory before rendering session lines.

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::PeerTarget;
use super::read::{PAGE_CURSOR_MAX_LEN, PageCursor, SessionReference, text_field};
use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::project::{PROJECT_NAME_MAX_LEN, ProjectName};
use crate::session::event_cursor::EventCursor;
use crate::session::links::SessionLinkKind;
use crate::session::methods::{SessionSearchCursor, SessionSearchLimit};
use crate::session::name::SESSION_NAME_MAX_LEN;
use crate::session::search::{
    SESSION_SEARCH_HIT_LINE_MAX_LEN, SESSION_SEARCH_PAGE_LIMIT_MAX, SESSION_SEARCH_QUERY_MAX_LEN,
};
use crate::tag::Tag;
use crate::wire::integer::SafeInt;
use crate::wire::list::BoundedVec;
use crate::wire::text::{BoundedText, FreeFormText};

/// The members of which a search names at least one.
const SEARCH_SUBJECTS: &[&str] = &["query", "related_to", "group", "tag"];

/// `session_search`'s arguments. A search names words, a related session, a group or a tag.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[garde(custom(|arguments: &Self, (): &()| arguments.names_a_subject()))]
#[schemars(transform = require_a_subject)]
pub struct SessionSearchArguments {
    /// Words to find.
    #[schemars(description = text_field(
        "Words to find. Omit to search by related_to, group or tag alone.",
        SESSION_SEARCH_QUERY_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_SEARCH_QUERY_MAX_LEN>")]
    pub query: Option<FreeFormText<SESSION_SEARCH_QUERY_MAX_LEN>>,
    /// A session whose related sessions to return.
    #[schemars(description = text_field(
        "A session name or id. Returns sessions related to it (started by it, copied from it, \
         messaged, asked, mentioned, or linked on purpose), each with its reason.",
        SESSION_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "SessionReference")]
    pub related_to: Option<SessionReference>,
    /// How closely a related session must be related.
    #[schemars(
        description = "With related_to: \"high\", \"medium\" or \"any\". Default \
                              \"medium\"."
    )]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Relevance")]
    pub relevance: Option<Relevance>,
    /// Only sessions in this group.
    #[schemars(description = text_field(
        "Narrow to this group, tag or project. The group's name:",
        SESSION_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "FreeFormText<SESSION_NAME_MAX_LEN>")]
    pub group: Option<FreeFormText<SESSION_NAME_MAX_LEN>>,
    /// Only sessions with this tag.
    #[schemars(description = format!(
        "Narrow to this group, tag or project. The tag: lowercase, no spaces, \"/\" nests it \
         (\"billing/stripe\"), at most {SESSION_NAME_MAX_LEN} characters."
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Tag")]
    pub tag: Option<Tag>,
    /// Only sessions in this project.
    #[schemars(description = text_field(
        "Narrow to this group, tag or project. The project's name:",
        PROJECT_NAME_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProjectName")]
    pub project: Option<ProjectName>,
    /// The next page of the same search.
    #[schemars(description = text_field(
        "The next_cursor from the previous page of the same search. Keep the other fields \
         unchanged.",
        PAGE_CURSOR_MAX_LEN,
    ))]
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PageCursor")]
    pub cursor: Option<PageCursor>,
}

impl SessionSearchArguments {
    /// Refuses a search that names no words, related session, group or tag.
    fn names_a_subject(&self) -> garde::Result {
        let names_a_subject = self.query.is_some()
            || self.related_to.is_some()
            || self.group.is_some()
            || self.tag.is_some();
        if names_a_subject {
            Ok(())
        } else {
            Err(garde::Error::new(
                "a search names words (query), a related session (related_to), a group or a tag",
            ))
        }
    }
}

/// How closely a related session must be related to be returned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Relevance {
    /// Only the closest relations.
    High,
    /// Close and middling relations.
    #[default]
    Medium,
    /// Every relation.
    Any,
}

impl Relevance {
    /// Whether a related session whose strongest link is of `kind` is close enough: `high` takes
    /// a copy, a start and a link the person made, `medium` messages too, `any` every link.
    pub fn admits(self, kind: SessionLinkKind) -> bool {
        match kind {
            SessionLinkKind::CopiedFrom | SessionLinkKind::Started | SessionLinkKind::Related => {
                true
            }
            SessionLinkKind::Messaged => matches!(self, Self::Medium | Self::Any),
            SessionLinkKind::Asked | SessionLinkKind::Mentioned => matches!(self, Self::Any),
        }
    }
}

/// One match in a session's text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HitPreview {
    /// The hit's id, which `session_read`'s `around` takes.
    pub id: EventCursor,
    /// The text around the match.
    pub preview: BoundedText<0, SESSION_SEARCH_HIT_LINE_MAX_LEN>,
}

/// The remaining space in the calling tool's page and the filters to apply here.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerSearchRequest {
    /// A related session must be present here, under its exact local id.
    #[garde(dive)]
    pub arguments: SessionSearchArguments,
    /// The identity corresponding to `related_to`, checked on the receiving computer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "PeerTarget")]
    pub related: Option<PeerTarget>,
    /// Maximum matches the source can still accept.
    pub limit: SessionSearchLimit,
}

/// One ranked result. The directory owns the display name and the scoped id.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PeerHit {
    /// Identity at the time the search was served.
    pub target: PeerTarget,
    /// Best match when searching text.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HitPreview")]
    pub hit: Option<HitPreview>,
    /// The strongest link to the selected conversation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "String")]
    pub reason: Option<String>,
}

/// One bounded page or the same refusal a local search returns.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum SessionPeerSearchResponse {
    /// One page in owner order.
    Page {
        /// The matches on this computer only.
        #[garde(custom(fits_one_page))]
        #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
        hits: BoundedVec<PeerHit, 0, SESSION_SEARCH_PAGE_LIMIT_MAX>,
        /// Position within this computer's result, absent at its end.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "SessionSearchCursor")]
        next_cursor: Option<SessionSearchCursor>,
    },
    /// The owner could not resolve the target or continue this page.
    Refused {
        /// Words for the calling model.
        #[garde(custom(fits_one_page))]
        #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
        words: String,
    },
}

/// The options one computer offers, with no other machines' settings.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerOptionsResponse {
    /// Projects and providers with an available catalog.
    pub count: SafeInt<0>,
    /// The tool's rendered choices and any provider-specific errors.
    #[garde(custom(fits_one_page))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub words: String,
}

/// States in `schema` that an object holds at least one of `members`, the schema's twin of a
/// garde rule asking for one of them.
pub(super) fn require_one_of(schema: &mut Schema, members: &[&str]) {
    let arms: Vec<Value> = members
        .iter()
        .map(|member| json!({ "type": "object", "required": [member] }))
        .collect();
    schema.insert("anyOf".into(), Value::Array(arms));
}

/// States in the schema that a search names at least one of its subjects.
fn require_a_subject(schema: &mut schemars::Schema) {
    require_one_of(schema, SEARCH_SUBJECTS);
}
