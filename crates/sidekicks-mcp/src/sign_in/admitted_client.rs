//! Which sign-in client each MCP server admitted, one row per server, kept under its keyed digest
//! however many bindings or providers name it: the provider whose own client a completed provider
//! flow signed in with, and the mark that the daemon's own client's attempt did not finish (it ran
//! out, the daemon stopped, or the server sent the browser back with an error), which outlives a
//! restart so the next press goes to a provider's flow, and which clears where no provider's flow
//! admits the server or one ends without a sign-in. Neither is a credential, and a sign-out keeps
//! the row.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};
use sidekicks_store::database::stored_column::optional_text_column;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};

use crate::sign_in::address_digest::ServerAddressDigest;

/// The statements the store's reads run: the server's row.
pub const MCP_ADMITTED_CLIENT_STATEMENT_CAPACITY: usize = 1;

const SELECT_ADMITTED_CLIENT_SQL: &str =
    "SELECT admitted_oauth_client, own_client_unfinished_at IS NOT NULL
  FROM mcp_server_admitted_clients WHERE server_address_digest = @server_address_digest";

// A provider's completed flow settles which client the server admits, so the mark goes.
const RECORD_ADMITTED_PROVIDER_SQL: &str = "INSERT INTO mcp_server_admitted_clients
    (server_address_digest, admitted_oauth_client, own_client_unfinished_at)
  VALUES (@server_address_digest, @provider, NULL)
  ON CONFLICT (server_address_digest) DO UPDATE SET
    admitted_oauth_client = excluded.admitted_oauth_client,
    own_client_unfinished_at = NULL";

// No provider's flow admitted the server, so the daemon's own client is the one to try again: a
// row that held only the mark goes, since a row holds a provider or the mark.
const DELETE_OWN_CLIENT_UNFINISHED_ONLY_SQL: &str = "DELETE FROM mcp_server_admitted_clients
  WHERE server_address_digest = @server_address_digest AND admitted_oauth_client IS NULL";
const CLEAR_OWN_CLIENT_UNFINISHED_SQL: &str = "UPDATE mcp_server_admitted_clients
  SET own_client_unfinished_at = NULL WHERE server_address_digest = @server_address_digest";

// The mark keeps any provider the server admitted before.
static MARK_OWN_CLIENT_UNFINISHED_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO mcp_server_admitted_clients (server_address_digest, own_client_unfinished_at)
  VALUES (@server_address_digest, {DATABASE_NOW_SQL})
  ON CONFLICT (server_address_digest) DO UPDATE SET
    own_client_unfinished_at = excluded.own_client_unfinished_at"
    )
});

/// What is known of the client a server admits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdmittedClient {
    /// The provider whose own client the server admitted, once that provider's flow completed.
    pub(crate) provider: Option<ProviderId>,
    /// Whether the daemon's own client's last attempt did not finish.
    pub(crate) is_own_client_unfinished: bool,
}

/// Why a server's admitted client was not read or recorded; a refused record keeps nothing.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AdmittedClientError {
    /// The writer did not keep the row.
    #[error("the MCP server's admitted client was not recorded")]
    Write(#[from] WriteError),
    /// SQLite refused the read, or a stored value did not read as its type.
    #[error("a read of an MCP server's admitted client failed")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's blocking task did not
    /// finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

// A stored admitted client that is not a provider id.
#[derive(Debug, thiserror::Error)]
#[error("a stored admitted client is not a provider id")]
struct StoredProviderIdInvalid;

/// Holds each server's admitted client in `mcp_server_admitted_clients`, reading through the
/// daemon's read pool and writing through its writer, keyed by the server's digest.
pub struct AdmittedClientStore {
    pool: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
}

impl AdmittedClientStore {
    /// The store reading through `pool` and writing through `writer`.
    pub fn new(pool: Arc<DatabaseReadPool>, writer: Arc<DatabaseWriter>) -> Self {
        Self { pool, writer }
    }

    /// What is known of the client the server `server` names admits, or `None` when nothing is.
    /// Fails with [`AdmittedClientError::Database`] or [`AdmittedClientError::Pool`] when the
    /// read does.
    pub(crate) async fn read(
        &self,
        server: &ServerAddressDigest,
    ) -> Result<Option<AdmittedClient>, AdmittedClientError> {
        let server = server.as_str().to_owned();
        self.pool
            .read(ReadLength::Short, move |connection| {
                let admitted_client = connection
                    .prepare_cached(SELECT_ADMITTED_CLIENT_SQL)?
                    .query_row(named_params! {"@server_address_digest": server}, |row| {
                        Ok(AdmittedClient {
                            provider: optional_text_column(row, 0, |text| {
                                ProviderId::new(text).ok_or(StoredProviderIdInvalid)
                            })?,
                            is_own_client_unfinished: row.get(1)?,
                        })
                    })
                    .optional()?;
                Ok(admitted_client)
            })
            .await
    }

    /// Records that the server `server` names admitted `provider`'s own client, once that
    /// provider's flow completed, and clears the own client's mark. Fails with
    /// [`AdmittedClientError::Write`] when the write is not kept.
    pub(crate) async fn record_admitted_provider(
        &self,
        server: &ServerAddressDigest,
        provider: &ProviderId,
    ) -> Result<(), AdmittedClientError> {
        self.write(
            RECORD_ADMITTED_PROVIDER_SQL,
            vec![
                text_binding("@server_address_digest", server.as_str()),
                text_binding("@provider", provider.as_str()),
            ],
        )
        .await
    }

    /// Marks that the daemon's own client's attempt at the server `server` names did not finish.
    /// Fails with [`AdmittedClientError::Write`] when the write is not kept.
    pub(crate) async fn mark_own_client_unfinished(
        &self,
        server: &ServerAddressDigest,
    ) -> Result<(), AdmittedClientError> {
        self.write(
            MARK_OWN_CLIENT_UNFINISHED_SQL.as_str(),
            vec![text_binding("@server_address_digest", server.as_str())],
        )
        .await
    }

    /// Clears the mark that the daemon's own client did not finish at the server `server` names,
    /// once no provider's flow admits the server or one ended without a sign-in.
    /// A row that held only the mark is removed. Fails with [`AdmittedClientError::Write`] when
    /// the write is not kept.
    pub(crate) async fn clear_own_client_unfinished(
        &self,
        server: &ServerAddressDigest,
    ) -> Result<(), AdmittedClientError> {
        let bindings = vec![text_binding("@server_address_digest", server.as_str())];
        self.writer
            .write(vec![
                WriteStatement {
                    sql: Cow::Borrowed(DELETE_OWN_CLIENT_UNFINISHED_ONLY_SQL),
                    bindings: StatementBindings::Named(bindings.clone()),
                    expected_row_count: None,
                },
                WriteStatement {
                    sql: Cow::Borrowed(CLEAR_OWN_CLIENT_UNFINISHED_SQL),
                    bindings: StatementBindings::Named(bindings),
                    expected_row_count: None,
                },
            ])
            .await?;
        Ok(())
    }

    async fn write(
        &self,
        sql: &'static str,
        bindings: Vec<(Cow<'static, str>, rusqlite::types::Value)>,
    ) -> Result<(), AdmittedClientError> {
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(sql),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: None,
            }])
            .await?;
        Ok(())
    }
}
