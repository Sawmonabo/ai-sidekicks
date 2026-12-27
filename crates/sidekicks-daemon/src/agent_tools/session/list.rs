//! `session_list`'s handler: every session in the directory, the hosted ones with what each is
//! doing, its group and its last message, its own newest reply else the person's newest message
//! to it, read in one statement, one line each.
//! `session_search` prints its hits with the same lines.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::named_params;
use sidekicks_agent::tools::session::list::{
    EMPTY, SessionListArguments, SessionListLine, SessionListState,
};
use sidekicks_agent::tools::session::search::SearchSection;
use sidekicks_contracts::attention::AttentionTrigger;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::session::controls::methods::TerminalProviderSessionState;
use sidekicks_contracts::session::directory::SessionActivity;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::tool::{SessionOutputItem, SessionToolUpdatedPayload};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::contract::params_and_results::StandaloneTerminalActivity;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_messages::target_unread_reason;
use sidekicks_session::directory::run_activity::{WORKING_RUN_STATES, session_activity_sql};
use sidekicks_session::plan_holds::PlanHolds;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::schema::SESSION_EVENTS_TABLE;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::events::content::codec::{StoredBodyColumns, stored_body_columns_sql};
use sidekicks_store::transcript::rejoin::row_condition_sql;

use crate::agent_tools::AgentToolError;
use crate::orchestration::session_directory::{
    SessionDirectory, SessionDirectoryEntry, SessionDirectoryListing, SessionOrigin,
    UnreadTerminalSessions,
};

// How many characters of a session's last message its line shows, so the line stays one line.
const LAST_MESSAGE_PREVIEW_LEN: usize = 120;

// The bytes of a reply's stored body decoded for its preview: four per character at most.
const LAST_REPLY_PREVIEW_BYTES: usize = LAST_MESSAGE_PREVIEW_LEN * 4;

/// The one read of the hosted sessions' list facts, its statement composed once with the
/// condition under which a session reads as waiting on a plan's card.
pub(crate) struct SessionLineReads {
    pool: Arc<DatabaseReadPool>,
    facts_sql: String,
}

/// The sessions the reading tools name, and each provider whose sessions typed in a terminal could
/// not be read.
pub(crate) struct ListedSessions {
    /// The sessions, in the directory's order.
    pub(crate) sessions: Vec<ListedSession>,
    /// The providers whose terminal list failed.
    pub(crate) unread: Vec<UnreadTerminalSessions>,
}

/// One session as the reading tools name it: its directory entry, its group, and its line.
pub(crate) struct ListedSession {
    /// The session's directory entry.
    pub(crate) entry: SessionDirectoryEntry,
    /// The name of its group; `None` outside a group.
    pub(crate) group: Option<String>,
    /// The session as `session_list` prints it.
    pub(crate) line: SessionListLine,
}

// One hosted session's list facts as the statement reads them.
struct HostedFacts {
    group: Option<String>,
    // The opening of the session's newest reply; `None` for a session that never answered.
    last_reply: Option<String>,
    // The person's newest message to the session.
    last_message: Option<String>,
    // The working run's newest tool, else its state; `None` unless the session is working.
    doing: Option<String>,
    // The open ask's trigger, empty for a plan's card; `None` unless the session waits.
    waiting_on: Option<String>,
}

/// `session_list` for a call `caller` makes: the sessions `arguments` narrows to, one line each,
/// then a line for each provider whose sessions typed in a terminal could not be read, or
/// [`EMPTY`] when none is listed but the caller's and every list was read. Fails as
/// [`read_listed_sessions`] does.
pub(crate) async fn list_sessions(
    directory: &SessionDirectory,
    line_reads: &SessionLineReads,
    providers: &ProviderRegistry,
    caller: &SessionId,
    peers: super::remote::Reports,
    arguments: SessionListArguments,
    row: Option<&mut SessionToolUpdatedPayload>,
) -> Result<String, AgentToolError> {
    let is_archived = arguments.archived.unwrap_or(false);
    let group = arguments.group.map(|group| fold_name(group.as_str()));
    let project = arguments.project.map(|project| fold_name(project.as_str()));
    let is_named = |name: Option<&str>, wanted: Option<&str>| {
        wanted.is_none_or(|wanted| name.is_some_and(|name| fold_name(name) == wanted))
    };
    let ListedSessions { sessions, unread } =
        read_listed_sessions(directory, line_reads, providers, Some(caller)).await?;
    let listed: Vec<_> = sessions
        .into_iter()
        .map(|s| (s.entry.is_archived, s.group, s.line))
        .chain(peers.sessions.into_iter().map(|choice| {
            let s = choice.session;
            (s.archived, s.group, s.line)
        }))
        .filter(|(archived, group_name, line)| {
            *archived == is_archived
                && is_named(group_name.as_deref(), group.as_deref())
                && is_named(line.project.as_deref(), project.as_deref())
        })
        .map(|(_, _, line)| line)
        .collect();
    let unread_lines = unread
        .iter()
        .map(|unread| target_unread_reason(&unread.cause))
        .chain(peers.unread.iter().cloned());
    let empty = listed.iter().all(|line| line.is_calling_session)
        && unread.is_empty()
        && peers.unread.is_empty();
    if empty {
        if let Some(row) = row {
            row.result = Some("0 sessions".into());
            row.body = Some(EMPTY.to_owned());
        }
        return Ok(EMPTY.to_owned());
    }
    let lines = listed
        .iter()
        .map(|line| (line.to_string(), SearchSection::Session(line)))
        .chain(unread_lines.map(|words| (words, SearchSection::Metadata)))
        .collect();
    Ok(show_sessions(row, lines))
}

/// Pair each visible line with the original before adding the count or folding
/// previews into the same entry. Metadata only advances the line number.
pub(super) fn show_sessions(
    row: Option<&mut SessionToolUpdatedPayload>,
    sections: Vec<(String, SearchSection<'_>)>,
) -> String {
    if let Some(row) = row {
        let mut counts = HashMap::new();
        let mut sessions = 0;
        for (_, entry) in &sections {
            if let SearchSection::Session(line) = entry {
                *counts.entry(&line.name).or_insert(0usize) += 1;
                sessions += 1;
            }
        }
        let mut body = String::new();
        let mut items = Vec::new();
        let mut first = 1;
        for (words, entry) in &sections {
            let start = match entry {
                SearchSection::Session(line) => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    let start = body.len();
                    body.push_str(&line.transcript_line(counts[&line.name] > 1));
                    start
                }
                SearchSection::Detail(detail) => {
                    body.push_str(" · ");
                    let start = body.len();
                    body.push_str(detail);
                    start
                }
                SearchSection::Metadata => {
                    first += words.matches('\n').count() + 1;
                    continue;
                }
            };
            // Routing ids and indentation change the width, never the line breaks.
            let mut offset = start;
            for visible in body[start..].split('\n') {
                items.push(SessionOutputItem {
                    line: SafeInt::from_usize(first),
                    start: SafeInt::from_usize(offset),
                    end: SafeInt::from_usize(offset + visible.len()),
                });
                first += 1;
                offset += visible.len() + 1;
            }
        }
        row.result = Some(match sessions {
            1 => "1 session".to_owned(),
            n => format!("{n} sessions"),
        });
        row.body = Some(body);
        row.output_items = Some(items);
    }
    sections
        .into_iter()
        .map(|(words, _)| words)
        .collect::<Vec<_>>()
        .join("\n")
}

impl SessionLineReads {
    /// The read on `pool`, a session reading waiting while `plan_holds` has a plan of its waiting.
    pub(crate) fn new(pool: Arc<DatabaseReadPool>, plan_holds: &dyn PlanHolds) -> Self {
        let events = SESSION_EVENTS_TABLE;
        let working = sql_list_of(WORKING_RUN_STATES.iter().map(<&'static str>::from));
        let asks = sql_list_of(
            [
                AttentionTrigger::PendingApproval,
                AttentionTrigger::PendingInput,
            ]
            .iter()
            .map(<&'static str>::from),
        );
        let user_message = SessionEventType::UserMessageSent.as_str();
        let agent_message = SessionEventType::AgentMessageSent.as_str();
        let tool_call = SessionEventType::AgentToolCallInvoked.as_str();
        let running = <&'static str>::from(SessionActivity::Running);
        let waiting = <&'static str>::from(SessionActivity::Waiting);
        let facts_sql = format!(
            "WITH facts AS (
               SELECT s.id AS id, {activity} AS activity, g.name AS group_name,
                      (SELECT CASE WHEN json_valid(event.payload)
                                   THEN json_extract(event.payload, '$.message') END
                         FROM {events} AS event
                        WHERE event.session_id = s.id AND event.type = '{user_message}'
                        ORDER BY event.sequence DESC LIMIT 1) AS last_message,
                      (SELECT event.sequence FROM {events} AS event
                        WHERE event.session_id = s.id AND event.type = '{agent_message}'
                          AND {reply_row}
                        ORDER BY event.sequence DESC LIMIT 1) AS last_reply
                 FROM json_each(@sessionIds) AS wanted
                 JOIN sessions AS s ON s.id = wanted.value
                 LEFT JOIN session_groups AS g ON g.id = s.group_id)
             SELECT facts.id, facts.group_name, facts.last_message,
                    CASE WHEN facts.activity = '{running}' THEN COALESCE(
                      (SELECT CASE WHEN json_valid(event.payload)
                                   THEN coalesce(json_extract(event.payload, '$.toolWord'), 'Tool') END
                         FROM runs
                         JOIN {events} AS event
                           ON event.session_id = runs.session_id AND event.run_id = runs.run_id
                        WHERE runs.session_id = facts.id AND runs.state IN ({working})
                          AND event.type = '{tool_call}'
                        ORDER BY event.sequence DESC LIMIT 1),
                      (SELECT runs.state FROM runs
                        WHERE runs.session_id = facts.id AND runs.state IN ({working}) LIMIT 1))
                    END,
                    CASE WHEN facts.activity = '{waiting}' THEN COALESCE(
                      (SELECT entry.trigger FROM attention_entries AS entry
                        WHERE entry.session_id = facts.id AND entry.resolved_at IS NULL
                          AND entry.trigger IN ({asks})
                        ORDER BY entry.created_at DESC LIMIT 1), '')
                    END,
                    {reply_body}
               FROM facts
               LEFT JOIN {events} AS reply
                 ON reply.session_id = facts.id AND reply.sequence = facts.last_reply",
            activity = session_activity_sql(
                "s.id",
                "s.last_run_outcome",
                &plan_holds.waiting_plan_sql("s.id")
            ),
            reply_row = row_condition_sql("event"),
            reply_body = stored_body_columns_sql("reply"),
        );
        Self { pool, facts_sql }
    }

    // The facts of each hosted session among `session_ids` that still has a row, by id.
    async fn read_facts(
        &self,
        session_ids: Vec<String>,
    ) -> Result<HashMap<String, HostedFacts>, AgentToolError> {
        let facts_sql = self.facts_sql.clone();
        let session_ids = serde_json::to_string(&session_ids).map_err(AgentToolError::failed)?;
        let read = self.pool.read(ReadLength::Long, move |reader| {
            reader
                .prepare_cached(&facts_sql)?
                .query_map(named_params! { "@sessionIds": session_ids }, |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        HostedFacts {
                            group: row.get(1)?,
                            last_reply: StoredBodyColumns::read(row, 5)?
                                .decode_stretch(5, 0, LAST_REPLY_PREVIEW_BYTES)?
                                .map(|stretch| stretch.text),
                            last_message: row.get(2)?,
                            doing: row.get(3)?,
                            waiting_on: row.get(4)?,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<HashMap<_, _>>>()
                .map_err(AgentToolError::from)
        });
        read.await
    }
}

/// Every session in `directory` as it is now, in its order, each with its line for a call
/// `caller` makes, beside the providers whose terminal list could not be read. Fails as the
/// directory's read, a provider's lookup or the facts' read fails.
pub(crate) async fn read_listed_sessions(
    directory: &SessionDirectory,
    line_reads: &SessionLineReads,
    providers: &ProviderRegistry,
    caller: Option<&SessionId>,
) -> Result<ListedSessions, AgentToolError> {
    let SessionDirectoryListing { entries, unread } = directory
        .read_entries()
        .await
        .map_err(AgentToolError::failed)?;
    let hosted_ids = entries
        .iter()
        .filter(|entry| entry.has_record)
        .map(|entry| entry.id.clone())
        .collect();
    let mut facts = line_reads.read_facts(hosted_ids).await?;
    let sessions = entries
        .into_iter()
        .map(|entry| {
            let provider = providers
                .descriptor(&entry.provider)
                .map_err(AgentToolError::failed)?
                .name;
            let facts = facts.remove(&entry.id);
            let group = facts.as_ref().and_then(|facts| facts.group.clone());
            let line = line_of(&entry, provider, facts);
            let line = SessionListLine {
                is_calling_session: caller.is_some_and(|caller| entry.identifies(caller)),
                ..line
            };
            Ok(ListedSession { entry, group, line })
        })
        .collect::<Result<_, AgentToolError>>()?;
    Ok(ListedSessions { sessions, unread })
}

// A session's line from its entry and, for a hosted one, its facts.
fn line_of(
    entry: &SessionDirectoryEntry,
    provider: &str,
    facts: Option<HostedFacts>,
) -> SessionListLine {
    let (state, last_message) = match facts {
        None => (terminal_state_of(&entry.origin), None),
        Some(facts) => (
            if entry.origin.is_typed_in_terminal() {
                terminal_state_of(&entry.origin)
            } else {
                state_of(facts.doing, facts.waiting_on)
            },
            facts
                .last_reply
                .filter(|reply| !reply.trim().is_empty())
                .or(facts.last_message)
                .map(|message| one_line(&message)),
        ),
    };
    SessionListLine {
        name: entry.label().to_owned(),
        id: entry.id.clone(),
        provider: provider.to_owned(),
        model: entry.model.clone(),
        project: entry.project.clone(),
        computer: entry.computer.to_string(),
        state,
        last_message,
        is_calling_session: false,
    }
}

// What a session typed in a terminal is doing, as the provider's shared service reports it or, for
// one that runs on its own, its provider's record says, what it waits on and a word the driver
// does not read in the provider's own words; one the service has been away from past its
// reconnect window reads not reachable.
fn terminal_state_of(origin: &SessionOrigin) -> SessionListState {
    let in_its_terminal = || SessionListState::Working {
        doing: "a turn in its terminal".to_owned(),
    };
    match origin {
        SessionOrigin::SharedService(TerminalProviderSessionState::Working)
        | SessionOrigin::OnItsOwn(StandaloneTerminalActivity::Working) => in_its_terminal(),
        SessionOrigin::SharedService(TerminalProviderSessionState::Unreachable) => {
            SessionListState::NotReachable
        }
        SessionOrigin::OnItsOwn(StandaloneTerminalActivity::WaitingOnPerson { waiting_for }) => {
            SessionListState::WaitingOnPerson {
                what: waiting_for
                    .clone()
                    .unwrap_or_else(|| "an answer in its terminal".to_owned()),
            }
        }
        SessionOrigin::OnItsOwn(StandaloneTerminalActivity::Reported { status }) => {
            SessionListState::Reported {
                status: status.clone(),
            }
        }
        SessionOrigin::Hosted
        | SessionOrigin::SharedService(TerminalProviderSessionState::Idle)
        | SessionOrigin::OnItsOwn(StandaloneTerminalActivity::Idle) => SessionListState::Idle,
    }
}

// What the session is doing from what its working run does or what it waits on.
fn state_of(doing: Option<String>, waiting_on: Option<String>) -> SessionListState {
    if let Some(doing) = doing {
        return SessionListState::Working { doing };
    }
    let Some(trigger) = waiting_on else {
        return SessionListState::Idle;
    };
    let what = if trigger == <&'static str>::from(AttentionTrigger::PendingApproval) {
        "an approval"
    } else if trigger == <&'static str>::from(AttentionTrigger::PendingInput) {
        "a question"
    } else {
        "a plan"
    };
    SessionListState::WaitingOnPerson {
        what: what.to_owned(),
    }
}

// A message on one line, cut to its preview's length.
fn one_line(message: &str) -> String {
    let flattened: String = message.split_whitespace().collect::<Vec<_>>().join(" ");
    match flattened.char_indices().nth(LAST_MESSAGE_PREVIEW_LEN) {
        Some((cut, _)) => format!("{}…", &flattened[..cut]),
        None => flattened,
    }
}
