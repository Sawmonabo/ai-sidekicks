//! This machine's registrations under the users who own it, one row each, and the owner every
//! workflow-start check decides as: the local owner, unless this machine is registered under any
//! other user, so which user owns it is in doubt.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::wire::instant::WireInstant;

use crate::database::connection::read_pool::{DatabaseReadError, DatabaseReadPool, ReadLength};
use crate::database::statement::{StatementBindings, WriteStatement, text_binding};
use crate::database::writer::{DatabaseWriter, WriteError};
use crate::machine::local::{LocalMachine, LocalMachineError, read_local_machine};

pub mod trust;

/// The statements [`MachineRegistry`] prepares on a read connection: the other owner's row.
pub const MACHINE_REGISTRY_STATEMENT_CAPACITY: usize = 1;

// A re-registration refreshes only `updated_at`; the first registration's time stays.
const UPSERT_REGISTRATION_SQL: &str = "INSERT INTO machine_trust_state
    (machine_id, owner_user_id, established_at, updated_at)
  VALUES (@machine_id, @owner_user_id, @now, @now)
  ON CONFLICT (machine_id, owner_user_id) DO UPDATE SET updated_at = excluded.updated_at";

const SELECT_OTHER_OWNER_SQL: &str = "SELECT 1 FROM machine_trust_state
  WHERE machine_id = @machine_id AND owner_user_id <> @owner_user_id
  LIMIT 1";

/// Why this machine's owner could not be read.
#[derive(Debug, thiserror::Error)]
pub enum MachineRegistryReadError {
    /// SQLite refused the read.
    #[error("this machine's registrations could not be read")]
    Database(#[from] rusqlite::Error),
    /// The read pool is closed, a connection did not open, or the read's task did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

/// This machine's registrations, kept in `machine_trust_state`, and the owner they leave it.
pub struct MachineRegistry {
    /// Where the registrations are read.
    reads: Arc<DatabaseReadPool>,
    /// Where a registration is written.
    writer: Arc<DatabaseWriter>,
    machine_id: MachineId,
    owner_user_id: UserId,
}

impl MachineRegistry {
    /// The registrations of `machine`, read through `reads` and written through `writer`.
    pub fn new(
        reads: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        machine: LocalMachine,
    ) -> Self {
        Self {
            reads,
            writer,
            machine_id: machine.machine_id,
            owner_user_id: machine.owner_user_id,
        }
    }

    /// The machine whose keys identify this installation.
    pub fn machine_id(&self) -> &MachineId {
        &self.machine_id
    }

    /// Read the name at enrollment. A signed rename may have arrived since startup.
    pub async fn read_local_name(&self) -> Result<Option<String>, LocalMachineError> {
        Ok(read_local_machine(&self.reads)
            .await?
            .filter(|machine| machine.machine_id == self.machine_id)
            .map(|machine| machine.name))
    }

    /// A hosted account never takes the place of the local owner in policy checks.
    pub(super) async fn register_local_owner(
        &self,
        mut sign_in: Vec<WriteStatement>,
    ) -> Result<(), WriteError> {
        sign_in.push(self.registration(&self.owner_user_id));
        self.writer.write(sign_in).await?;
        Ok(())
    }

    #[cfg(test)]
    async fn register(&self, owner_user_id: &UserId) -> Result<(), WriteError> {
        self.writer
            .write(vec![self.registration(owner_user_id)])
            .await?;
        Ok(())
    }

    fn registration(&self, owner_user_id: &UserId) -> WriteStatement {
        let now = WireInstant::now();
        WriteStatement {
            sql: Cow::Borrowed(UPSERT_REGISTRATION_SQL),
            bindings: StatementBindings::Named(vec![
                text_binding("@machine_id", self.machine_id.as_str()),
                text_binding("@owner_user_id", owner_user_id.text().as_str()),
                text_binding("@now", now.as_str()),
            ]),
            expected_row_count: Some(1),
        }
    }

    /// The user every policy check on this machine decides as: its local owner, unregistered or
    /// registered under that owner alike, and `None` once it is registered under any other user.
    /// Fails as the read does.
    pub async fn read_owner(&self) -> Result<Option<UserId>, MachineRegistryReadError> {
        let machine_id = self.machine_id.clone();
        let owner_user_id = self.owner_user_id;
        let is_owned_by_another = self
            .reads
            .read(ReadLength::Short, move |reader| {
                Ok::<_, MachineRegistryReadError>(
                    reader
                        .prepare_cached(SELECT_OTHER_OWNER_SQL)?
                        .query_row(
                            named_params! {
                                "@machine_id": machine_id.as_str(),
                                "@owner_user_id": owner_user_id.text().as_str(),
                            },
                            |_row| Ok(()),
                        )
                        .optional()?
                        .is_some(),
                )
            })
            .await?;
        Ok((!is_owned_by_another).then_some(owner_user_id))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sidekicks_contracts::machine::id::MachineId;
    use sidekicks_contracts::session::id::UserId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;

    use super::{MACHINE_REGISTRY_STATEMENT_CAPACITY, MachineRegistry};
    use crate::database::connection::read_pool::DatabaseReadPool;
    use crate::database::schema::schema_parts;
    use crate::database::writer::test_file::TestDatabase;
    use crate::database::writer::{DatabaseWriter, DatabaseWriterOptions};
    use crate::machine::local::LocalMachine;

    fn user_id() -> UserId {
        UserId::try_from(mint_uuid_v7()).expect("a minted UUID is a user id")
    }

    fn machine_id() -> MachineId {
        MachineId::new(mint_uuid_v7().to_string()).expect("a minted UUID is a machine id")
    }

    #[tokio::test]
    async fn only_another_owner_of_this_machine_blocks_owner_resolution() {
        let database = TestDatabase::new(schema_parts());
        let reads = Arc::new(DatabaseReadPool::new(
            database.path(),
            MACHINE_REGISTRY_STATEMENT_CAPACITY,
        ));
        let writer = Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens its database"),
        );
        let owner = user_id();
        let other_user = user_id();
        let machine = LocalMachine {
            machine_id: machine_id(),
            owner_user_id: owner,
            name: "desk".to_owned(),
        };
        let registry = MachineRegistry::new(Arc::clone(&reads), Arc::clone(&writer), machine);
        assert_eq!(
            registry.read_owner().await.expect("the owner reads"),
            Some(owner)
        );

        registry.register(&owner).await.expect("it registers");
        assert_eq!(
            registry.read_owner().await.expect("the owner reads"),
            Some(owner)
        );

        let other = MachineRegistry::new(
            reads,
            writer,
            LocalMachine {
                machine_id: machine_id(),
                owner_user_id: other_user,
                name: "another desk".to_owned(),
            },
        );
        other
            .register(&other_user)
            .await
            .expect("the other machine registers");
        assert_eq!(
            registry.read_owner().await.expect("the owner reads"),
            Some(owner)
        );

        registry
            .register(&other_user)
            .await
            .expect("it registers under another owner");
        assert_eq!(registry.read_owner().await.expect("the owner reads"), None);
    }
}
