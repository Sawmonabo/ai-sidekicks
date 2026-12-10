//! The one record rule for what a provider's file cannot hold: a record is attached to its file by
//! the file's path, is left orphaned with that last path when the file is renamed or deleted outside
//! the app, and is reattached to a picked file only while it is orphaned, or discarded. Nothing is
//! rewritten or dropped silently. The saved agents' table and the skills' records share it.

use std::borrow::Cow;
use std::path::Path;

use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

/// A table of records attached to provider files, each row holding the `id`, `source_path` and
/// `orphaned` columns this rule writes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecordTable {
    /// The table's name.
    pub(crate) table: &'static str,
}

impl RecordTable {
    /// The write leaving `record_id` orphaned at `last_path`, the path its file was last known at.
    /// It matches only the record still attached there, so a record moved or orphaned since is
    /// left as it is.
    pub(crate) fn orphan(self, record_id: &str, last_path: &Path) -> WriteStatement {
        WriteStatement {
            sql: Cow::Owned(format!(
                "UPDATE {} SET orphaned = 1
                  WHERE id = @id AND source_path = @source_path AND orphaned = 0",
                self.table
            )),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", record_id),
                text_binding("@source_path", &last_path.to_string_lossy()),
            ]),
            expected_row_count: None,
        }
    }

    /// The write reattaching orphaned `record_id` to the picked file at `path`. It matches only
    /// while the record is orphaned, so the writer refuses it at its row count otherwise.
    pub(crate) fn reattach(self, record_id: &str, path: &Path) -> WriteStatement {
        WriteStatement {
            sql: Cow::Owned(format!(
                "UPDATE {} SET source_path = @source_path, orphaned = 0
                  WHERE id = @id AND orphaned = 1",
                self.table
            )),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", record_id),
                text_binding("@source_path", &path.to_string_lossy()),
            ]),
            expected_row_count: Some(1),
        }
    }
}
