use std::sync::Arc;

use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::builder::{
    SavedWorkflowDraftUpdateRequest, WorkflowDraft, WorkflowDraftUpdateRequest,
    WorkflowPinDataUpdateRequest,
};
use sidekicks_contracts::workflow::definition::document::{WorkflowDefinitionId, WorkflowDocument};
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowBuilderSave, WorkflowCreateOrigin, WorkflowDefinitionCreateRequest,
    WorkflowDefinitionCreateResponse, WorkflowDefinitionUpdateRequest,
};
use sidekicks_contracts::workflow::definition::refusals::WorkflowDefinitionFinding;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions};

use super::{
    WORKFLOW_DEFINITION_STORE_STATEMENT_CAPACITY, WorkflowDefinitionStore,
    WorkflowDefinitionStoreError, WorkflowSaveAuthor,
};
use crate::definitions::drafts::{WORKFLOW_DRAFT_STORE_STATEMENT_CAPACITY, WorkflowDraftStore};
use crate::definitions::errors::DefinitionRefusal;
use crate::definitions::library::WORKFLOW_LIBRARY_STATEMENT_CAPACITY;
use crate::engine::ports::StepPayloadArtifacts;
use crate::engine::ports::kept_payloads::KeptPayloads;
use crate::kinds::{
    NodeKind, NodeKindTable, PassThroughExecutor, command_test_kind, main_test_kind, test_kind,
};
use crate::schema::schema_parts;

/// A shell-line bound far past every command line here.
pub(super) const SHELL_LINE_LIMIT: usize = 4_096;

/// A save writes its version and clears its workflow's draft as one write; a save refused for a
/// name another workflow holds, in another letter case, writes no version, keeps the workflow's
/// name and leaves its draft held, whether the check before the write or the one inside it refuses
/// it. Mutations: drop the draft's clear from the save; fold no case in either name check; answer
/// the in-write name check's refusal as a stale version.
#[tokio::test]
async fn a_save_clears_its_draft_and_a_refused_name_leaves_nothing() {
    let database = TestDatabase::new(schema_parts());
    let (store, drafts, _payloads) = open_stores(&database, SHELL_LINE_LIMIT).await;
    let nightly = create(&store, "Nightly").await;
    let weekly = create(&store, "Weekly").await;
    hold_draft(&drafts, nightly).await;
    hold_draft(&drafts, weekly).await;

    // A pin from a run supersedes that node's draft pin, leaving local pins on new nodes.
    let mut change = update(nightly, "Nightly");
    let retry = WorkflowDefinitionUpdateRequest {
        builder_save: Some(WorkflowBuilderSave::RetryPackages),
        document: saved_document("Nightly", "notes.md"),
        ..change.clone()
    };
    store
        .update(&retry, &author())
        .await
        .expect("retry the saved body");
    assert!(
        drafts
            .read(Some(nightly))
            .await
            .expect("draft")
            .draft
            .is_some()
    );
    change.builder_save = Some(WorkflowBuilderSave::Draft);
    let pin = WorkflowPinDataUpdateRequest {
        definition_id: nightly,
        node_id: change.document.trigger.id.clone(),
        items: Some(serde_json::from_value(json!([{ "json": "current" }])).expect("valid items")),
    };
    store
        .update_pin_data(&pin)
        .await
        .expect("the trigger accepts a pin");
    let Some(WorkflowDraft::Saved(held)) = drafts.read(Some(nightly)).await.expect("draft").draft
    else {
        panic!("a pin leaves the draft held");
    };
    assert_eq!(held.restored_version_number, SafeInt::new(1));
    let edits = held
        .document
        .pin_data
        .expect("the new node still has its pin");
    assert!(!edits.as_map().contains_key("trigger"));
    assert!(edits.as_map().contains_key("call"));
    let local_pin = WorkflowPinDataUpdateRequest {
        node_id: held.document.nodes[0].id.clone(),
        ..pin
    };
    assert!(matches!(
        store.update_pin_data(&local_pin).await,
        Err(WorkflowDefinitionStoreError::Refused(
            DefinitionRefusal::Refused { .. }
        ))
    ));
    let mut invalid = change.clone();
    invalid.document.pin_data = Some(edits.clone());
    assert!(matches!(
        store.update(&invalid, &author()).await,
        Err(WorkflowDefinitionStoreError::Refused(DefinitionRefusal::Refused { findings }))
            if matches!(findings.as_slice(), [WorkflowDefinitionFinding::PinRequiresSingleOutput { .. }])
    ));
    change.document.nodes = held.document.nodes;
    change.document.edges = held.document.edges;
    change.document.pin_data = Some(edits);
    let saved = store
        .update(&change, &author())
        .await
        .expect("the save commits");
    assert_eq!(
        serde_json::to_value(saved.pin_data).expect("pins"),
        json!({
            "trigger": [{ "json": "current" }], "call": [{ "json": "local" }]
        })
    );
    assert_eq!(saved.version_number.get(), 2);
    let cleared = drafts.read(Some(nightly)).await.expect("the draft reads");
    assert_eq!(cleared.draft, None);

    let request = update(weekly, "NIGHTLY");
    let refusals = [
        store.update(&request, &author()).await,
        // The write alone, as when the name is taken after the check before it.
        store
            .write_update(&request, &author(), Default::default())
            .await,
    ];
    for refused in refusals {
        let refused = refused.expect_err("a name another workflow holds is refused");
        let WorkflowDefinitionStoreError::Refused(DefinitionRefusal::Refused { findings }) =
            refused
        else {
            panic!("the save is refused with findings, not {refused:?}");
        };
        assert_eq!(
            findings,
            vec![WorkflowDefinitionFinding::NameTaken {
                node_ids: Vec::new()
            }]
        );
    }
    let rows = database.reader();
    assert_eq!(version_count(&rows, weekly), 1);
    assert_eq!(definition_name(&rows, weekly), "Weekly");
    let held = drafts.read(Some(weekly)).await.expect("the draft reads");
    assert!(held.draft.is_some(), "a refused save leaves its draft held");
}

/// A save refuses a secret named inside an expression, even in a param its kind marks sensitive,
/// and a plain secret reference in a param its kind does not mark, each once on its node however
/// many values break it, and writes no workflow. Mutations: drop the param check from the save;
/// raise one finding per refused value.
#[rstest]
#[case::an_expression_in_a_sensitive_param(
    json!({ "token": "=secret://shared/x", "url": "={{ 'secret://shared/y' }}" }),
    json!([{ "rule": "secretInExpression", "nodeIds": ["call"] }]),
)]
#[case::a_reference_in_a_plain_param(
    json!({ "token": "secret://shared/x", "url": "secret://shared/x" }),
    json!([{ "rule": "secretOutsideSensitiveField", "nodeIds": ["call"] }]),
)]
#[tokio::test]
async fn a_save_refuses_a_secret_its_params_cannot_resolve(
    #[case] params: Value,
    #[case] expected: Value,
) {
    let database = TestDatabase::new(schema_parts());
    let (store, _drafts, _payloads) = open_stores(&database, SHELL_LINE_LIMIT).await;
    let mut document = document("Calls", "notes.md");
    document["nodes"][0] = json!({
        "id": "call", "kind": "http.call", "kindVersion": 1, "name": "Call",
        "order": 0, "params": params,
    });
    document["edges"][0]["target"] = json!("call");

    let refused = store
        .create(
            &WorkflowDefinitionCreateRequest {
                document: serde_json::from_value(document).expect("the test's document reads"),
                origin: WorkflowCreateOrigin::FileImport {},
            },
            &author(),
            None,
        )
        .await;

    let Err(WorkflowDefinitionStoreError::Refused(DefinitionRefusal::Refused { findings })) =
        refused
    else {
        panic!("the save is refused with findings, not {refused:?}");
    };
    assert_eq!(
        serde_json::to_value(&findings).expect("the findings write as JSON"),
        expected
    );
    let definitions: i64 = database
        .reader()
        .query_row("SELECT COUNT(*) FROM workflow_definitions", [], |row| {
            row.get(0)
        })
        .expect("the test counts the workflows");
    assert_eq!(definitions, 0, "a refused save writes no workflow");
}

/// A save refuses a tool binding carrying a policy as the request's own read refuses an unknown
/// member, naming the field at its place in the request, a param id holding a dot as one step, and
/// writes no workflow; the binding without it saves. Mutations: let a binding no finding names pass
/// the save; split the check's path at each dot.
#[rstest]
#[case::a_reference_only("tool", None)]
#[case::under_a_dotted_param_id("tool.backup", Some("allow"))]
#[tokio::test]
async fn a_save_refuses_a_tool_binding_carrying_a_policy(
    #[case] param_id: &str,
    #[case] approval_mode: Option<&str>,
) {
    let database = TestDatabase::new(schema_parts());
    let (store, _drafts, _payloads) = open_stores(&database, SHELL_LINE_LIMIT).await;
    let mut tool = json!({
        "binding": { "scope": "user", "provider": "codex", "serverName": "github" },
        "toolName": "search",
    });
    if let Some(approval_mode) = approval_mode {
        tool["approvalMode"] = json!(approval_mode);
    }
    let mut document = document("Calls", "notes.md");
    document["nodes"][0] = json!({
        "id": "call", "kind": "http.call", "kindVersion": 1, "name": "Call",
        "order": 0, "params": { param_id: tool },
    });
    document["edges"][0]["target"] = json!("call");

    let saved = store
        .create(
            &WorkflowDefinitionCreateRequest {
                document: serde_json::from_value(document).expect("the test's document reads"),
                origin: WorkflowCreateOrigin::FileImport {},
            },
            &author(),
            None,
        )
        .await;

    if approval_mode.is_none() {
        assert!(saved.is_ok(), "{saved:?}");
        return;
    }
    let Err(WorkflowDefinitionStoreError::Refused(DefinitionRefusal::Unreadable { issues })) =
        saved
    else {
        panic!("the save is refused as unreadable, not {saved:?}");
    };
    let [issue] = issues.as_slice() else {
        panic!("one field is named: {issues:?}");
    };
    assert_eq!(
        serde_json::to_value(&issue.path).expect("a path writes as JSON"),
        json!(["document", "nodes", 0, "params", param_id, "approvalMode"])
    );
    assert!(
        issue.message.starts_with("breaks the schema's"),
        "{issue:?}"
    );
    let definitions: i64 = database
        .reader()
        .query_row("SELECT COUNT(*) FROM workflow_definitions", [], |row| {
            row.get(0)
        })
        .expect("the test counts the workflows");
    assert_eq!(definitions, 0, "a refused save writes no workflow");
}
/// A document of `name` whose trigger feeds its one node, which the graph check passes.
fn document(name: &str, path: &str) -> Value {
    json!({
        "schemaVersion": "2",
        "name": name,
        "trigger": {
            "id": "trigger", "kind": "trigger.manual", "kindVersion": 1, "name": "Start",
            "order": 0, "params": {},
        },
        "nodes": [{
            "id": "read", "kind": "files.read", "kindVersion": 1, "name": "Read notes",
            "order": 0, "params": { "path": path },
        }],
        "edges": [{
            "id": "trigger-to-read", "source": "trigger", "sourceHandle": "outputs/main/0",
            "target": "read", "targetHandle": "inputs/main/0",
        }],
    })
}

fn saved_document(name: &str, path: &str) -> WorkflowDocument {
    serde_json::from_value(document(name, path)).expect("the test's document reads")
}

/// The store and the draft store over one test database holding the workflow tables, the store
/// reading command lines inside a bound of `shell_line_limit` bytes, knowing a manual trigger, the
/// command step `developer.shell`, whose line is its `command` param, and [`call_kind`], and
/// deleting kept artifacts through the payload store answered beside them.
pub(super) async fn open_stores(
    database: &TestDatabase,
    shell_line_limit: usize,
) -> (
    WorkflowDefinitionStore,
    WorkflowDraftStore,
    Arc<KeptPayloads>,
) {
    let payloads = Arc::new(KeptPayloads::default());
    let writer = Arc::new(
        DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
            .await
            .expect("the writer opens the test database"),
    );
    let pool = Arc::new(DatabaseReadPool::new(
        database.path(),
        WORKFLOW_LIBRARY_STATEMENT_CAPACITY
            + WORKFLOW_DEFINITION_STORE_STATEMENT_CAPACITY
            + WORKFLOW_DRAFT_STORE_STATEMENT_CAPACITY,
    ));
    (
        WorkflowDefinitionStore::new(
            Arc::clone(&pool),
            Arc::clone(&writer),
            Arc::new(
                NodeKindTable::new(vec![
                    main_test_kind(
                        "trigger.manual",
                        "trigger",
                        (0, 1),
                        Box::new(PassThroughExecutor),
                    ),
                    command_test_kind(),
                    call_kind(),
                ])
                .expect("the test's kinds table builds"),
            ),
            Box::new(|_| false),
            Arc::new(ShellLineReadingBound::new(shell_line_limit)),
            Arc::clone(&payloads) as Arc<dyn StepPayloadArtifacts>,
            crate::packages::test_packages(
                database
                    .path()
                    .parent()
                    .expect("the database folder")
                    .to_owned(),
            ),
        ),
        WorkflowDraftStore::new(pool, writer),
        payloads,
    )
}

/// The step `http.call` at version 1, whose `token` param the kind marks sensitive and whose
/// `url` param it does not, and whose `tool` and `tool.backup` params are tool bindings, the
/// second's id holding a dot.
fn call_kind() -> NodeKind {
    test_kind(
        json!({
            "kind": "http.call", "version": 1, "category": "developer",
            "displayName": "Call a service", "description": "A request to a service.",
            "icon": "globe",
            "params": [
                { "id": "token", "label": "Token", "type": "string", "sensitive": true },
                { "id": "url", "label": "Address", "type": "string" },
                { "id": "tool", "label": "Tool", "type": "mcpTool" },
                { "id": "tool.backup", "label": "Backup tool", "type": "mcpTool" },
            ],
            "inputs": [{ "type": "main", "id": "inputs/main/0", "label": "In" }],
            "outputs": [{ "type": "main", "id": "outputs/main/0", "label": "Out" }],
            "outputsDeriveFromParams": false,
        }),
        None,
        Box::new(PassThroughExecutor),
    )
}

fn author() -> WorkflowSaveAuthor {
    WorkflowSaveAuthor {
        cancel_before_queue: None,
        device_id: DeviceId::new("device".to_owned()).expect("the id is well formed"),
        agent_id: None,
    }
}

// A create of a document named `name` whose node reads `path`, from `origin`.
async fn create_from(
    store: &WorkflowDefinitionStore,
    name: &str,
    path: &str,
    origin: WorkflowCreateOrigin,
) -> Result<WorkflowDefinitionCreateResponse, WorkflowDefinitionStoreError> {
    store
        .create(
            &WorkflowDefinitionCreateRequest {
                document: saved_document(name, path),
                origin,
            },
            &author(),
            None,
        )
        .await
}

async fn create(store: &WorkflowDefinitionStore, name: &str) -> WorkflowDefinitionId {
    create_from(store, name, "notes.md", WorkflowCreateOrigin::FileImport {})
        .await
        .expect("the create commits")
        .definition_id
}

async fn hold_draft(drafts: &WorkflowDraftStore, definition_id: WorkflowDefinitionId) {
    let mut held = document("Unsaved", "draft.md");
    held["nodes"][0] = json!({
        "id": "call", "kind": "http.call", "kindVersion": 1, "name": "Call",
        "order": 0, "params": {}, "onError": "continueErrorOutput"
    });
    held["edges"][0]["target"] = json!("call");
    held["pinData"] = json!({
        "trigger": [{ "json": "old" }], "call": [{ "json": "local" }]
    });
    drafts
        .update(&WorkflowDraftUpdateRequest::Saved(
            SavedWorkflowDraftUpdateRequest {
                definition_id,
                based_on_version_number: SafeInt::new(1),
                restored_version_number: SafeInt::new(1),
                document: serde_json::from_value(held).expect("the test's draft reads"),
            },
        ))
        .await
        .expect("the draft is held");
}

fn version_count(rows: &Connection, definition_id: WorkflowDefinitionId) -> i64 {
    rows.query_row(
        "SELECT COUNT(*) FROM workflow_versions WHERE definition_id = ?1",
        [definition_id.text().as_str()],
        |row| row.get(0),
    )
    .expect("the test counts the versions")
}

fn update(definition_id: WorkflowDefinitionId, name: &str) -> WorkflowDefinitionUpdateRequest {
    WorkflowDefinitionUpdateRequest {
        definition_id,
        expected_version_number: SafeInt::new(1).expect("one is a version number"),
        document: saved_document(name, "changed.md"),
        builder_save: None,
        restored_version_number: None,
    }
}

fn definition_name(rows: &Connection, definition_id: WorkflowDefinitionId) -> String {
    rows.query_row(
        "SELECT name FROM workflow_definitions WHERE id = ?1",
        [definition_id.text().as_str()],
        |row| row.get(0),
    )
    .expect("the test reads the workflow")
}
