//! Read a verified terminal conversation one turn at a time. A continuation names the
//! original turn and selection. An output also names the precise mapped row, so a rewrite
//! cannot silently change the text behind a line cursor.

use sidekicks_agent::tools::session::PageCursor;
use sidekicks_agent::tools::session::read::{
    Include, SessionReadArguments, output_not_found, position_unknown,
};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::transcript::limits::TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::import::ConversationReader;
use sidekicks_provider::driver::import::terminal::{TerminalRead, TerminalRow, TurnPosition};

use super::{ReadError, RowContent, RowParts, SessionReading, SessionReply, ShownRows};
use crate::agent_tools::AgentToolError;

const PREFIX: &str = "t.";

/// An app search hit, event cursor or output still belongs to the app record
/// when a person has since opened that conversation in a terminal.
pub(super) fn reads_provider(arguments: &SessionReadArguments) -> bool {
    if let Some(output) = &arguments.output {
        return output.as_str().starts_with(PREFIX);
    }
    if let Some(cursor) = &arguments.cursor {
        return cursor.as_str().starts_with(PREFIX);
    }
    arguments.around.is_none()
}

impl ShownRows {
    fn selection(&self) -> String {
        let mut selection = if self.is_answer_only {
            String::from("a")
        } else {
            String::from("m")
        };
        for (include, symbol) in INCLUDES {
            if self.include.contains(&include) {
                selection.push(symbol);
            }
        }
        selection
    }
}

const INCLUDES: [(Include, char); 3] = [
    (Include::Tools, 't'),
    (Include::Outputs, 'o'),
    (Include::Changes, 'c'),
];

impl SessionReading<'_> {
    /// Resolve the selected page or output through its original provider owner.
    pub(super) async fn read_terminal(
        mut self,
        reader: &dyn ConversationReader,
        arguments: SessionReadArguments,
        mut shown: ShownRows,
    ) -> Result<SessionReply, ReadError> {
        let output = arguments.output.as_ref().map(FreeFormText::as_str);
        let token = output.or_else(|| arguments.cursor.as_ref().map(PageCursor::as_str));
        let refused = || match output {
            Some(id) => ReadError::Position(output_not_found(id, &self.name)),
            None => ReadError::Position(position_unknown(token.unwrap_or_default(), &self.name)),
        };
        let (position, start, revision) = if let Some(token) = token {
            let (turn, index, detail) = self.parse_terminal_id(token).ok_or_else(refused)?;
            if output.is_some() {
                let Ok(revision) = blake3::Hash::from_hex(detail) else {
                    return Err(refused());
                };
                (TurnPosition::Named(turn), index, Some(revision))
            } else {
                shown.is_answer_only = detail.starts_with('a');
                shown.include = INCLUDES
                    .into_iter()
                    .filter_map(|(include, symbol)| detail.contains(symbol).then_some(include))
                    .collect();
                if shown.selection() != detail {
                    return Err(refused());
                }
                (TurnPosition::Named(turn), index, None)
            }
        } else {
            if let Some(hit) = &arguments.around {
                return Err(ReadError::Position(position_unknown(
                    hit.as_str(),
                    &self.name,
                )));
            }
            (
                TurnPosition::Latest(arguments.turns.map_or(1, SafeInt::get)),
                0,
                None,
            )
        };
        let request = TerminalRead {
            reference: self.session_id,
            position,
            start,
            answer_only: output.is_none() && shown.is_answer_only,
            tools: output.is_some() || shown.include.contains(&Include::Tools),
            completions: output.is_some()
                || shown.include.contains(&Include::Outputs)
                || shown.include.contains(&Include::Changes),
        };
        let Some(page) = reader
            .read_terminal_page(request)
            .await
            .map_err(AgentToolError::failed)?
        else {
            return if token.is_some() {
                Err(refused())
            } else {
                Ok(SessionReply::empty(&self.name))
            };
        };
        if let Some(output) = output {
            let row = page.rows.into_iter().next().ok_or_else(refused)?;
            if row.index != start || Some(row_revision(&row)?) != revision {
                return Err(refused());
            }
            self.terminal_output = Some(row);
            return self
                .read_output(
                    output,
                    arguments.lines,
                    arguments.search.as_ref().map(FreeFormText::as_str),
                    arguments.cursor.as_ref(),
                )
                .await;
        }
        let selection = shown.selection();
        let ids = page
            .rows
            .iter()
            .map(|row| {
                Ok(self.terminal_id(&page.turn, row.index, row_revision(row)?.to_hex().as_str()))
            })
            .collect::<Result<Vec<_>, AgentToolError>>()?;
        let mut entries = page.rows.iter().zip(&ids);
        let rows = std::iter::from_fn(|| {
            let (row, id) = entries.next()?;
            let parts = terminal_parts(row, id);
            let after = self.terminal_id(&page.turn, row.index + 1, &selection);
            Some((Some(parts), after))
        });
        let next = page
            .next
            .map(|(turn, index)| self.terminal_id(&turn, index, &selection));
        self.render(rows, &shown, next)
            .await
            .map_err(ReadError::from)
    }

    fn terminal_id(&self, turn: &str, index: usize, detail: &str) -> String {
        let position = format!("{PREFIX}{turn}.{index}.{detail}");
        let tag = self.terminal_tag(&position);
        format!("{position}.{tag}")
    }

    fn parse_terminal_id<'token>(
        &self,
        token: &'token str,
    ) -> Option<(String, usize, &'token str)> {
        let (position, tag) = token.rsplit_once('.')?;
        if self.terminal_tag(position) != blake3::Hash::from_hex(tag).ok()? {
            return None;
        }
        let (turn, rest) = position.strip_prefix(PREFIX)?.split_once('.')?;
        let (index, detail) = rest.split_once('.')?;
        Some((turn.to_owned(), index.parse().ok()?, detail))
    }
}

fn row_revision(row: &TerminalRow) -> Result<blake3::Hash, AgentToolError> {
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, row).map_err(AgentToolError::failed)?;
    Ok(hasher.finalize())
}

fn terminal_parts<'row>(row: &'row TerminalRow, id: &'row str) -> RowParts<'row> {
    let content = match row.body.as_deref() {
        Some(text)
            if matches!(
                row.kind,
                SessionEventType::AgentToolCallCompleted | SessionEventType::AgentToolCallFailed
            ) && text.len() > TRANSCRIPT_ROW_BODY_INLINE_MAX_BYTES =>
        {
            RowContent::Large(u64::try_from(text.len()).expect("a body length fits 64 bits"))
        }
        Some(text) => RowContent::Available(text),
        None => RowContent::Unavailable,
    };
    RowParts {
        id,
        event_type: row.kind.as_str(),
        payload: &row.payload,
        content,
    }
}
