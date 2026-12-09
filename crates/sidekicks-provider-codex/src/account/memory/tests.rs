use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_provider::account::memory_import::test_fixture::{
    Fixture, imported_count, snapshot, write,
};
use sidekicks_provider::account::registry::open_test_registry;
use sidekicks_provider::driver::contract::account::ProviderMemoryImportLegs;
use sidekicks_provider::driver::test_registry::NothingServed;
use sidekicks_std::port_registration::PortRegistration;

use crate::account::CodexAccountLegs;
use crate::descriptor::find_codex_descriptor;
use crate::rate_limits::CodexRateLimitFiling;
use crate::service::registry::{CodexServiceRegistry, OneHome, switching_home};
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_terminal_service,
};
// Codex's own memories land in the account's home and in the switching home, each file counted
// once, a file the switching home already holds kept, and the person's own folder left as it was.
// Killed by the switching home left out, by a file counted per home, by an overwrite there, and by
// a config read sent with a folder.
#[tokio::test(flavor = "multi_thread")]
async fn codex_memories_land_in_the_account_and_switching_homes_and_count_once() {
    let fixture = Fixture::new(Arc::new(find_codex_descriptor)).await;
    let (legs, switching_home, mut scripted) = codex_legs(&fixture).await;
    let own = scripted.service.home().codex_home.clone();
    write(&own.join("memories/one.md"), b"one");
    write(&own.join("memories/two.md"), b"two");
    let switching = switching_home.join("memories");
    write(&switching.join("two.md"), b"another account's");
    let account = fixture.account("codex").await;
    let before = snapshot(&own);
    let config = json!({"config": {}, "origins": {}});

    let (outcome, ()) = tokio::join!(
        fixture.import(&legs, &account),
        answer_config_read(&mut scripted, &config),
    );
    let outcome = outcome.expect("the memory is imported");

    assert_eq!(snapshot(&own), before);
    assert_eq!(imported_count(&outcome), Some(2));
    let memories = account.credential_home.path().join("memories");
    assert_eq!(fs::read(memories.join("one.md")).expect("copied"), b"one");
    assert_eq!(fs::read(memories.join("two.md")).expect("copied"), b"two");
    assert_eq!(fs::read(switching.join("one.md")).expect("copied"), b"one");
    assert_eq!(
        fs::read(switching.join("two.md")).expect("kept"),
        b"another account's"
    );
}

// The memory import's legs over a registry holding the scripted terminal service on the person's
// own Codex folder, which is that service's own home; answers the legs, the switching home, and
// the scripted service, whose connection the test answers.
async fn codex_legs(
    fixture: &Fixture,
) -> (
    Arc<dyn ProviderMemoryImportLegs>,
    PathBuf,
    ScriptedCodexService,
) {
    let scripted = start_scripted_terminal_service();
    let registry = CodexServiceRegistry::holding_on(
        &scripted,
        Arc::new(OneHome(scripted.service.home().clone())),
    );
    let accounts = Arc::new(PortRegistration::new("provider account registry"));
    let (account_registry, _writer) = open_test_registry(
        &fixture.database,
        fixture.data_folder.path(),
        Arc::new(find_codex_descriptor),
    )
    .await;
    assert!(accounts.register(Arc::new(account_registry)).is_ok());
    let legs: Arc<dyn ProviderMemoryImportLegs> = CodexAccountLegs::new(
        registry,
        Arc::clone(&scripted.dependencies),
        CodexRateLimitFiling::new(Arc::new(PortRegistration::new("usage"))),
        accounts,
        Arc::new(NothingServed),
        Arc::new(PortRegistration::new("account home lock")),
    );
    let switching = switching_home(&scripted.dependencies.data_folder);
    (legs, switching, scripted)
}

// Answers the import's config read on `scripted` with `config`, asserting it is Codex's config
// read for no project folder, then its requirements read with none set.
async fn answer_config_read(scripted: &mut ScriptedCodexService, config: &Value) {
    let config_read = scripted.script.next_sent().await;
    assert_eq!(config_read["method"], "config/read", "{config_read}");
    assert!(config_read["params"]["cwd"].is_null(), "{config_read}");
    scripted.script.answer(&config_read, config);
    let requirements_read = scripted.script.next_sent().await;
    assert_eq!(
        requirements_read["method"], "configRequirements/read",
        "{requirements_read}"
    );
    scripted
        .script
        .answer(&requirements_read, &json!({"requirements": null}));
}
