//! The files behind a completion are stored in order immediately after its event.
//! Copies of a session restore the original append body, including separate output.
//! Transcript reads keep the indexed files out of that output.

use std::convert::Infallible;
use std::io;
use std::ops::ControlFlow;

use rusqlite::{Connection, Row};
use sidekicks_contracts::event::envelope::EventEnvelope;

use super::{
    MalformedStoredEventError, SessionLogReadError, TextOnly, UnloadedBodyEvent, column_fault,
};
use crate::events::content::codec::BodyStreamError;
use crate::events::content::read::joined_content_length;
use crate::transcript::whole_patch::{PATCH_OUTPUT_PAYLOAD_KEY, has_patch_files, named_patches};

/// Tracks a completion's file and part order without loading its text.
#[derive(Default)]
pub(super) struct PatchMembers {
    expected: Option<usize>,
    count: usize,
    files: usize,
    has_gap: bool,
    in_text: bool,
}

impl PatchMembers {
    /// A missing or skipped part makes the whole list unusable, including a tail.
    /// Fails if a column cannot be read.
    pub(super) fn observe(
        &mut self,
        event: &EventEnvelope,
        row: &Row<'_>,
        column: usize,
        prior: usize,
    ) -> rusqlite::Result<()> {
        if prior == 0 {
            self.expected = row.get(column + 3)?;
        }
        let Some(file) = row.get::<_, Option<usize>>(column + 1)? else {
            return Ok(());
        };
        let sequence: i64 = row.get(column)?;
        let offset: Option<i64> = row.get(column + 2)?;
        self.count += 1;
        let part = i64::try_from(self.count).expect("each part holds a stored sequence");
        self.has_gap |= prior != self.count || sequence - i64::from(event.sequence) != part;
        if file == self.files {
            self.has_gap |= self.in_text || offset.is_some();
            self.files += 1;
        } else if file + 1 != self.files {
            self.has_gap = true;
        }
        self.in_text = offset.is_some();
        Ok(())
    }

    /// Returns the additional physical rows a complete copy will append. A transcript
    /// can declare a missing result, but an archive must never save a partial list.
    pub(super) fn finish(
        self,
        event: &EventEnvelope,
        archive: bool,
    ) -> Result<Option<usize>, SessionLogReadError> {
        if !has_patch_files(&event.payload)
            || (!archive && event.payload.contains_key(PATCH_OUTPUT_PAYLOAD_KEY))
        {
            return Ok(Some(0));
        }
        let files = named_patches(&event.payload)
            .ok()
            .flatten()
            .map_or(0, |files| files.as_slice().len());
        if self.has_gap
            || self.in_text
            || self.files != files
            || self.count == 0
            || self.expected != Some(self.count)
        {
            if !archive {
                return Ok(None);
            }
            return Err(MalformedStoredEventError {
                event_id: event.id.as_str().to_owned(),
                session_id: event.session_id.to_string(),
                sequence: i64::from(event.sequence),
                fault: column_fault::<TextOnly>("patch_file_index", None),
            }
            .into());
        }
        Ok(Some(if archive { self.count } else { 0 }))
    }
}

impl UnloadedBodyEvent {
    /// Rows a fresh append takes. Ordinary message fragments rejoin as one event.
    pub fn append_width(&self) -> usize {
        1 + self.indexed_parts
    }

    /// The declared length where the stored pieces concatenate directly. When
    /// quoting output for the combined body no stored length describes that JSON.
    pub fn content_length(&self) -> Option<u64> {
        if self.combines_output() {
            None
        } else {
            joined_content_length(&self.pieces)
        }
    }

    /// Writes the append representation in bounded frames. Fails on a damaged
    /// stored piece, a database error, or a refusal from the destination.
    pub fn stream(
        &self,
        reader: &Connection,
        mut write: impl FnMut(&str) -> io::Result<()>,
    ) -> Result<(), BodyStreamError> {
        let mut pieces = self.pieces.as_slice();
        if self.combines_output() {
            let (output, files) = pieces
                .split_first()
                .expect("an indexed body has its own row");
            write("{\"output\":\"").map_err(BodyStreamError::Write)?;
            let ControlFlow::Continue(()) = output.stream(reader, |frame| {
                let quoted = serde_json::to_string(frame).map_err(io::Error::from)?;
                write(&quoted[1..quoted.len() - 1])?;
                Ok(ControlFlow::<Infallible>::Continue(()))
            })?;
            write("\",\"files\":[").map_err(BodyStreamError::Write)?;
            pieces = files;
        }
        for piece in pieces {
            let ControlFlow::Continue(()) = piece.stream(reader, |frame| {
                write(frame)?;
                Ok(ControlFlow::<Infallible>::Continue(()))
            })?;
        }
        Ok(())
    }

    fn combines_output(&self) -> bool {
        self.indexed_parts > 0 && self.event.payload.contains_key(PATCH_OUTPUT_PAYLOAD_KEY)
    }
}
