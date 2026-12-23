//! Host identities belong to drafts until the session event retires them. A failed settlement
//! leaves the identities in place for the next submission, including after a daemon restart.

use std::borrow::Cow;

use sidekicks_contracts::review_note::ReviewNoteId;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_workspace::git::process::hosting::{HostDraft, HostingError, ReviewJournal};

use super::{HeldReview, write_while_session_exists};

impl ReviewJournal for HeldReview<'_> {
    fn pending(&self) -> &[(ReviewNoteId, HostDraft)] {
        &self.pending
    }

    async fn remember(&self, drafts: &[(ReviewNoteId, HostDraft)]) -> Result<(), HostingError> {
        let rows: Vec<_> = drafts
            .iter()
            .map(|(note, draft)| (note, (&self.request_url, draft)))
            .collect();
        self.write_publications(WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE session_review_notes SET publication=json_extract(d.value, '$[1]')
                 FROM json_each(@drafts) d
                 WHERE session_id=@sessionId AND note_id=json_extract(d.value, '$[0]')
                   AND sent=0 AND publication IS NULL",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.hold.key().text().as_str()),
                json_list_binding("@drafts", &rows),
            ]),
            expected_row_count: Some(rows.len()),
        })
        .await
    }

    async fn release(&self, notes: &[ReviewNoteId]) -> Result<(), HostingError> {
        self.write_publications(WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE session_review_notes SET publication=NULL
                 WHERE session_id=@sessionId AND sent=0
                   AND note_id IN (SELECT value FROM json_each(@ids))",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@sessionId", self.hold.key().text().as_str()),
                json_list_binding("@ids", &notes),
            ]),
            expected_row_count: Some(notes.len()),
        })
        .await
    }
}

impl HeldReview<'_> {
    async fn write_publications(&self, change: WriteStatement) -> Result<(), HostingError> {
        if change.expected_row_count != Some(0) {
            write_while_session_exists(&self.store.writer, self.hold.key(), change)
                .await
                .map_err(|error| HostingError::Journal(Box::new(error)))?;
        }
        Ok(())
    }
}
