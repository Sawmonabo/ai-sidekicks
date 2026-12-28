//! Private declarations for drivers whose provider has no per-project user layer. The key
//! stays in the credential store. Only the authenticated ciphertext lives in the binding row.

use std::borrow::Cow;
use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::error::Unspecified;
use rusqlite::types::Value as SqliteValue;
use rusqlite::{OptionalExtension as _, params};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::private::PrivateMcpServers;
use sidekicks_provider::driver::mcp_server::write::{
    ENTRY_SWITCH_MEMBER, McpConfigSelection, McpServerEntry, McpServerObserved,
    McpServerObservedEntry, McpServerWrite, McpServerWriteOutcome, McpServerWriteRefusal,
};
use sidekicks_store::credential_store::seed_item::{encode_seed, item_seed, random_seed};
use sidekicks_store::credential_store::{KeychainRefusal, SecretKeychain};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::statement::{DATABASE_NOW_SQL, StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::StoredJsonFault;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use tokio::sync::OnceCell;

use crate::binding::store::{McpBindingKey, key_bindings};

const ACCOUNT: &str = "project-config";

static WRITE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
    "INSERT INTO mcp_server_bindings
        (provider,scope,scope_ref,scope_place,server_name,private_entry,first_observed_at,updated_at)
     SELECT @provider,@scope,@scope_ref,@scope_place,@server_name,@entry,
        {DATABASE_NOW_SQL},{DATABASE_NOW_SQL}
     WHERE @version IS NULL OR EXISTS (
        SELECT 1 FROM mcp_server_bindings
        WHERE provider=@provider AND scope=@scope AND scope_ref=@scope_ref
            AND scope_place=@scope_place AND server_name=@server_name
     )
     ON CONFLICT(provider,scope,scope_ref,scope_place,server_name) DO UPDATE
        SET private_entry=excluded.private_entry, updated_at=excluded.updated_at
        WHERE (@version IS NULL AND private_entry IS NULL)
            OR @version=hex(substr(private_entry,1,{NONCE_LEN}))"
)
});

#[derive(Debug, thiserror::Error)]
enum PrivateError {
    #[error(transparent)]
    Keychain(#[from] KeychainRefusal),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    Write(#[from] WriteError),
    #[error("the private server declaration or its key could not be authenticated")]
    Unreadable,
    #[error("invalid private server declaration")]
    InvalidDeclaration(#[from] StoredJsonFault),
    #[error("the system did not provide randomness for the private server declaration")]
    Random(#[from] getrandom::Error),
}

// The authenticated encryption API reports a single failure without details.
impl From<Unspecified> for PrivateError {
    fn from(_: Unspecified) -> Self {
        Self::Unreadable
    }
}

/// Reads and edits private project declarations under one key for this installation.
pub struct PrivateServerStore {
    keychain: Arc<dyn SecretKeychain>,
    writer: Arc<DatabaseWriter>,
    reads: Arc<DatabaseReadPool>,
    key: OnceCell<LessSafeKey>,
}

impl PrivateServerStore {
    /// Opens the private layer lazily, without touching the keychain until a declaration exists.
    pub fn new(
        keychain: Arc<dyn SecretKeychain>,
        writer: Arc<DatabaseWriter>,
        reads: Arc<DatabaseReadPool>,
    ) -> Self {
        Self {
            keychain,
            writer,
            reads,
            key: OnceCell::new(),
        }
    }

    async fn key(&self) -> Result<&LessSafeKey, PrivateError> {
        self.key
            .get_or_try_init(|| async {
                let seed = if let Some(item) = self.keychain.read(ACCOUNT).await? {
                    item_seed(&item).ok_or(PrivateError::Unreadable)?
                } else {
                    let has_entries = self
                        .reads
                        .read(ReadLength::Short, |connection| {
                            Ok::<_, PrivateError>(connection.query_row(
                                "SELECT EXISTS(SELECT 1 FROM mcp_server_bindings
                                WHERE private_entry IS NOT NULL)",
                                [],
                                |row| row.get::<_, bool>(0),
                            )?)
                        })
                        .await?;
                    if has_entries {
                        return Err(PrivateError::Unreadable);
                    }
                    let seed = random_seed()?;
                    self.keychain
                        .write_verified(ACCOUNT, &encode_seed(&seed))
                        .await?;
                    seed
                };
                let key = UnboundKey::new(&CHACHA20_POLY1305, seed.as_slice())?;
                Ok(LessSafeKey::new(key))
            })
            .await
    }

    async fn read_entry(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<Option<(McpServerEntry, String)>, PrivateError> {
        let key = McpBindingKey::of(binding);
        let identity = key.server_binding_id();
        let entry = self
            .reads
            .read(ReadLength::Short, move |connection| {
                Ok::<_, PrivateError>(
                    connection
                        .query_row(
                            "SELECT private_entry FROM mcp_server_bindings
                 WHERE provider=?1 AND scope=?2 AND scope_ref=?3 AND scope_place=?4
                    AND server_name=?5 AND private_entry IS NOT NULL",
                            params![
                                key.provider.as_str(),
                                <&'static str>::from(key.scope),
                                key.scope_ref,
                                key.scope_place,
                                key.server_name.as_str()
                            ],
                            |row| row.get::<_, Vec<u8>>(0),
                        )
                        .optional()?,
                )
            })
            .await?;
        let Some(mut entry) = entry else {
            return Ok(None);
        };
        let (nonce, body) = entry
            .split_at_mut_checked(NONCE_LEN)
            .ok_or(PrivateError::Unreadable)?;
        let version = base16ct::upper::encode_string(nonce);
        let nonce = Nonce::try_assume_unique_for_key(nonce)?;
        let contents = self.key().await?.open_in_place(
            nonce,
            Aad::from(identity.as_str().as_bytes()),
            body,
        )?;
        let members = serde_json::from_slice(contents).map_err(StoredJsonFault::from);
        contents.fill(0);
        Ok(Some((McpServerEntry::from_members(members?), version)))
    }

    async fn save(
        &self,
        write: &McpServerWrite,
        before: &McpServerObserved,
    ) -> Result<(), PrivateError> {
        let (binding, entry) = match write {
            McpServerWrite::Upsert { binding, entry } => {
                (binding.binding(), Some(entry.members().clone()))
            }
            McpServerWrite::Remove { binding } => (binding.binding(), None),
            McpServerWrite::SetEnabled {
                binding,
                is_enabled,
            } => {
                let McpServerObservedEntry::Present(entry) = &before.entry else {
                    return Err(PrivateError::Unreadable);
                };
                let mut members = entry.members().clone();
                members.insert(ENTRY_SWITCH_MEMBER.to_owned(), (*is_enabled).into());
                (binding.clone(), Some(members))
            }
        };
        let key = McpBindingKey::of(&binding);
        let sealed = if let Some(members) = entry {
            let mut nonce = [0; NONCE_LEN];
            getrandom::fill(&mut nonce)?;
            let mut body = serde_json::to_vec(&members).map_err(StoredJsonFault::from)?;
            self.key().await?.seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(key.server_binding_id().as_str().as_bytes()),
                &mut body,
            )?;
            Some([nonce.as_slice(), &body].concat())
        } else {
            None
        };
        let mut bindings = key_bindings(&key);
        bindings.push((Cow::Borrowed("@entry"), SqliteValue::from(sealed)));
        bindings.push((
            Cow::Borrowed("@version"),
            SqliteValue::from(before.config_version.clone()),
        ));
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(WRITE_SQL.as_str()),
                bindings: StatementBindings::Named(bindings),
                expected_row_count: Some(1),
            }])
            .await?;
        Ok(())
    }
}

impl PrivateMcpServers for PrivateServerStore {
    fn read<'a>(
        &'a self,
        binding: &'a McpServerBindingRef,
    ) -> BoxFuture<'a, Result<Option<McpServerEntry>, DriverError>> {
        Box::pin(async move {
            Ok(self
                .read_entry(binding)
                .await
                .map_err(read_failure)?
                .map(|(entry, _)| entry))
        })
    }

    fn observe<'a>(
        &'a self,
        binding: &'a McpServerBindingRef,
    ) -> BoxFuture<'a, Result<McpServerObserved, DriverError>> {
        Box::pin(async move {
            let (entry, config_version) =
                match self.read_entry(binding).await.map_err(read_failure)? {
                    Some((entry, version)) => {
                        (McpServerObservedEntry::Present(entry), Some(version))
                    }
                    None => (McpServerObservedEntry::Absent, None),
                };
            Ok(McpServerObserved {
                unconfirmed_reload: None,
                selection: Some(McpConfigSelection::Binding),
                entry,
                config_version,
                config_files: Vec::new(),
            })
        })
    }

    fn write<'a>(
        &'a self,
        write: &'a McpServerWrite,
        before: &'a McpServerObserved,
    ) -> BoxFuture<'a, McpServerWriteOutcome> {
        Box::pin(async move {
            match self.save(write, before).await {
                Ok(()) => McpServerWriteOutcome::Applied {
                    reload_failure: None,
                },
                Err(PrivateError::Write(WriteError::Refused { .. })) => {
                    McpServerWriteOutcome::Refused(McpServerWriteRefusal::EntryChanged)
                }
                Err(error) => {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "could not store the private project server"
                    );
                    McpServerWriteOutcome::refused_in_words(
                        "The private project server could not be saved.",
                    )
                }
            }
        })
    }
}

fn read_failure(error: PrivateError) -> DriverError {
    DomainError::new(
        "The private project server could not be read.",
        RefusalCode::McpServerConfigUnreadable,
    )
    .with_source(error)
    .into()
}
