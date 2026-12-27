//! Invocation and output share a search key. Only the output pages are private to Find.

use std::mem;
use std::ops::ControlFlow;

use rusqlite::named_params;
use sidekicks_contracts::jsonrpc::page::PAGE_MAX_BYTES;
use sidekicks_search::index::find_page_end;
use sidekicks_std::terminal_text::{ShownText, TerminalTextReader};
use sidekicks_store::events::content::codec::StoredBodyPlace;

use super::{
    BODY_COLUMN, CONTINUATIONS_SQL, IndexRowReader, OUTPUT_COLUMN, PageReadError, SourceRow,
    damage_of,
};
use crate::search::index::columns::{source_rowid_of, sqlite_rowid};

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
        // Keep the terminal parser across compressed frames but retain just the current
        // page. A sequence or a word can start in the preceding frame.
        let mut parser = TerminalTextReader::default();
        let mut page = Page(String::from("\n"));
        let mut shown = PrintedText(String::new());
        let streamed = output
            .stream_column(self.reader, OUTPUT_COLUMN, |frame| {
                shown.0.clear();
                parser.push(frame.as_bytes(), &mut shown);
                page.append(&shown.0, |text| each(text, true))
            })
            .map_err(on_error)?;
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
