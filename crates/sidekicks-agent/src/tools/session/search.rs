//! `session_search`: every session's messages, tool calls, titles, groups and tags, ranked and
//! grouped by project, then session group, then session.

use std::fmt;

use sidekicks_contracts::session::links::SessionLinkKind;
pub use sidekicks_contracts::session::peer::discovery::{
    HitPreview, Relevance, SessionSearchArguments,
};

use crate::tools::gate::CallbackToolGate;
use crate::tools::session::list::SessionListLine;
use crate::tools::session::{ToolDescription, more_trailer};

/// How `session_search` is gated: it only reads what the calling session may already read.
pub const GATE: CallbackToolGate = CallbackToolGate::Read;

/// What a model reads about `session_search`.
pub const DESCRIPTION: ToolDescription = ToolDescription {
    name: "session_search",
    summary: "Search every session's messages, tool calls, titles, groups and tags, the same \
              index as the person's own search box. Results are ranked and grouped by project, \
              then group.",
    body: "{\"query\": \"stripe webhook\"}\n{\"related_to\": \"builder\", \"relevance\": \
           \"high\"}\n\nUse it to find earlier work (\"the session that fixed the webhook last \
           week\"). Results are previews; read a session with session_read. Name at least one \
           of query, related_to, group or tag.",
};

/// The result when no session matches the search.
pub const NO_MATCHES: &str = "No sessions match.";

/// Where the results place a session that belongs to no project.
pub const NO_PROJECT: &str = "No project";

/// One page of search results, grouped project, then session group, then session, each group and
/// project placed by its best session's score.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSearchResults {
    /// The projects with hits, best first.
    pub projects: Vec<ProjectHits>,
    /// The cursor of the next page, when there is one.
    pub next_cursor: Option<String>,
}

/// One project's hits, its session groups and its loose sessions in one ranked order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectHits {
    /// The project's name.
    pub name: String,
    /// Its groups and loose sessions, best first.
    pub entries: Vec<ProjectHitEntry>,
}

/// A project's entry in the results: a session group with hits, or a session in no group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectHitEntry {
    /// A session group and its sessions with hits.
    Group(GroupHits),
    /// A session in no group, boxed since a hit is far larger than a group's list.
    Session(Box<SessionHit>),
}

/// One session group's hits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupHits {
    /// The group's name.
    pub name: String,
    /// Its sessions with hits, best first.
    pub sessions: Vec<SessionHit>,
}

/// One session found, with its best hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHit {
    /// The session, as `session_list` prints it.
    pub line: SessionListLine,
    /// The best match of the search's words; `None` for a session found by relation, group or
    /// tag alone, which matched no text.
    pub hit: Option<HitPreview>,
    /// For a related result, why it is related, in words.
    pub reason: Option<String>,
}

/// The part of an original line that the transcript can show.
pub enum SearchSection<'a> {
    /// A session with routing details kept out of the visible line.
    Session(&'a SessionListLine),
    /// A hit preview or relationship belonging to the previous session.
    Detail(&'a str),
    /// A project, group or cursor, shown only to the caller.
    Metadata,
}

/// Why a session is related to the one a search names, from their strongest link: its `kind`,
/// whether the named session is the link's source, and on a `messaged` link how many messages
/// the two traded.
pub fn relation_words(
    kind: SessionLinkKind,
    is_named_source: bool,
    messages: Option<u64>,
) -> String {
    let words = match (kind, is_named_source) {
        (SessionLinkKind::Started, true) => "started by it",
        (SessionLinkKind::Started, false) => "started it",
        (SessionLinkKind::CopiedFrom, true) => "it was copied from this one",
        (SessionLinkKind::CopiedFrom, false) => "copied from it",
        (SessionLinkKind::Asked, true) => "asked by it",
        (SessionLinkKind::Asked, false) => "asked it",
        (SessionLinkKind::Mentioned, true) => "mentioned by it",
        (SessionLinkKind::Mentioned, false) => "mentioned it",
        (SessionLinkKind::Related, _) => "linked on purpose",
        (SessionLinkKind::Messaged, _) => {
            return match messages {
                Some(count) => format!("messaged, {count} messages"),
                None => "messaged".to_owned(),
            };
        }
    };
    words.to_owned()
}

/// The refusal for a cursor that continues no search the daemon still holds.
pub fn cursor_unknown(cursor: &str) -> String {
    format!("\"{cursor}\" continues no search. Search again without cursor.")
}

impl SessionHit {
    /// Keep a preview and a relationship separately selectable even when both exist.
    fn sections<'a>(&'a self, indent: usize, lines: &mut Vec<(String, SearchSection<'a>)>) {
        let detail = indent + 2;
        lines.push((
            format!("{:indent$}{}", "", self.line),
            SearchSection::Session(&self.line),
        ));
        if let Some(hit) = &self.hit {
            lines.push((
                format!(
                    "{:detail$}hit {}: {}",
                    "",
                    hit.id.as_str(),
                    hit.preview.as_str()
                ),
                SearchSection::Detail(hit.preview.as_str()),
            ));
        }
        if let Some(reason) = &self.reason {
            lines.push((
                format!("{:detail$}related: {reason}", ""),
                SearchSection::Detail(reason),
            ));
        }
    }
}

impl SessionSearchResults {
    /// Preserve the session behind each result as the model's grouped text is rendered.
    /// Project names, group headers and the continuation have no session of their own.
    pub fn sections(&self) -> Vec<(String, SearchSection<'_>)> {
        let mut lines = Vec::new();
        for project in &self.projects {
            lines.push((project.name.clone(), SearchSection::Metadata));
            for entry in &project.entries {
                match entry {
                    ProjectHitEntry::Group(group) => {
                        lines.push((format!("  {}", group.name), SearchSection::Metadata));
                        for session in &group.sessions {
                            session.sections(4, &mut lines);
                        }
                    }
                    ProjectHitEntry::Session(session) => {
                        session.sections(2, &mut lines);
                    }
                }
            }
        }
        if let Some(next_cursor) = &self.next_cursor {
            lines.push((more_trailer(next_cursor), SearchSection::Metadata));
        }
        lines
    }
}

impl fmt::Display for SessionSearchResults {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lines: Vec<_> = self.sections().into_iter().map(|(text, _)| text).collect();
        formatter.write_str(&lines.join("\n"))
    }
}
