use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use sidekicks_provider::account::memory_import::test_fixture::{
    Fixture, imported_count, snapshot, write,
};
use sidekicks_provider::account::memory_import::{MemoryImportError, project_notes};
use sidekicks_provider::driver::contract::account::ProviderMemoryImportLegs;
use sidekicks_store::data_folder::agent_memory_folder;

use crate::account::test_account_legs;
use crate::descriptor::find_claude_descriptor;
use crate::session::scripted::claude_test_driver_services;

// Claude Code's legs reading the person's own configuration folder through the environment's
// `CLAUDE_CONFIG_DIR`, as the person's own Claude Code reads it.
fn claude_legs(fixture: &Fixture) -> Arc<dyn ProviderMemoryImportLegs> {
    let mut services = claude_test_driver_services();
    services.data_folder = fixture.data_folder.path().to_owned();
    services.provider_scratch_folder = fixture.data_folder.path().join("provider-scratch");
    services.home_folder = fixture.own_home.path().to_owned();
    services.base_environment = sidekicks_platforms::LoginEnvironment::fixed([(
        "CLAUDE_CONFIG_DIR".to_owned(),
        claude_folder(fixture).display().to_string(),
    )]);
    Arc::new(test_account_legs(&services, Weak::new()))
}

fn claude_folder(fixture: &Fixture) -> PathBuf {
    fixture.own_home.path().join(".claude")
}

#[tokio::test]
async fn memory_import_preserves_both_stores_and_can_only_run_once() {
    let fixture = Fixture::new(Arc::new(find_claude_descriptor)).await;
    let own = claude_folder(&fixture);
    write(&own.join("projects/-work-app/memory/MEMORY.md"), b"index");
    write(
        &own.join("projects/-work-app/memory/topics/build.md"),
        b"build notes",
    );
    let (project, cwd) = fixture.attach_project();
    let header = serde_json::json!({"cwd": cwd});
    write(
        &own.join("projects/-work-app/session.jsonl"),
        format!("{header}\n").as_bytes(),
    );
    write(&own.join("projects/-work-other/session.jsonl"), b"{}");
    write(&own.join("agent-memory/reviewer/notes.md"), b"review notes");
    let account = fixture.account("claude").await;
    let home = account.credential_home.path().to_owned();
    let project_memory = project_notes(
        fixture.data_folder.path(),
        &crate::DESCRIPTOR,
        None,
        project,
    );
    write(&project_memory.join("account-only.md"), b"the account's");
    write(
        &own.join("agent-memory/reviewer/style.md"),
        b"the person's style",
    );
    let shared = agent_memory_folder(fixture.data_folder.path());
    write(&shared.join("reviewer/style.md"), b"the agent's style");
    let before = snapshot(&own);
    let legs = claude_legs(&fixture);

    let outcome = fixture
        .import(&legs, &account)
        .await
        .expect("the memory is imported");

    assert_eq!(snapshot(&own), before);
    assert_eq!(imported_count(&outcome), Some(3));
    assert!(!home.join("projects/-work-app/memory").exists());
    assert_eq!(
        fs::read(project_memory.join("MEMORY.md")).expect("copied"),
        b"index"
    );
    assert_eq!(
        fs::read(project_memory.join("topics/build.md")).expect("copied"),
        b"build notes"
    );
    assert!(!home.join("projects/-work-app/session.jsonl").exists());
    assert!(!home.join("projects/-work-other").exists());
    assert_eq!(
        fs::read(shared.join("reviewer/notes.md")).expect("copied"),
        b"review notes"
    );
    assert_eq!(
        fs::read(shared.join("reviewer/style.md")).expect("kept"),
        b"the agent's style"
    );
    assert_eq!(
        fs::read(project_memory.join("account-only.md")).expect("kept"),
        b"the account's"
    );
    write(
        &own.join("projects/-work-app/memory/later.md"),
        b"written since",
    );

    let second = fixture.import(&legs, &account).await;

    assert!(
        matches!(second, Err(MemoryImportError::AlreadyImported)),
        "{second:?}"
    );
    assert!(!project_memory.join("later.md").exists());
    let stored = fixture
        .registry()
        .read(account.account_id)
        .await
        .expect("the account reads");
    assert_eq!(stored.memory_import, Some(outcome));
}
