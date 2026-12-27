//! A session's tags as the person adds and removes them on the inspector, and the tags in use that
//! `Add tag` suggests.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::jsonrpc::page::{PAGE_MAX_BYTES, fits_one_page};
use crate::jsonrpc::refusal::RefusalCode;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::session::id::SessionId;
use crate::tag::{Tag, TagList};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};

ts_constants! {
    /// Adding a tag would put the session's tags over the response byte limit.
    SESSION_TAG_LIMIT_REACHED_CODE = RefusalCode::SessionTagLimitReached;
}

/// Adds a tag to a session or removes one. A tag is matched ignoring case and nests with `/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTagRequest {
    /// The session.
    pub session_id: SessionId,
    /// The tag.
    pub tag: Tag,
}

/// Reads the next page of suggestions in case-fold order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTagListRequest {
    /// The previous page's last tag. Omit on the first read.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Tag")]
    pub after_tag: Option<Tag>,
}

/// A page of the tags in use across every session, which `Add tag` suggests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionTagListResponse {
    /// The tags.
    #[garde(dive, custom(fits_one_page))]
    #[schemars(extend("maxJsonBytes" = PAGE_MAX_BYTES))]
    pub tags: TagList,
    /// Whether another tag followed this page when it was read.
    pub has_more: bool,
}

methods! {
    /// The session tag methods' wire contract: name, procedure type and types.
    pub const SESSION_TAG_METHOD_DESCRIPTORS = [
        /// Adds a tag to a session.
        SessionTagAdd = mutation "session.tag.add" {
            mutating: true,
            params: SessionTagRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound, SessionTagLimitReached],
        },
        /// Removes a tag from a session.
        SessionTagRemove = mutation "session.tag.remove" {
            mutating: true,
            params: SessionTagRequest,
            result: EmptyPayload,
            refusals: [SessionNotFound],
        },
        /// Lists the tags in use.
        SessionTagList = query "session.tag.list" {
            mutating: false,
            params: SessionTagListRequest,
            result: SessionTagListResponse,
            refusals: [],
        },
    ];
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/tags",
    doc: "A session's tags as the person adds and removes them, and the tags in use that `Add \
          tag` suggests.",
    definitions: &[
        Definition::read::<SessionTagRequest>(),
        Definition::read::<SessionTagListRequest>(),
        Definition::read::<SessionTagListResponse>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&SESSION_TAG_METHOD_DESCRIPTORS],
};
