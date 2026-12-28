//! Outbox ownership survives an interrupted upload, an unanswered commit and
//! receipt retirement. Only a committed, unattempted route can still send bytes.

use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_platforms::{EntryIdentity, FileFacts};
use sidekicks_store::data_folder::removal::RunFolderIdentity;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{optional_text_column, text_column};

/// Local identities only. Neither identity nor an absolute path travels with a peer file.
pub struct Snapshot {
    /// A fresh key minted by the sender.
    pub key: ClientUuid,
    /// The receipt allowed to use this selection.
    pub message: QueueItemId,
    /// The session owning the storage, including a terminal alias.
    pub owner: SessionId,
    /// The original private directory and ancestors.
    pub folder: RunFolderIdentity,
    /// The provisional writer before the first byte.
    pub entry: EntryIdentity,
    /// Final facts recorded with acceptance.
    pub published: Option<FileFacts>,
    /// A cleanup claim prevents any later admission.
    pub retiring: bool,
}

impl Snapshot {
    /// Persist the original selection before any file contents. Fails on encoding.
    pub fn reserve(&self) -> Result<WriteStatement, serde_json::Error> {
        Ok(WriteStatement {
            sql: "INSERT INTO session_peer_snapshots (file_key,message_id,owner,folder,entry)
                  VALUES (?,?,?,?,?)"
                .into(),
            bindings: StatementBindings::Positional(vec![
                self.key.as_str().to_owned().into(),
                self.message.to_string().into(),
                self.owner.to_string().into(),
                serde_json::to_string(&self.folder)?.into(),
                serde_json::to_string(&self.entry)?.into(),
            ]),
            expected_row_count: Some(1),
        })
    }

    /// Install final file facts in the receipt transaction or refuse the whole send.
    /// Fails if the local evidence cannot be encoded.
    pub fn publish(&self, facts: FileFacts) -> Result<WriteStatement, serde_json::Error> {
        Ok(WriteStatement {
            sql: "UPDATE session_peer_snapshots SET published=?
                  WHERE file_key=? AND message_id=? AND owner=? AND entry=?
                    AND published IS NULL AND retiring=0"
                .into(),
            bindings: StatementBindings::Positional(vec![
                serde_json::to_string(&facts)?.into(),
                self.key.as_str().to_owned().into(),
                self.message.to_string().into(),
                self.owner.to_string().into(),
                serde_json::to_string(&facts.identity)?.into(),
            ]),
            expected_row_count: Some(1),
        })
    }

    /// Keep the last facts of a partial file before cleanup can rename it.
    /// Fails if the identity cannot be encoded.
    pub fn seal_partial(&self, facts: FileFacts) -> Result<WriteStatement, serde_json::Error> {
        Ok(WriteStatement {
            sql: "UPDATE session_peer_snapshots SET published=?
                  WHERE file_key=? AND entry=? AND published IS NULL AND retiring=1"
                .into(),
            bindings: StatementBindings::Positional(vec![
                serde_json::to_string(&facts)?.into(),
                self.key.as_str().to_owned().into(),
                serde_json::to_string(&facts.identity)?.into(),
            ]),
            expected_row_count: Some(1),
        })
    }

    /// Read only the sender-minted key and its original ownership evidence.
    /// Fail on missing or malformed identity fields or a database error.
    pub fn read(reader: &Connection, key: ClientUuid) -> rusqlite::Result<Option<Self>> {
        let text = key.as_str().to_owned();
        reader
            .prepare_cached(
                "SELECT message_id,owner,folder,entry,published,retiring
               FROM session_peer_snapshots WHERE file_key=?",
            )?
            .query_row([text], |row| {
                Ok(Self {
                    key,
                    message: text_column(row, 0, |id| QueueItemId::new(&id))?,
                    owner: text_column(row, 1, |id| SessionId::new(&id))?,
                    folder: text_column(row, 2, |s| serde_json::from_str(&s))?,
                    entry: text_column(row, 3, |s| serde_json::from_str(&s))?,
                    published: optional_text_column(row, 4, |s| serde_json::from_str(&s))?,
                    retiring: row.get(5)?,
                })
            })
            .optional()
    }
}

// A dropped admission can race the writer. The same transaction which installs
// 'published' inserts the receipt, so a claim can never take a pending send.
const RETIRABLE: &str = "(retiring=1 OR published IS NULL OR NOT EXISTS (
    SELECT 1 FROM session_peer_deliveries d
     WHERE d.message_id=session_peer_snapshots.message_id
       AND d.session_id=session_peer_snapshots.owner AND d.attempted=0 AND d.finished=0))";

/// Seal the selection before touching the file, including on caller cancellation.
pub fn claim(key: &ClientUuid) -> WriteStatement {
    WriteStatement {
        sql: format!(
            "UPDATE session_peer_snapshots SET retiring=1
                      WHERE file_key=? AND {RETIRABLE}"
        )
        .into(),
        bindings: StatementBindings::Positional(vec![key.as_str().to_owned().into()]),
        expected_row_count: None,
    }
}

/// Forget durable removal, or absence verified on a subsequent startup.
pub fn forget(key: &ClientUuid) -> WriteStatement {
    WriteStatement {
        sql: "DELETE FROM session_peer_snapshots WHERE file_key=? AND retiring=1".into(),
        bindings: StatementBindings::Positional(vec![key.as_str().to_owned().into()]),
        expected_row_count: None,
    }
}

/// Read a bounded startup page. Advance past any displaced or unavailable
/// selections so they cannot starve later cleanups. Fail on malformed keys.
pub fn pending(reader: &Connection, after: i64) -> rusqlite::Result<Vec<(i64, ClientUuid)>> {
    reader
        .prepare_cached(&format!(
            "SELECT sequence,file_key FROM session_peer_snapshots
           WHERE sequence>? AND {RETIRABLE} ORDER BY sequence LIMIT 64"
        ))?
        .query_map([after], |row| {
            Ok((row.get(0)?, text_column(row, 1, ClientUuid::new)?))
        })?
        .collect()
}
