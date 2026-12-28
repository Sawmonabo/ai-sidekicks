//! The binding store: each MCP server binding's governance row, keyed by the binding's whole
//! identity, written when a binding is first observed and read with its switch and tool overrides,
//! and the canonical address its whole address last read as.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use rusqlite::named_params;
use rusqlite::types::Value as SqliteValue;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_contracts::mcp::server::requests::McpToolOverrideApplication;
use sidekicks_contracts::mcp::server::{
    McpBindingScope, McpServerBindingId, McpServerBindingRef, McpServerName, McpToolName,
};
use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_contracts::plugin::PluginToken;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::stream::latest_value::{KeyedLatestValueFeed, KeyedLatestValueOutlet};
use sidekicks_provider::driver::mcp_server::write::McpToolBaseline;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};
use sidekicks_store::database::stored_column::{
    StoredJsonFault, closed_word, optional_text_column, text_column, unsigned_integer_column,
};
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};

use crate::sign_in::address_digest::ServerAddressDigest;

/// The distinct statements the binding store keeps prepared on each read connection.
pub const MCP_BINDING_STORE_STATEMENT_CAPACITY: usize = 6;

/// The scopes of a server the provider brings itself, a connector and an organization's server,
/// whose per-project switch the daemon keeps in `mcp_project_server_switches`.
pub(crate) const PROJECT_SWITCH_SCOPES: [McpBindingScope; 2] =
    [McpBindingScope::Connector, McpBindingScope::Managed];

// The pending receipt protects a new secret before the provider writes it. A refused or
// unlanded write leaves the previous binding untouched, even for a first declaration.
static PROVIDER_BINDINGS_SQL: &str = "WITH pending AS (
       SELECT DISTINCT scope, scope_ref, scope_place, server_name, has_secret_args
       FROM mcp_mutation_receipts
       WHERE provider = @provider AND response_json IS NULL AND has_secret_args = 1
     ), saved AS (
       SELECT scope, scope_ref, scope_place, server_name, enabled_override,
              native_tool_baseline_json, has_secret_args, last_declared_address_digest
       FROM mcp_server_bindings WHERE provider = @provider
     )
     SELECT scope, scope_ref, scope_place, server_name, enabled_override,
            native_tool_baseline_json, coalesce(pending.has_secret_args, saved.has_secret_args),
            saved.last_declared_address_digest
     FROM saved FULL JOIN pending USING (scope, scope_ref, scope_place, server_name)
     ORDER BY scope, scope_ref, scope_place, server_name";

static PROVIDER_LAST_DECLARED_DIGESTS_SQL: &str =
    "SELECT scope, scope_ref, scope_place, server_name, last_declared_address_digest
  FROM mcp_server_bindings
  WHERE provider = @provider AND last_declared_address_digest IS NOT NULL";

static PROVIDER_TOOL_OVERRIDES_SQL: &str =
    "SELECT scope, scope_ref, scope_place, server_name, tool_name, enabled, approval_mode,
    idempotency_class
  FROM mcp_tool_overrides
  WHERE provider = @provider
  ORDER BY scope, scope_ref, scope_place, server_name, tool_name";

static PROVIDER_PROJECT_SWITCHES_SQL: &str =
    "SELECT scope, scope_ref, scope_place, server_name, project_id
  FROM mcp_project_server_switches
  WHERE provider = @provider
  ORDER BY scope, scope_ref, scope_place, server_name, project_id";

// A row already present is left as it is, its switch and baseline kept.
static RECORD_BINDING_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO mcp_server_bindings
  (provider, scope, scope_ref, scope_place, server_name, enabled_override, first_observed_at,
    updated_at)
  VALUES (@provider, @scope, @scope_ref, @scope_place, @server_name, @enabled,
    {DATABASE_NOW_SQL}, {DATABASE_NOW_SQL})
  ON CONFLICT (provider, scope, scope_ref, scope_place, server_name) DO UPDATE
    SET enabled_override = excluded.enabled_override, updated_at = excluded.updated_at
    WHERE excluded.enabled_override IS NOT NULL"
    )
});

// The binding's tool overrides and per-project switches go with it, by their foreign keys.
static REMOVE_BINDING_SQL: &str = "DELETE FROM mcp_server_bindings
  WHERE provider = @provider AND scope = @scope AND scope_ref = @scope_ref
    AND scope_place = @scope_place AND server_name = @server_name";

static ENABLED_OVERRIDE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO mcp_server_bindings
  (provider, scope, scope_ref, scope_place, server_name, enabled_override, first_observed_at,
    updated_at)
  VALUES (@provider, @scope, @scope_ref, @scope_place, @server_name, @enabled,
    {DATABASE_NOW_SQL}, {DATABASE_NOW_SQL})
  ON CONFLICT (provider, scope, scope_ref, scope_place, server_name) DO UPDATE
    SET enabled_override = excluded.enabled_override, updated_at = excluded.updated_at"
    )
});

static LAST_DECLARED_DIGEST_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO mcp_server_bindings
  (provider, scope, scope_ref, scope_place, server_name, last_declared_address_digest,
    first_observed_at, updated_at)
  VALUES (@provider, @scope, @scope_ref, @scope_place, @server_name, @digest,
    {DATABASE_NOW_SQL}, {DATABASE_NOW_SQL})
  ON CONFLICT (provider, scope, scope_ref, scope_place, server_name) DO UPDATE
    SET last_declared_address_digest = excluded.last_declared_address_digest,
      updated_at = excluded.updated_at"
    )
});

// Every binding that last read as a moved sign-in's old digest reads as its new one.
const MOVE_LAST_DECLARED_DIGEST_SQL: &str = "UPDATE mcp_server_bindings
  SET last_declared_address_digest = @new_digest
  WHERE last_declared_address_digest = @old_digest";

// A server already switched off for the project keeps its row.
static SWITCH_OFF_IN_PROJECT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "INSERT INTO mcp_project_server_switches
  (provider, scope, scope_ref, scope_place, server_name, project_id, updated_at)
  VALUES (@provider, @scope, @scope_ref, @scope_place, @server_name, @project_id,
    {DATABASE_NOW_SQL})
  ON CONFLICT DO NOTHING"
    )
});

static SWITCH_ON_IN_PROJECT_SQL: &str = "DELETE FROM mcp_project_server_switches
  WHERE provider = @provider AND scope = @scope AND scope_ref = @scope_ref
    AND scope_place = @scope_place AND server_name = @server_name
    AND project_id = @project_id";

/// A binding's whole identity as the store keys it: provider, scope, the scope's reference and the
/// distribution a project root is in (each `''` where the scope has none), and the server's name.
/// One path in two distributions is two keys, and same-named servers in two scopes stay two keys.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct McpBindingKey {
    /// The provider's id.
    pub(crate) provider: ProviderId,
    /// The binding's scope.
    pub(crate) scope: McpBindingScope,
    /// The project root, the plugin's name or the provider account's id; `''` for `user` and
    /// `managed`.
    pub(crate) scope_ref: String,
    /// The WSL 2 distribution a `project` or `local` root is in; `''` elsewhere.
    pub(crate) scope_place: String,
    /// The server's name.
    pub(crate) server_name: McpServerName,
}

/// Why the binding store did not write a binding's row or answer a read.
#[derive(Debug, thiserror::Error)]
pub enum McpBindingStoreError {
    /// The row's write failed.
    #[error("the MCP binding's row could not be written")]
    Write(#[source] WriteError),
    /// SQLite refused the read, or a stored column does not read as its type.
    #[error("the MCP binding rows could not be read")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's task did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

/// A stored distribution that is not a WSL distribution's name.
#[derive(Debug, thiserror::Error)]
#[error("a stored distribution is not a WSL distribution's name")]
struct StoredDistroNameFault;

/// What the store keeps for one binding: the daemon's switch, the person's tool overrides and the
/// projects the daemon's per-project switch keeps it out of.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct McpStoredBinding {
    /// The address sign-out can still reach when policy changes.
    pub(crate) last_declared_address_digest: Option<ServerAddressDigest>,
    /// The original tool fields while the declaration holds native overrides.
    pub(crate) native_tool_baseline: Option<McpToolBaseline>,
    /// Whether to withhold the argument list on reads.
    pub(crate) has_secret_args: bool,
    /// The daemon's switch over the binding; `None` where the provider's own value stands.
    pub(crate) enabled_override: Option<bool>,
    /// The tool overrides, in tool-name order.
    pub(crate) tool_overrides: Vec<McpToolOverride>,
    /// The projects a server the provider brings itself is switched off for, in id order.
    pub(crate) switched_off_in: Vec<ProjectId>,
}

/// What the store keeps for one provider's bindings.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct McpStoredBindings {
    /// Advances before secret arguments can reach a provider, even during a short-lived change.
    pub(crate) secret_revision: u64,
    /// Each binding with a row, by its key.
    pub(crate) bindings: HashMap<McpBindingKey, McpStoredBinding>,
}

/// What to show in a landed change's answer before the receipt and rows commit together.
#[derive(Clone, Copy, Debug)]
pub(crate) struct McpBindingLanding<'a> {
    /// The binding the change is for.
    pub(crate) binding: &'a McpServerBindingRef,
    /// One tool's replacement override and native baseline.
    pub(crate) tool_change: Option<&'a McpToolChange>,
    /// Whether a replacement argument list is write-only.
    pub(crate) has_secret_args: Option<bool>,
}

/// A full replacement of one tool's override, recoverable after a native write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct McpToolChange {
    /// The replacement. Clearing the last facet leaves only the tool name.
    pub(crate) tool: McpToolOverride,
    /// The original native fields while any override needs them.
    pub(crate) baseline: Option<McpToolBaseline>,
    /// The grades of the facets this request touched.
    pub(crate) applied: McpToolOverrideApplication,
}

/// Writes the bindings' governance rows and reads them back.
#[derive(Clone)]
pub struct McpBindingStore {
    /// The writer every row goes through.
    writer: Arc<DatabaseWriter>,
    /// The read pool every read borrows a connection from.
    reads: Arc<DatabaseReadPool>,
}

impl McpBindingStore {
    /// A store writing through `writer` and reading on `reads`.
    pub fn new(writer: Arc<DatabaseWriter>, reads: Arc<DatabaseReadPool>) -> Self {
        Self { writer, reads }
    }

    /// The private declarations available to this provider. Fails as a stored row cannot be read.
    pub(crate) async fn private_bindings(
        &self,
        provider: &ProviderId,
    ) -> Result<Vec<McpServerBindingRef>, McpBindingStoreError> {
        let provider = provider.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(
                    "SELECT scope_ref,scope_place,server_name
                FROM mcp_server_bindings WHERE provider=?1 AND private_entry IS NOT NULL
                ORDER BY scope_ref,scope_place,server_name",
                )?;
                let rows = statement.query_map([provider.as_str()], |row| {
                    Ok(McpServerBindingRef::Local {
                        provider: provider.clone(),
                        scope_ref: text_column(row, 0, FilesystemPath::new)?,
                        place: text_column(row, 1, read_place)?,
                        server_name: text_column(row, 2, McpServerName::new)?,
                    })
                })?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .await
    }

    /// Reads every row `provider`'s bindings hold: each binding's switch, its tool overrides, the
    /// projects it is switched off for, in one short read. Fails with
    /// [`McpBindingStoreError::Database`] or [`McpBindingStoreError::Pool`] as the read fails.
    pub(crate) async fn read_provider_bindings(
        &self,
        provider: &ProviderId,
    ) -> Result<McpStoredBindings, McpBindingStoreError> {
        let provider = provider.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let snapshot = connection.unchecked_transaction()?;
                let secret_revision = snapshot
                    .prepare_cached(
                        "SELECT coalesce((SELECT revision FROM mcp_secret_revisions \
                         WHERE provider=?1), 0)",
                    )?
                    .query_row([provider.as_str()], |row| unsigned_integer_column(row, 0))?;
                let mut stored = McpStoredBindings {
                    secret_revision,
                    bindings: HashMap::new(),
                };
                let mut statement = snapshot.prepare_cached(PROVIDER_BINDINGS_SQL)?;
                let mut rows = statement.query(named_params! { "@provider": provider.as_str() })?;
                while let Some(row) = rows.next()? {
                    let key = read_key(&provider, row)?;
                    let binding = McpStoredBinding {
                        enabled_override: row.get(4)?,
                        native_tool_baseline: optional_text_column(row, 5, |text| {
                            serde_json::from_str(&text).map_err(StoredJsonFault::from)
                        })?,
                        has_secret_args: row.get(6)?,
                        last_declared_address_digest: row
                            .get::<_, Option<String>>(7)?
                            .map(ServerAddressDigest::from_stored),
                        ..McpStoredBinding::default()
                    };
                    stored.bindings.insert(key, binding);
                }
                let mut statement = snapshot.prepare_cached(PROVIDER_TOOL_OVERRIDES_SQL)?;
                let mut rows = statement.query(named_params! { "@provider": provider.as_str() })?;
                while let Some(row) = rows.next()? {
                    let tool_override = McpToolOverride {
                        tool_name: text_column(row, 4, McpToolName::new)?,
                        enabled: row.get(5)?,
                        approval_mode: optional_text_column(row, 6, closed_word)?,
                        idempotency_class: optional_text_column(row, 7, closed_word)?,
                    };
                    // Every override row has its binding's row, which its foreign key holds.
                    stored
                        .bindings
                        .entry(read_key(&provider, row)?)
                        .or_default()
                        .tool_overrides
                        .push(tool_override);
                }
                let mut statement = snapshot.prepare_cached(PROVIDER_PROJECT_SWITCHES_SQL)?;
                let mut rows = statement.query(named_params! { "@provider": provider.as_str() })?;
                while let Some(row) = rows.next()? {
                    let project_id = text_column(row, 4, |text| ProjectId::new(&text))?;
                    // Every switch row has its binding's row, which its foreign key holds.
                    stored
                        .bindings
                        .entry(read_key(&provider, row)?)
                        .or_default()
                        .switched_off_in
                        .push(project_id);
                }
                Ok(stored)
            })
            .await
    }

    /// The digest of the address each of `provider`'s bindings last read as, for each binding one
    /// has read for, in one short read. Fails with [`McpBindingStoreError::Database`] or
    /// [`McpBindingStoreError::Pool`] as the read fails.
    pub(crate) async fn read_last_declared_digests(
        &self,
        provider: &ProviderId,
    ) -> Result<HashMap<McpBindingKey, ServerAddressDigest>, McpBindingStoreError> {
        let provider = provider.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut digests = HashMap::new();
                let mut statement =
                    connection.prepare_cached(PROVIDER_LAST_DECLARED_DIGESTS_SQL)?;
                let mut rows = statement.query(named_params! { "@provider": provider.as_str() })?;
                while let Some(row) = rows.next()? {
                    digests.insert(
                        read_key(&provider, row)?,
                        ServerAddressDigest::from_stored(row.get(4)?),
                    );
                }
                Ok(digests)
            })
            .await
    }

    /// Records `digest` as the digest of the address `binding` last read as, writing the binding's
    /// row where it has none. Fails with [`McpBindingStoreError::Write`] as the write fails.
    pub(crate) async fn record_last_declared_digest(
        &self,
        binding: &McpServerBindingRef,
        digest: &ServerAddressDigest,
    ) -> Result<(), McpBindingStoreError> {
        let mut bindings = key_bindings(&McpBindingKey::of(binding));
        bindings.push(text_binding("@digest", digest.as_str()));
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(LAST_DECLARED_DIGEST_SQL.as_str()),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: Some(1),
            }])
            .await
            .map_err(McpBindingStoreError::Write)?;
        Ok(())
    }

    /// Records `binding`'s row the first time it is observed; a binding that already has a row
    /// keeps it untouched. Fails with [`McpBindingStoreError::Write`] as the write fails.
    pub(crate) async fn record_first_observation(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<(), McpBindingStoreError> {
        self.writer
            .write(vec![record_binding_statement(
                &McpBindingKey::of(binding),
                None,
            )])
            .await
            .map_err(McpBindingStoreError::Write)?;
        Ok(())
    }
}

impl McpBindingKey {
    /// The key of `binding`.
    pub(crate) fn of(binding: &McpServerBindingRef) -> Self {
        let place_text = |place: Option<&WslPlace>| {
            place.map_or_else(String::new, |place| place.distro.as_str().to_owned())
        };
        let (provider, scope, scope_ref, scope_place, server_name) = match binding {
            McpServerBindingRef::User {
                provider,
                server_name,
            } => (
                provider,
                McpBindingScope::User,
                String::new(),
                String::new(),
                server_name,
            ),
            McpServerBindingRef::Project {
                provider,
                scope_ref,
                place,
                server_name,
            } => (
                provider,
                McpBindingScope::Project,
                scope_ref.as_str().to_owned(),
                place_text(place.as_ref()),
                server_name,
            ),
            McpServerBindingRef::Local {
                provider,
                scope_ref,
                place,
                server_name,
            } => (
                provider,
                McpBindingScope::Local,
                scope_ref.as_str().to_owned(),
                place_text(place.as_ref()),
                server_name,
            ),
            McpServerBindingRef::Plugin {
                provider,
                scope_ref,
                server_name,
            } => (
                provider,
                McpBindingScope::Plugin,
                scope_ref.as_str().to_owned(),
                String::new(),
                server_name,
            ),
            McpServerBindingRef::Connector {
                provider,
                scope_ref,
                server_name,
            } => (
                provider,
                McpBindingScope::Connector,
                scope_ref.as_str().to_owned(),
                String::new(),
                server_name,
            ),
            McpServerBindingRef::Managed {
                provider,
                server_name,
            } => (
                provider,
                McpBindingScope::Managed,
                String::new(),
                String::new(),
                server_name,
            ),
        };
        Self {
            provider: provider.clone(),
            scope,
            scope_ref,
            scope_place,
            server_name: server_name.clone(),
        }
    }

    /// The binding the key names, rebuilt from its parts; `None` where a stored part is no longer a
    /// valid path, distribution, plugin name or account id.
    pub(crate) fn binding_ref(&self) -> Option<McpServerBindingRef> {
        let provider = self.provider.clone();
        let server_name = self.server_name.clone();
        let root = || FilesystemPath::new(self.scope_ref.clone()).ok();
        let place = || read_place(self.scope_place.clone()).ok();
        Some(match self.scope {
            McpBindingScope::User => McpServerBindingRef::User {
                provider,
                server_name,
            },
            McpBindingScope::Project => McpServerBindingRef::Project {
                provider,
                scope_ref: root()?,
                place: place()?,
                server_name,
            },
            McpBindingScope::Local => McpServerBindingRef::Local {
                provider,
                scope_ref: root()?,
                place: place()?,
                server_name,
            },
            McpBindingScope::Plugin => McpServerBindingRef::Plugin {
                provider,
                scope_ref: PluginToken::new(self.scope_ref.clone()).ok()?,
                server_name,
            },
            McpBindingScope::Connector => McpServerBindingRef::Connector {
                provider,
                scope_ref: ProviderAccountId::new(self.scope_ref.clone())?,
                server_name,
            },
            McpBindingScope::Managed => McpServerBindingRef::Managed {
                provider,
                server_name,
            },
        })
    }

    /// The binding's id on the wire: the lowercase hex of a `blake3` hash over the key's parts,
    /// each after its length so no two keys share one, holding no path and the same in every run.
    pub(crate) fn server_binding_id(&self) -> McpServerBindingId {
        let mut hasher = blake3::Hasher::new();
        for part in [
            self.provider.as_str(),
            <&'static str>::from(self.scope),
            &self.scope_ref,
            &self.scope_place,
            self.server_name.as_str(),
        ] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        McpServerBindingId::new(hasher.finalize().to_hex().to_string())
            .expect("a blake3 hash's hex is 64 lowercase hex digits")
    }
}

impl McpStoredBindings {
    /// Lays `landing`'s row over what the store keeps, as [`record_binding_statement`] writes it,
    /// so a read made before that statement commits reads the binding as it will stand.
    pub(crate) fn record(&mut self, landing: &McpBindingLanding<'_>) {
        let stored = self
            .bindings
            .entry(McpBindingKey::of(landing.binding))
            .or_default();
        if let Some(change) = landing.tool_change {
            change.apply(&mut stored.tool_overrides);
            stored.native_tool_baseline.clone_from(&change.baseline);
        }
        if let Some(has_secret_args) = landing.has_secret_args {
            stored.has_secret_args = has_secret_args;
        }
    }
}

impl McpToolChange {
    fn clears_tool(&self) -> bool {
        self.tool.enabled.is_none()
            && self.tool.approval_mode.is_none()
            && self.tool.idempotency_class.is_none()
    }

    /// Replaces the touched tool only. The last cleared facet removes its row.
    pub(crate) fn apply(&self, overrides: &mut Vec<McpToolOverride>) {
        overrides.retain(|tool| tool.tool_name != self.tool.tool_name);
        if !self.clears_tool() {
            overrides.push(self.tool.clone());
            overrides.sort_by(|left, right| left.tool_name.cmp(&right.tool_name));
        }
    }

    /// The binding, its native baseline and this tool's facets, written with the receipt.
    pub(crate) fn statements(&self, key: &McpBindingKey) -> Vec<WriteStatement> {
        let mut bindings = key_bindings(key);
        bindings.push((
            Cow::Borrowed("@baseline"),
            SqliteValue::from(self.baseline.as_ref().map(|baseline| {
                serde_json::to_string(baseline).expect("native tool fields write as JSON")
            })),
        ));
        let baseline=WriteStatement{
            sql:Cow::Owned(format!("UPDATE mcp_server_bindings SET native_tool_baseline_json=@baseline,updated_at={DATABASE_NOW_SQL}
                    WHERE provider=@provider AND scope=@scope AND scope_ref=@scope_ref AND
                        scope_place=@scope_place AND server_name=@server_name")),
            bindings:StatementBindings::Named(bindings),
            expected_row_count:Some(1),
        };
        let mut bindings = key_bindings(key);
        bindings.push(text_binding("@tool_name", self.tool.tool_name.as_str()));
        let sql = if self.clears_tool() {
            Cow::Borrowed(
                "DELETE FROM mcp_tool_overrides WHERE provider=@provider AND scope=@scope
                AND scope_ref=@scope_ref AND scope_place=@scope_place
                AND server_name=@server_name AND tool_name=@tool_name",
            )
        } else {
            bindings.push((
                Cow::Borrowed("@enabled"),
                SqliteValue::from(self.tool.enabled),
            ));
            bindings.push((
                Cow::Borrowed("@approval"),
                SqliteValue::from(
                    self.tool
                        .approval_mode
                        .map(|mode| String::from(<&'static str>::from(mode))),
                ),
            ));
            bindings.push((
                Cow::Borrowed("@class"),
                SqliteValue::from(
                    self.tool
                        .idempotency_class
                        .map(|class| String::from(<&'static str>::from(class))),
                ),
            ));
            Cow::Owned(format!(
                "INSERT INTO mcp_tool_overrides
              (provider,scope,scope_ref,scope_place,server_name,tool_name,enabled,approval_mode,
                idempotency_class,created_at,updated_at)
              VALUES(@provider,@scope,@scope_ref,@scope_place,@server_name,@tool_name,
                @enabled,@approval,@class,{DATABASE_NOW_SQL},{DATABASE_NOW_SQL})
              ON CONFLICT(provider,scope,scope_ref,scope_place,server_name,tool_name)
              DO UPDATE SET enabled=excluded.enabled,approval_mode=excluded.approval_mode,
                idempotency_class=excluded.idempotency_class,updated_at=excluded.updated_at"
            ))
        };
        vec![
            record_binding_statement(key, None),
            baseline,
            WriteStatement {
                sql,
                bindings: StatementBindings::Named(bindings),
                expected_row_count: None,
            },
        ]
    }
}

/// Saves the new argument visibility in the same transaction that settles the receipt.
pub(crate) fn secret_args_statement(key: &McpBindingKey, has_secret_args: bool) -> WriteStatement {
    let mut bindings = key_bindings(key);
    bindings.push((Cow::Borrowed("@secret"), SqliteValue::from(has_secret_args)));
    WriteStatement{
        sql:Cow::Owned(format!("INSERT INTO mcp_server_bindings
            (provider,scope,scope_ref,scope_place,server_name,has_secret_args,first_observed_at,updated_at)
            VALUES(@provider,@scope,@scope_ref,@scope_place,@server_name,@secret,{DATABASE_NOW_SQL},{DATABASE_NOW_SQL})
            ON CONFLICT(provider,scope,scope_ref,scope_place,server_name) DO UPDATE
            SET has_secret_args=excluded.has_secret_args,updated_at=excluded.updated_at")),
        bindings:StatementBindings::Named(bindings),
        expected_row_count:Some(1)
    }
}

/// The statement that writes `key`'s binding row where it has none, with the daemon's switch set
/// to `enabled_override`; a row already there takes `enabled_override` where it is set and keeps
/// its switch where it is `None`.
pub(crate) fn record_binding_statement(
    key: &McpBindingKey,
    enabled_override: Option<bool>,
) -> WriteStatement {
    let mut bindings = key_bindings(key);
    bindings.push((
        Cow::Borrowed("@enabled"),
        SqliteValue::from(enabled_override),
    ));
    WriteStatement {
        sql: Cow::Borrowed(RECORD_BINDING_SQL.as_str()),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: None,
    }
}

/// The statement that deletes `key`'s binding row, its tool overrides and per-project switches
/// with it; a binding with no row deletes nothing and is not refused.
pub(crate) fn remove_binding_statement(key: &McpBindingKey) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(REMOVE_BINDING_SQL),
        bindings: StatementBindings::Named(key_bindings(key)),
        expected_row_count: None,
    }
}

/// The statement that sets the daemon's switch over `key`'s binding to `is_enabled`, writing the
/// binding's row where it has none.
pub(crate) fn enabled_override_statement(key: &McpBindingKey, is_enabled: bool) -> WriteStatement {
    let mut bindings = key_bindings(key);
    bindings.push((Cow::Borrowed("@enabled"), SqliteValue::from(is_enabled)));
    WriteStatement {
        sql: Cow::Borrowed(ENABLED_OVERRIDE_SQL.as_str()),
        bindings: StatementBindings::Named(bindings),
        expected_row_count: Some(1),
    }
}

/// The statement that has every binding whose address last read as `old` read as `new`, the same
/// server's digest under a new address key.
pub(crate) fn move_last_declared_digest_statement(
    old: &ServerAddressDigest,
    new: &ServerAddressDigest,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(MOVE_LAST_DECLARED_DIGEST_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@old_digest", old.as_str()),
            text_binding("@new_digest", new.as_str()),
        ]),
        expected_row_count: None,
    }
}

/// The statements that switch `key`'s binding on or off for the project `project_id`: switched
/// off, the binding's row where it has none and the project's switch row; switched on, that switch
/// row deleted.
pub(crate) fn project_switch_statements(
    key: &McpBindingKey,
    project_id: ProjectId,
    is_enabled: bool,
) -> Vec<WriteStatement> {
    let mut bindings = key_bindings(key);
    bindings.push(text_binding("@project_id", project_id.text().as_str()));
    let bindings = StatementBindings::Named(bindings);
    if is_enabled {
        return vec![WriteStatement {
            sql: Cow::Borrowed(SWITCH_ON_IN_PROJECT_SQL),
            bindings,
            expected_row_count: None,
        }];
    }
    vec![
        record_binding_statement(key, None),
        WriteStatement {
            sql: Cow::Borrowed(SWITCH_OFF_IN_PROJECT_SQL.as_str()),
            bindings,
            expected_row_count: None,
        },
    ]
}

/// The key the first four columns of a binding's, an override's or a mutation receipt's row name,
/// under `provider`.
pub(crate) fn read_key(
    provider: &ProviderId,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<McpBindingKey> {
    Ok(McpBindingKey {
        provider: provider.clone(),
        scope: text_column(row, 0, closed_word)?,
        scope_ref: row.get(1)?,
        scope_place: row.get(2)?,
        server_name: text_column(row, 3, McpServerName::new)?,
    })
}

/// Opens the drain that records each binding the status tracker hands it: answers the outlet the
/// tracker is built with and the drain's run, which writes each binding's row through `store` once
/// in this process and ends once the tracker, holding the outlet, is dropped. A binding whose
/// write fails is logged and not marked recorded, so its next reading, a leg's or the probe's,
/// tries again.
pub async fn open_first_observation_drain(
    store: McpBindingStore,
) -> (
    KeyedLatestValueOutlet<McpBindingKey, McpServerBindingRef>,
    impl Future<Output = ()> + Send,
) {
    let mut outlet = None;
    let feed = KeyedLatestValueFeed::open(|source| {
        outlet = Some(source);
        async { Ok(|| {}) }
    })
    .await;
    let mut feed = feed.expect("the drain's follow never fails");
    let outlet = outlet.expect("the drain's follow takes its outlet");
    let run = async move {
        let mut recorded = HashSet::new();
        loop {
            let binding = match feed.recv().await {
                Ok(Some(binding)) => binding,
                // The tracker, holding the outlet, is gone.
                Ok(None) => break,
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "the MCP first-observation drain stopped"
                    );
                    break;
                }
            };
            let key = McpBindingKey::of(&binding);
            if recorded.contains(&key) {
                continue;
            }
            match store.record_first_observation(&binding).await {
                Ok(()) => {
                    recorded.insert(key);
                }
                Err(error) => tracing::error!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "an MCP binding's first observation was not recorded; its next reading tries \
                     again"
                ),
            }
        }
    };
    (outlet, run)
}

// A stored distribution, `''` for a root outside one.
fn read_place(text: String) -> Result<Option<WslPlace>, StoredDistroNameFault> {
    if text.is_empty() {
        return Ok(None);
    }
    DistroName::new(text)
        .map(|distro| Some(WslPlace { distro }))
        .ok_or(StoredDistroNameFault)
}

/// SQL parameters for the whole binding identity, including its distribution.
pub(super) fn key_bindings(key: &McpBindingKey) -> Vec<(Cow<'static, str>, SqliteValue)> {
    vec![
        text_binding("@provider", key.provider.as_str()),
        text_binding("@scope", <&'static str>::from(key.scope)),
        text_binding("@scope_ref", &key.scope_ref),
        text_binding("@scope_place", &key.scope_place),
        text_binding("@server_name", key.server_name.as_str()),
    ]
}

#[cfg(test)]
mod tests {
    use super::{MCP_BINDING_STORE_STATEMENT_CAPACITY, McpBindingStore};
    use crate::schema::schema_parts;
    use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
    use sidekicks_contracts::provider::id::ProviderId;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::test_file::TestDatabase;
    use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
    use std::sync::Arc;
    fn user_binding(server_name: &str) -> McpServerBindingRef {
        McpServerBindingRef::User {
            provider: ProviderId::new("provider-a".to_owned()).expect("a provider id"),
            server_name: McpServerName::new(server_name.to_owned()).expect("a server name"),
        }
    }

    fn reads(database: &TestDatabase) -> Arc<DatabaseReadPool> {
        Arc::new(DatabaseReadPool::new(
            database.path(),
            MCP_BINDING_STORE_STATEMENT_CAPACITY,
        ))
    }

    // A second observation of a recorded binding adds no row and keeps the switch set on it.
    #[tokio::test]
    async fn a_binding_recorded_again_keeps_its_one_row_and_its_switch() {
        let database = TestDatabase::new(schema_parts());
        let writer = DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens its database");
        let store = McpBindingStore::new(Arc::new(writer), reads(&database));
        let binding = user_binding("github");

        store
            .record_first_observation(&binding)
            .await
            .expect("the first observation is recorded");
        database
            .reader()
            .execute("UPDATE mcp_server_bindings SET enabled_override = 0", [])
            .expect("the test switches the binding off");
        store
            .record_first_observation(&binding)
            .await
            .expect("the second observation is recorded");

        let rows: Vec<Option<i64>> = database
            .reader()
            .prepare("SELECT enabled_override FROM mcp_server_bindings")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .expect("the test reads the bindings");
        assert_eq!(rows, vec![Some(0)]);
    }
}
