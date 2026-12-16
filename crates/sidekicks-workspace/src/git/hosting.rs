//! Registered hosts outside the hosting tools' public services. Review and Settings use the
//! same row, including the kind the signed-in tool confirmed.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension as _, Row};
use sidekicks_contracts::git::hosting::{GitHost, GitHostKind, GitHostName};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{StoredJsonFault, returned_parsed, text_column};
use sidekicks_store::database::writer::DatabaseWriter;
use url::Host;

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// The canonical key for a bare host name. No scheme, port, path or CLI option is a host.
pub fn canonical_name(input: &str) -> Option<GitHostName> {
    let Host::Domain(domain) = Host::parse(input.trim()).ok()? else {
        return None;
    };
    let domain = domain.strip_suffix('.').unwrap_or(&domain);
    if domain.split('.').any(|label| {
        label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }) {
        return None;
    }
    GitHostName::new(domain.to_owned()).ok()
}

/// The tool that answered for a self-hosted remote, absent until the person registers the host.
pub fn read_kind(reader: &Connection, host: &str) -> rusqlite::Result<Option<GitHostKind>> {
    Ok(find(reader, host)?.map(|record| record.kind))
}

/// The existing registration, so repeated adds don't require another sign-in.
pub fn find(reader: &Connection, host: &str) -> rusqlite::Result<Option<GitHost>> {
    reader
        .prepare_cached("SELECT record_json FROM git_hosts WHERE host=?")?
        .query_row([host], read_record)
        .optional()
}

/// Registered hosts in domain order, for the machine's settings.
pub fn list(reader: &Connection) -> rusqlite::Result<Vec<GitHost>> {
    reader
        .prepare_cached("SELECT record_json FROM git_hosts ORDER BY host")?
        .query_map([], read_record)?
        .collect()
}

fn read_record(row: &Row<'_>) -> rusqlite::Result<GitHost> {
    text_column(row, 0, |record| parse(&record))
}

fn parse(record: &str) -> Result<GitHost, StoredJsonFault> {
    serde_json::from_str(record).map_err(StoredJsonFault::from)
}

/// Insert and read the winner in one writer transaction. Concurrent registrations keep the
/// original tool and timestamp.
pub async fn register(writer: &DatabaseWriter, host: &GitHost) -> Result<GitHost, Failure> {
    let record = serde_json::to_string(host)?;
    let written=writer.write(vec![
        WriteStatement {
            sql:Cow::Borrowed("INSERT INTO git_hosts(record_json) VALUES (@record) ON CONFLICT(host) DO NOTHING"),
            bindings:StatementBindings::Named(vec![text_binding("@record",&record)]),
            expected_row_count:None,
        },
        WriteStatement {
            sql:Cow::Borrowed("SELECT record_json FROM git_hosts WHERE host=@host"),
            bindings:StatementBindings::Named(vec![text_binding("@host",host.host.as_str())]),
            expected_row_count:Some(1),
        },
    ]).await?;
    Ok(returned_parsed(&written[1].rows[0], 0, parse)?)
}

/// Forget a registration without touching either tool's credentials.
pub async fn remove(writer: &DatabaseWriter, host: &GitHostName) -> Result<bool, Failure> {
    let written = writer
        .write(vec![WriteStatement {
            sql: Cow::Borrowed("DELETE FROM git_hosts WHERE host=@host"),
            bindings: StatementBindings::Named(vec![text_binding("@host", host.as_str())]),
            expected_row_count: None,
        }])
        .await?;
    Ok(written[0].row_count == 1)
}
