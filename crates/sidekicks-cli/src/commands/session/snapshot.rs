//! Read the directory through its last opening page, without publishing a
//! partial list or the ID of the subscription that delivered it.

use serde::Serialize;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::session::directory::{
    SessionListChange, SessionListEntry, SessionSubscribe, session_activity_as_of,
};
use sidekicks_contracts::session::methods::{
    SessionReadResponse, UNTITLED_CHAT_NAME, UNTITLED_PROJECT_NAME,
};
use sidekicks_contracts::wire::integer::SafeInt;

use super::{CommandClient, one_line};
use crate::exit_codes::CommandFailure;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Directory {
    sessions: Vec<SessionListEntry>,
    chat_count: SafeInt<0>,
}

/// Return the complete opening list. Propagate cancellation, service and paging errors.
pub(super) async fn list(client: &CommandClient<'_>) -> anyhow::Result<String> {
    let (opening, mut feed) = client
        .subscribe::<SessionSubscribe>(&EmptyPayload {})
        .await?;
    let mut directory = Directory {
        sessions: opening.sessions,
        chat_count: opening.chat_count,
    };
    let mut complete = opening.is_complete;
    while !complete {
        let page = client
            .next(&mut feed)
            .await?
            .ok_or(CommandFailure::SessionFeedEnded)?;
        let SessionListChange::Page {
            sessions,
            chat_count,
            is_complete,
        } = page
        else {
            anyhow::bail!("The service sent a change before the session list was complete");
        };
        directory.sessions.extend(sessions.into_vec());
        directory.chat_count = chat_count;
        complete = is_complete;
    }
    drop(feed);
    client.render(&directory, |directory| {
        if directory.sessions.is_empty() {
            return Ok("No sessions".to_owned());
        }
        let now = jiff::Timestamp::now().as_millisecond();
        Ok(directory
            .sessions
            .iter()
            .map(|row| entry(row, now))
            .collect::<Vec<_>>()
            .join("\n"))
    })
}

/// Summarize the live runs and give the exact resume cursors, without printing a draft.
pub(super) fn show(reply: &SessionReadResponse) -> String {
    let session = &reply.session;
    let shape: &'static str = session.shape.into();
    let state: &'static str = session.state.into();
    let level: &'static str = session.permission_level.into();
    let mode: &'static str = session.session_mode.into();
    let mut lines = vec![format!(
        "{} · {shape} · {state} · {level} · {mode}",
        session.id
    )];
    if let Some(name) = &session.name {
        lines.push(one_line(name.as_str()));
    }
    for run in &reply.live_runs {
        let state: &'static str = run.state.into();
        lines.push(format!("Run {} · {state}", run.run_id));
    }
    let cursors = &reply.transcript_cursors;
    lines.push(format!(
        "Earliest cursor · {}",
        one_line(cursors.earliest.as_str())
    ));
    lines.push(format!(
        "Latest cursor · {}",
        one_line(cursors.latest.as_str())
    ));
    lines.join("\n")
}

fn entry(row: &SessionListEntry, now: i64) -> String {
    let (id, location, state, activity, renewed, name) = match row {
        SessionListEntry::Chat(chat) => (
            chat.session_id,
            "Chat".to_owned(),
            chat.state,
            chat.activity,
            &chat.activity_renewed_at,
            chat.name
                .as_ref()
                .or(chat.first_message_preview.as_ref())
                .map_or(UNTITLED_CHAT_NAME, |title| title.as_str()),
        ),
        SessionListEntry::Project(project) => (
            project.session_id,
            format!("Project {}", project.project_id),
            project.state,
            project.activity,
            &project.activity_renewed_at,
            project
                .name
                .as_ref()
                .or(project.first_message_preview.as_ref())
                .map_or(UNTITLED_PROJECT_NAME, |title| title.as_str()),
        ),
    };
    let state: &'static str = state.into();
    let activity: &'static str = session_activity_as_of(activity, renewed, now).into();
    format!(
        "{id} · {location} · {state} · {activity} · {}",
        one_line(name)
    )
}
