//! Follow one session in log order. Only advance the resume point after output
//! succeeds. An empty catch-up marker never moves it.

use std::io::Write;

use anyhow::Context as _;
use sidekicks_contracts::session::directory::SessionEventSubscribe;
use sidekicks_contracts::session::event_cursor::EventCursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{
    SessionEventSubscribeRequest, SessionStreamChange, SessionStreamFrame,
};
use sidekicks_contracts::transcript::content::TranscriptRowContent;
use sidekicks_contracts::wire::True;

use super::{CommandClient, one_line, write_line};
use crate::exit_codes::CommandFailure;

/// Flush one frame at a time. Fail on a gap, cancellation, a lost feed or failed output.
pub(super) async fn watch(
    client: &CommandClient<'_>,
    session_id: SessionId,
    after_cursor: Option<EventCursor>,
    output: &mut impl Write,
) -> anyhow::Result<()> {
    let request = SessionEventSubscribeRequest {
        session_id,
        after_cursor,
        report_catch_up: Some(True::default()),
    };
    let (_, mut feed) = client.subscribe::<SessionEventSubscribe>(&request).await?;
    let mut cursor = request.after_cursor;
    loop {
        let frame = client
            .next(&mut feed)
            .await
            .and_then(|next| next.ok_or_else(|| CommandFailure::SessionFeedEnded.into()))
            .with_context(|| match &cursor {
                Some(last) => format!(
                    "Resume with sidekicks session watch {session_id} --after {}",
                    one_line(last.as_str())
                ),
                None => format!("Start sidekicks session watch {session_id} again"),
            })?;
        let (changes, caught_up) = match &frame {
            SessionStreamFrame::Changes { changes } => (changes.as_slice(), false),
            SessionStreamFrame::CaughtUp { changes } => (changes.as_slice(), true),
            SessionStreamFrame::Behind { head_cursor } => {
                write_line(
                    output,
                    &client.render(&frame, |_| {
                        Ok(format!(
                            "Gap in session events · Head cursor {}",
                            one_line(head_cursor.as_str())
                        ))
                    })?,
                )?;
                return Err(CommandFailure::SessionBehind(session_id).into());
            }
        };
        write_line(
            output,
            &client.render(&frame, |_| {
                let mut lines: Vec<_> = changes.iter().map(change).collect();
                if caught_up {
                    lines.push("Caught up".to_owned());
                }
                Ok(lines.join("\n"))
            })?,
        )?;
        if let Some(last) = changes.last() {
            cursor = Some(last.cursor.clone());
        }
    }
}

fn change(change: &SessionStreamChange) -> String {
    let mut parts = vec![
        one_line(change.cursor.as_str()),
        one_line(change.event.event_type.as_str()),
    ];
    if let Some(stamp) = &change.run_stamp {
        parts.push(stamp.run_id.to_string());
    }
    let content = change
        .piece
        .as_ref()
        .map(|piece| &piece.content)
        .or(change.content.as_ref());
    if let Some(content) = content {
        parts.push(match content {
            TranscriptRowContent::Available { body, .. } => one_line(body.as_str()),
            TranscriptRowContent::Large { content_length } => {
                format!("Large body · {} bytes", content_length.get())
            }
            TranscriptRowContent::Unavailable { .. } => "Body unavailable".to_owned(),
        });
    }
    parts.join(" · ")
}
