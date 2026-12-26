use std::sync::Arc;

use rusqlite::{Connection, ffi, params};
use serde_json::json;
use sidekicks_contracts::agent::definition::ToolName;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};
use tempfile::TempDir;

use super::Commit;
use super::{
    AGENT_DEFINITION_STORE_STATEMENT_CAPACITY, AgentDefinitionStore, AgentDefinitionStoreError,
    AgentFileRecord, DefinitionOrigin, DefinitionPlace,
};
use crate::definition::registry::recovery::Approval;
use crate::definition::registry::source::Read;
use crate::errors::AgentDefinitionRefusal;
use crate::wsl::Work as _;
use tokio_util::sync::CancellationToken;

const AT: &str = "2026-12-10T21:00:00.000Z";

/// A store over a fresh database holding the store's own tables and the saved agents' table,
/// with a folder for the agent files it is handed.
struct StoreHarness {
    database: TestDatabase,
    store: AgentDefinitionStore,
    files: TempDir,
}

impl StoreHarness {
    async fn new() -> Self {
        let database = TestDatabase::new(
            sidekicks_store::database::schema::schema_parts()
                .with_parts(crate::definition::schema::schema_parts())
                .with_parts(crate::skill::schema::schema_parts()),
        );
        let writer = Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens the test database"),
        );
        let pool = Arc::new(DatabaseReadPool::new(
            database.path(),
            AGENT_DEFINITION_STORE_STATEMENT_CAPACITY,
        ));
        Self {
            database,
            store: AgentDefinitionStore::new(pool, writer),
            files: tempfile::tempdir().expect("the test makes a folder for agent files"),
        }
    }

    async fn create(
        &self,
        origin: DefinitionOrigin,
        name: &str,
    ) -> Result<super::StoredDefinition, AgentDefinitionStoreError> {
        let path = self.files.path().join(format!("{}.md", mint_uuid_v7()));
        self.store
            .create(
                global(origin),
                &path,
                None,
                fields(name),
                Commit::Pending(&CancellationToken::new()),
            )
            .await
    }
}

fn global(origin: DefinitionOrigin) -> DefinitionPlace {
    DefinitionPlace {
        distribution: None,
        origin,
        project_id: None,
    }
}

fn claude() -> DefinitionOrigin {
    DefinitionOrigin::Provider(ProviderId::new("claude".to_owned()).expect("a provider id"))
}

fn fields(name: &str) -> AgentFileRecord {
    fields_bound_to(name, None)
}

fn fields_bound_to(name: &str, account_id: Option<&str>) -> AgentFileRecord {
    AgentFileRecord {
        name: ToolName::new(name.to_owned()).expect("the test's name is a name"),
        description: String::new(),
        icon: None,
        accent_hue: None,
        bindings: serde_json::from_value(json!({
            "default": {
                "providerName": "claude",
                "modelId": "opus",
                "providerAccountId": account_id,
                "effort": null,
            },
            "overrides": [],
        }))
        .expect("the test's bindings read as bindings"),
        instructions: String::new(),
        goal: None,
        tool_allowlist: None,
        turn_cap: None,
        hooks: None,
        memory_scope: None,
    }
}

fn is_name_conflict<T>(result: &Result<T, AgentDefinitionStoreError>) -> bool {
    matches!(
        result,
        Err(AgentDefinitionStoreError::Refused(
            AgentDefinitionRefusal::NameConflict { .. }
        ))
    )
}

// A row written past the store, so the table's own constraints answer.
fn insert_row(connection: &Connection, name: &str, name_folded: &str) -> rusqlite::Result<usize> {
    connection.execute(
        "INSERT INTO agent_definitions (id, name, name_folded, source_path, bindings, created_at,
           updated_at)
         VALUES (?1, ?2, ?3, '/agents/raw.md', '{\"default\": {}, \"overrides\": []}', ?4, ?4)",
        params![mint_uuid_v7().to_string(), name, name_folded, AT],
    )
}

fn extended_code(result: rusqlite::Result<usize>) -> Option<i32> {
    result
        .expect_err("the table refuses the row")
        .sqlite_extended_error_code()
}

#[tokio::test]
async fn the_index_refuses_ascii_and_non_ascii_case_variants_within_one_origin_and_scope() {
    let harness = StoreHarness::new().await;
    harness
        .create(DefinitionOrigin::Ours, "Reviewer")
        .await
        .expect("the first reviewer is stored");
    harness
        .create(DefinitionOrigin::Ours, "Ärger")
        .await
        .expect("the first Ärger is stored");

    assert!(is_name_conflict(
        &harness.create(DefinitionOrigin::Ours, "reviewer").await
    ));
    assert!(is_name_conflict(
        &harness.create(DefinitionOrigin::Ours, "ärger").await
    ));
    // The index itself, past the store's read, refuses the non-ASCII variant.
    assert_eq!(
        extended_code(insert_row(
            &harness.database.reader(),
            "ÄRGER",
            &fold_name("ÄRGER")
        )),
        Some(ffi::SQLITE_CONSTRAINT_UNIQUE)
    );
    harness
        .create(claude(), "reviewer")
        .await
        .expect("the same name is stored once in another origin");
}

#[tokio::test]
async fn two_concurrent_non_ascii_case_variants_commit_exactly_once() {
    let harness = StoreHarness::new().await;

    let (first, second) = tokio::join!(
        harness.create(DefinitionOrigin::Ours, "Ärger"),
        harness.create(DefinitionOrigin::Ours, "ärger"),
    );

    assert_eq!(
        usize::from(first.is_ok()) + usize::from(second.is_ok()),
        1,
        "exactly one create commits"
    );
    assert!(is_name_conflict(&first) || is_name_conflict(&second));
    let stored = AgentDefinitionStore::list(&harness.store.pool, None)
        .await
        .expect("the list reads");
    assert_eq!(stored.len(), 1);
}

#[tokio::test]
async fn a_rename_keeps_the_id_and_rewrites_the_fold() {
    let harness = StoreHarness::new().await;
    let created = harness
        .create(DefinitionOrigin::Ours, "Planner")
        .await
        .expect("the definition is stored");

    let renamed = harness
        .store
        .update(
            created.clone(),
            fields("ÄRGER"),
            Commit::Pending(&CancellationToken::new()),
        )
        .await
        .expect("the rename is stored");

    assert_eq!(renamed.definition_id, created.definition_id);
    let (id, name_folded): (String, String) = harness
        .database
        .reader()
        .query_row("SELECT id, name_folded FROM agent_definitions", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("the row reads");
    assert_eq!(id, created.definition_id.text().as_str());
    assert_eq!(name_folded, fold_name("ärger"));
}

#[tokio::test]
async fn a_null_and_an_empty_allowlist_round_trip_distinctly() {
    let harness = StoreHarness::new().await;
    let path = harness.files.path().join("none.md");
    let defaults = harness
        .store
        .create(
            global(DefinitionOrigin::Ours),
            &path,
            None,
            fields("Defaults"),
            Commit::Pending(&CancellationToken::new()),
        )
        .await
        .expect("the driver-defaults definition is stored");
    let no_tools = harness
        .store
        .create(
            global(DefinitionOrigin::Ours),
            &harness.files.path().join("empty.md"),
            None,
            AgentFileRecord {
                tool_allowlist: Some(Vec::new()),
                ..fields("No tools")
            },
            Commit::Pending(&CancellationToken::new()),
        )
        .await
        .expect("the no-tools definition is stored");

    let listed = AgentDefinitionStore::list(&harness.store.pool, None)
        .await
        .expect("the list reads");
    let allowlist_of = |definition_id| {
        listed
            .iter()
            .find(|stored| stored.definition_id == definition_id)
            .expect("the definition is listed")
            .fields
            .tool_allowlist
            .clone()
    };
    assert_eq!(allowlist_of(defaults.definition_id), None);
    assert_eq!(allowlist_of(no_tools.definition_id), Some(Vec::new()));
    let stored: Vec<Option<String>> = harness
        .database
        .reader()
        .prepare("SELECT tool_allowlist FROM agent_definitions ORDER BY name_folded")
        .expect("the read prepares")
        .query_map([], |row| row.get(0))
        .expect("the read runs")
        .collect::<rusqlite::Result<_>>()
        .expect("the rows read");
    assert_eq!(stored, vec![None, Some("[]".to_owned())]);
}

#[tokio::test]
async fn the_name_checks_refuse_an_empty_an_over_long_and_a_nul_bearing_name() {
    let harness = StoreHarness::new().await;
    let reader = harness.database.reader();
    let over_long = "a".repeat(129);

    for name in ["", over_long.as_str(), "a\0b"] {
        assert_eq!(
            extended_code(insert_row(&reader, name, &fold_name(name))),
            Some(ffi::SQLITE_CONSTRAINT_CHECK),
            "the name {name:?} is refused"
        );
    }
    insert_row(&reader, &"a".repeat(128), &"a".repeat(128)).expect("a name at the cap is stored");
}

#[tokio::test]
async fn a_definition_survives_the_removal_of_the_account_its_binding_names() {
    let harness = StoreHarness::new().await;
    let account_id = mint_uuid_v7().to_string();
    let reader = harness.database.reader();
    reader
        .execute(
            "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
               billing_mode, created_at, updated_at)
             VALUES (?1, 'claude', '/homes/a', 'subscription', ?2, ?2)",
            params![account_id, AT],
        )
        .expect("the test registers its account");
    let created = harness
        .store
        .create(
            global(DefinitionOrigin::Ours),
            &harness.files.path().join("pinned.md"),
            None,
            fields_bound_to("Pinned", Some(&account_id)),
            Commit::Pending(&CancellationToken::new()),
        )
        .await
        .expect("the definition pinning the account is stored");

    reader
        .execute("PRAGMA foreign_keys = ON", [])
        .expect("the reader enforces foreign keys");
    let removed = reader
        .execute(
            "DELETE FROM provider_accounts WHERE account_id = ?1",
            params![account_id],
        )
        .expect("the account is removed");

    assert_eq!(removed, 1);
    let listed = AgentDefinitionStore::list(&harness.store.pool, None)
        .await
        .expect("the list reads");
    assert_eq!(listed, vec![created]);
}

#[tokio::test]
async fn a_moved_provider_file_reattaches_once_and_only_its_current_path_is_deleted() {
    let harness = StoreHarness::new().await;
    let agent_file = harness.files.path().join("reviewer.md");
    let neighbor = harness.files.path().join("planner.md");
    std::fs::write(&agent_file, "---\nname: reviewer\n---\n").expect("the agent file is written");
    std::fs::write(&neighbor, "---\nname: planner\n---\n").expect("the neighbor is written");
    let created = harness
        .store
        .create(
            global(claude()),
            &agent_file,
            None,
            fields("reviewer"),
            Commit::Pending(&CancellationToken::new()),
        )
        .await
        .expect("the provider's definition is stored");

    let moved = harness.files.path().join("other.md");
    std::fs::rename(&agent_file, &moved).expect("the file moves outside the editor");
    let store = &harness.store;
    store
        .writer
        .write(vec![AgentDefinitionStore::orphan(
            created.definition_id,
            &agent_file,
        )])
        .await
        .expect("the old record becomes an orphan");
    let folder = harness.files.path().to_owned();
    let revision = Read(folder.clone(), folder, moved.clone())
        .run(vec![])
        .await
        .expect("the moved file reads")
        .expect("the moved file still exists")
        .revision;
    let discovered = store
        .create(
            global(claude()),
            &moved,
            Some(revision.clone()),
            fields("reviewer"),
            Commit::Pending(&CancellationToken::new()),
        )
        .await
        .expect("the watch can list the moved file with its unchanged name");
    let adopted = store
        .reattach(
            created.definition_id,
            &moved,
            revision.clone(),
            fields("reviewer"),
            Some(&discovered),
            Commit::Pending(&CancellationToken::new()),
        )
        .await
        .expect("the picked file takes the old id");
    assert_eq!(adopted.definition_id, created.definition_id);
    assert!(!adopted.is_orphaned);
    assert_eq!(
        AgentDefinitionStore::list(&store.pool, None)
            .await
            .expect("the list reads"),
        vec![adopted.clone()]
    );
    assert!(matches!(
        store
            .reattach(
                created.definition_id,
                &neighbor,
                revision,
                fields("planner"),
                None,
                Commit::Pending(&CancellationToken::new())
            )
            .await,
        Err(AgentDefinitionStoreError::Refused(
            AgentDefinitionRefusal::UpdateRefused { .. }
        ))
    ));
    harness
        .store
        .delete(
            &sidekicks_platforms::Spawner::new(tokio::runtime::Handle::current())
                .expect("test spawner"),
            &adopted,
            harness.files.path(),
            Approval::new(
                None,
                harness.store.writer.clone(),
                adopted.place.clone(),
                harness.files.path(),
                &adopted.source_path,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("the definition is deleted");

    assert!(!moved.exists(), "the picked file is gone");
    assert!(neighbor.exists(), "no other file is touched");
    assert_eq!(
        AgentDefinitionStore::list(&harness.store.pool, None)
            .await
            .expect("the list reads"),
        Vec::new()
    );
}
