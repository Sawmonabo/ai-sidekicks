//! Invocation and output share a search key. Only the output pages are private to Find.

use std::mem;
use std::ops::ControlFlow;

use rusqlite::{Row, named_params};
use sidekicks_contracts::event::declared_variants::ToolCallEndCause;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_search::index::find_page_end;
use sidekicks_std::terminal_text::{ShownText, TerminalTextReader};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column};
use sidekicks_store::events::content::codec::StoredBodyPlace;

use super::{
    BODY_COLUMN, CONTINUATIONS_SQL, IndexRowReader, OUTPUT_COLUMN, PageReadError, SourceRow,
    damage_of, event_payload,
};
use crate::search::index::columns::{source_rowid_of, sqlite_rowid};

const TASK_COLUMN: usize = OUTPUT_COLUMN + 4;

/// Only printed output has terminal control sequences. A question's answer
/// uses its recorded line break, or a slice of its handoff's stored output.
#[derive(Clone, Debug)]
pub(super) enum Output {
    Answer(String),
    Stored {
        body: StoredBodyPlace,
        answer_start: Option<u64>,
        label: Option<&'static str>,
    },
}

impl Output {
    pub(super) fn read(row: &Row<'_>) -> rusqlite::Result<Option<Self>> {
        let Some(payload) = row.get::<_, Option<String>>(OUTPUT_COLUMN + 3)? else {
            return Self::stored(row, None);
        };
        let call: SessionToolUpdatedPayload = event_payload(&payload)?;
        if let Some(start) = call.task_answer_start {
            return Self::stored(row, Some(start.get()));
        }
        let mut text = if call.failed {
            String::from("Failed\n")
        } else {
            String::new()
        };
        if let Some(first) = call.result {
            text.push_str(&first);
        }
        if let Some(body) = call.body {
            text.push('\n');
            text.push_str(&body);
        }
        Ok((!text.is_empty()).then_some(Self::Answer(text)))
    }

    pub(super) fn length(&self) -> u64 {
        match self {
            Self::Stored { body, label, .. } => body
                .content_length
                .unwrap_or(0)
                .saturating_add(label.map_or(0, |text| text.len() as u64 + 1)),
            Self::Answer(text) => text.len() as u64,
        }
    }

    fn stored(row: &Row<'_>, answer_start: Option<u64>) -> rusqlite::Result<Option<Self>> {
        let column = if answer_start.is_some() {
            TASK_COLUMN
        } else {
            OUTPUT_COLUMN
        };
        let Some(body) = StoredBodyPlace::read(row, column)? else {
            return Ok(None);
        };
        let cause = optional_text_column(row, TASK_COLUMN + 4, closed_word::<ToolCallEndCause>)?;
        let failed = answer_start.is_some() && row.get::<_, bool>(TASK_COLUMN + 3)?;
        let has_body = row.get::<_, bool>(TASK_COLUMN + 5)?;
        let label = match cause {
            Some(ToolCallEndCause::Stopped) if has_body && body.content_length != Some(0) => None,
            Some(cause) => Some(cause.label()),
            None => failed.then_some("Failed"),
        };
        // A stop can have a row id and no stored bytes to open.
        if !has_body {
            return Ok(label.map(|text| Self::Answer(text.to_owned())));
        }
        Ok(Some(Self::Stored {
            body,
            answer_start: if failed { Some(0) } else { answer_start },
            label,
        }))
    }
}

impl IndexRowReader<'_> {
    /// Hands each page to `each` in order along with whether it is part of the result.
    /// Returns the value the reader stopped at, or None at the end. Fails on a damaged
    /// body or a refused read, possibly after handing over earlier pages.
    pub(in crate::search) fn for_each_page<Stop>(
        &self,
        row: &SourceRow,
        include_output: bool,
        mut each: impl FnMut(String, bool) -> ControlFlow<Stop>,
    ) -> Result<Option<Stop>, PageReadError> {
        let on_error = |error| {
            let sequence = row.log_row.as_ref().map(|log_row| log_row.sequence);
            match damage_of(error, row.key, row.owner_key, sequence) {
                Ok(damaged) => PageReadError::Damaged(damaged),
                Err(refused) => PageReadError::Refused(refused),
            }
        };
        let mut page = Page(row.text.clone());
        if let Some(body) = &row.body
            && let ControlFlow::Break(stop) = self
                .stream_body(row, body, |frame| {
                    page.append(frame, |text| each(text, false))
                })
                .map_err(on_error)?
        {
            return Ok(Some(stop));
        }
        if let ControlFlow::Break(stop) = each(page.0, false) {
            return Ok(Some(stop));
        }
        let Some(output) = row.output.as_ref().filter(|_| include_output) else {
            return Ok(None);
        };
        let mut page = Page(String::from("\n"));
        if let Output::Stored {
            label: Some(label), ..
        } = output
        {
            page.0.push_str(label);
            page.0.push('\n');
        }
        let mut emit = |text| each(text, true);
        let streamed = match output {
            Output::Answer(text) => {
                let mut rest = text.as_str();
                while rest.len() > PAGE_MAX_BYTES {
                    let (chunk, tail) = rest.split_at(rest.floor_char_boundary(PAGE_MAX_BYTES));
                    if let ControlFlow::Break(stop) = page.append(chunk, &mut emit) {
                        return Ok(Some(stop));
                    }
                    rest = tail;
                }
                page.append(rest, emit)
            }
            Output::Stored {
                body,
                answer_start: Some(start),
                ..
            } => {
                // The recorded offset counts UTF-16 units. A name in the
                // introduction can span frames and contain non-BMP characters.
                let mut skip = *start;
                body.stream_column(self.reader, TASK_COLUMN, |mut frame| {
                    while skip > 0
                        && let Some(first) = frame.chars().next()
                    {
                        skip = skip.saturating_sub(first.len_utf16() as u64);
                        frame = &frame[first.len_utf8()..];
                    }
                    page.append(frame, &mut emit)
                })
                .map_err(on_error)?
            }
            Output::Stored {
                body,
                answer_start: None,
                ..
            } => {
                // Keep the terminal parser across compressed frames. A sequence
                // or word can start in the preceding frame.
                let mut parser = TerminalTextReader::default();
                let mut shown = PrintedText(String::new());
                body.stream_column(self.reader, OUTPUT_COLUMN, |frame| {
                    shown.0.clear();
                    parser.push(frame.as_bytes(), &mut shown);
                    page.append(&shown.0, &mut emit)
                })
                .map_err(on_error)?
            }
        };
        match streamed {
            ControlFlow::Break(stop) => Ok(Some(stop)),
            ControlFlow::Continue(()) => Ok(each(page.0, true).break_value()),
        }
    }

    fn stream_body<Stop>(
        &self,
        row: &SourceRow,
        body: &StoredBodyPlace,
        mut each: impl FnMut(&str) -> ControlFlow<Stop>,
    ) -> rusqlite::Result<ControlFlow<Stop>> {
        let first = body.stream_column(self.reader, BODY_COLUMN + 1, &mut each)?;
        if first.is_break() || row.continuation_bytes == 0 {
            return Ok(first);
        }
        let mut statement = self.reader.prepare_cached(&CONTINUATIONS_SQL)?;
        let mut pieces = statement.query(named_params! {
            "@rowid": sqlite_rowid(source_rowid_of(row.key)),
            "@read_bound": self.read_bound,
        })?;
        while let Some(piece) = pieces.next()? {
            if let Some(place) = StoredBodyPlace::read(piece, 0)?
                && let ControlFlow::Break(stop) = place.stream_column(self.reader, 0, &mut each)?
            {
                return Ok(ControlFlow::Break(stop));
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

struct Page(String);

impl Page {
    // Small streamed pieces can split even a single word. Assemble them to the
    // size of a stored frame before choosing a token boundary.
    fn append<Stop>(
        &mut self,
        frame: &str,
        each: impl FnOnce(String) -> ControlFlow<Stop>,
    ) -> ControlFlow<Stop> {
        if !self.0.is_empty() && self.0.len() + frame.len() > PAGE_MAX_BYTES {
            let cut_word = self.0.split_off(find_page_end(&self.0));
            each(mem::replace(&mut self.0, cut_word))?;
        }
        self.0.push_str(frame);
        ControlFlow::Continue(())
    }
}

// A transcript shows printed progress before a carriage return too. It separates
// words where a terminal screen would redraw the same line.
struct PrintedText(String);

impl ShownText for PrintedText {
    fn push_char(&mut self, character: char) {
        self.0.push(character);
    }
    fn break_line(&mut self) {
        self.0.push('\n');
    }
    fn clear_line(&mut self) {
        self.0.push('\r');
    }
}
