//! Resolve the personal store Codex selected. Only summaries attributed to an attached
//! project are eligible for import. Codex owns generation and both native stores.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sidekicks_platforms::DirectoryIdentity;
use sidekicks_provider::driver::contract::account::{MemoryImportStore, MemoryImportTarget};
use sidekicks_provider::wsl::GuestHome;
use tokio::runtime::Handle;

use crate::account::CodexAccountLegs;
use crate::config_read::{read_codex_config, read_feature_switch};
use crate::service::registry::CodexServiceRegistry;
use crate::thread::settings::memories::CODEX_MEMORIES_FEATURE;

/// One of a Codex home's two memory stores: the first, `memories/`, which
/// `memories.version = "v1"` names, or the second, `memories_v2/`, which `"v2"` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub(crate) enum CodexMemoryStore {
    /// The first store, `memories/`.
    #[serde(rename = "v1")]
    First,
    /// The second store, `memories_v2/`.
    #[serde(rename = "v2")]
    Second,
}

// What a Codex config sets of the memory stores; an absent or `null` key is unset, and every other
// key is left unread.
#[derive(Deserialize)]
struct CodexMemoryConfig {
    memories: Option<CodexMemoryTable>,
}

// The memory table: the store it names and whether both stores are written.
#[derive(Deserialize)]
struct CodexMemoryTable {
    version: Option<CodexMemoryStore>,
    dual_write: Option<bool>,
}

/// The three settings Codex picks a home's memory store by: the two its config sets and the
/// memory feature's switch as its feature list reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodexMemorySettings {
    // The store `memories.version` names; `None` where it is unset.
    version: Option<CodexMemoryStore>,
    // Whether Codex has the memory feature on.
    is_memory_feature_on: bool,
    // `memories.dual_write` as set; `None` where it is unset, which Codex reads as not `false`.
    dual_write: Option<bool>,
}

impl CodexMemoryStore {
    /// The store's folder in a Codex home.
    pub(crate) fn folder_name(self) -> &'static str {
        match self {
            Self::First => "memories",
            Self::Second => "memories_v2",
        }
    }
}

impl CodexMemorySettings {
    // The fallback applies only to an unspecified version with dual writes enabled.
    fn stores(self) -> (CodexMemoryStore, Option<CodexMemoryStore>) {
        if let Some(store) = self.version {
            return (store, None);
        }
        let fallback = (self.is_memory_feature_on && self.dual_write != Some(false))
            .then_some(CodexMemoryStore::Second);
        (CodexMemoryStore::First, fallback)
    }

    /// Reads the settings from `config`, a `config/read` reply's effective config, with
    /// `is_memory_feature_on`, the memory feature's switch as Codex's feature list reports it.
    /// Fails with the path of a value of a type Codex does not read there.
    pub(crate) fn read(config: Value, is_memory_feature_on: bool) -> io::Result<Self> {
        let config: CodexMemoryConfig = read_effective_config(config)?;
        let memories = config.memories;
        Ok(Self {
            version: memories.as_ref().and_then(|table| table.version),
            is_memory_feature_on,
            dual_write: memories.and_then(|table| table.dual_write),
        })
    }
}

/// The store Codex reads and writes in `codex_home` under `settings`: the one `memories.version`
/// names; else the second where the memory feature is on, `dual_write` is not `false` and the home
/// holds no first store; else the first, a failed check of the home's folder counting as the
/// first's, as Codex fails closed.
pub(crate) async fn resolve_codex_memory_store(
    codex_home: &Path,
    settings: CodexMemorySettings,
) -> CodexMemoryStore {
    let (preferred, fallback) = settings.stores();
    if let Some(fallback) = fallback
        && matches!(
            tokio::fs::try_exists(codex_home.join(preferred.folder_name())).await,
            Ok(false)
        )
    {
        return fallback;
    }
    preferred
}

/// Select the store using the personal profile's own reported settings and files.
/// Both versions emit the same per-conversation header before the summary body.
pub(super) fn codex_memory_import_stores(
    legs: &CodexAccountLegs,
    guest: Option<&Arc<GuestHome>>,
) -> io::Result<Vec<MemoryImportStore>> {
    let Some((profile, profile_identity, settings)) =
        Handle::current().block_on(read_personal_memory_settings(&legs.registry, guest))?
    else {
        return Ok(Vec::new());
    };
    let (store, fallback) = settings.stores();
    Ok(vec![MemoryImportStore {
        profile,
        folder: store.folder_name().to_owned(),
        target: MemoryImportTarget::ProjectSummaries {
            profile_identity,
            summaries: "rollout_summaries".to_owned(),
            header: ["thread_id", "updated_at", "rollout_path", "cwd"]
                .map(str::to_owned)
                .into(),
            optional_field: "git_branch".to_owned(),
            if_missing: fallback.map(|store| store.folder_name().to_owned()),
        },
    }])
}

/// `value`, Codex's effective config, read as `Shape`; fails with the path of a value of a type
/// Codex does not read there, never the value, which may be a secret.
pub(crate) fn read_effective_config<Shape: DeserializeOwned>(value: Value) -> io::Result<Shape> {
    serde_path_to_error::deserialize(value).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Codex's effective config holds a value of a type Codex does not read at `{}`",
                error.path()
            ),
        )
    })
}

// Read the person's effective config and feature switch for no project.
async fn read_personal_memory_settings(
    registry: &CodexServiceRegistry,
    guest: Option<&Arc<GuestHome>>,
) -> io::Result<Option<(PathBuf, DirectoryIdentity, CodexMemorySettings)>> {
    let Some((held, profile, identity)) = registry.hold_personal_import(guest).await? else {
        return Ok(None);
    };
    let service = held.service();
    let connection = service.connection().map_err(io::Error::other)?;
    let config = read_codex_config::<Value>(&connection, None, false)
        .await
        .map_err(io::Error::other)?;
    let enabled = read_feature_switch(&connection, None, CODEX_MEMORIES_FEATURE)
        .await
        .map_err(io::Error::other)?
        .unwrap_or(false);
    let settings = CodexMemorySettings::read(config.config, enabled)?;
    Ok(Some((profile, identity, settings)))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use serde_json::{Value, json};
    use sidekicks_provider::account::memory_import::project_notes;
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

    // One import of the project's notes, preserving the original, any existing note and
    // both private stores. The settings reads must still name no project or conversation.
    #[tokio::test(flavor = "multi_thread")]
    async fn codex_summaries_land_in_the_shared_project_and_count_once() {
        let fixture = Fixture::new(Arc::new(find_codex_descriptor)).await;
        let (legs, switching_home, mut scripted) = codex_legs(&fixture).await;
        let own = scripted.service.home().codex_home.clone();
        let (project, cwd) = fixture.attach_project();
        let folder = "memories/rollout_summaries";
        let memories = project_notes(
            fixture.data_folder.path(),
            &crate::DESCRIPTOR,
            None,
            project,
        )
        .join(folder);
        for title in ["one", "two", "three"] {
            let summary = format!(
                "thread_id: {title}\nupdated_at: 2026-09-01T00:00:00Z\nrollout_path: original\ncwd: {cwd}\n\n{title}\n"
            );
            write(
                &own.join(folder).join(format!("{title}.md")),
                summary.as_bytes(),
            );
        }
        write(&memories.join("two.md"), b"existing");
        let switching = switching_home.join("memories");
        write(&switching.join("two.md"), b"another account's");
        let account = fixture.account("codex").await;
        let before = snapshot(&own);
        let config = json!({"config": {}, "origins": {}});

        let (outcome, ()) = tokio::join!(
            fixture.import(&legs, &account),
            answer_memory_reads(&mut scripted, &config),
        );
        let outcome = outcome.expect("the memory is imported");

        assert_eq!(snapshot(&own), before);
        assert_eq!(imported_count(&outcome), Some(2));
        assert_eq!(fs::read(memories.join("one.md")).expect("copied"), b"one\n");
        assert_eq!(
            fs::read(memories.join("two.md")).expect("kept"),
            b"existing"
        );
        assert_eq!(
            fs::read(memories.join("three.md")).expect("copied"),
            b"three\n"
        );
        assert!(!account.credential_home.path().join(folder).exists());
        assert!(!switching.join("rollout_summaries").exists());
        assert_eq!(
            fs::read(switching.join("two.md")).expect("kept"),
            b"another account's"
        );
    }

    // The memory import's legs over a registry holding the scripted terminal service on the
    // person's own Codex folder, which is that service's own home; answers the legs, the switching
    // home, and the scripted service, whose connection the test answers.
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
        let switching = switching_home(fixture.data_folder.path());
        (legs, switching, scripted)
    }

    // Answers the import's config read on `scripted` with `config`, asserting it is Codex's config
    // read for no project folder, then its feature list, asserting it names no conversation, with
    // the memory feature off.
    async fn answer_memory_reads(scripted: &mut ScriptedCodexService, config: &Value) {
        let config_read = scripted.script.next_sent().await;
        assert_eq!(config_read["method"], "config/read", "{config_read}");
        assert!(config_read["params"]["cwd"].is_null(), "{config_read}");
        scripted.script.answer(&config_read, config);
        let feature_list = scripted.script.next_sent().await;
        assert_eq!(
            feature_list["method"], "experimentalFeature/list",
            "{feature_list}"
        );
        assert!(
            feature_list["params"]["threadId"].is_null(),
            "{feature_list}"
        );
        scripted.script.answer(
            &feature_list,
            &json!({
                "data": [{
                    "name": "memories",
                    "stage": "stable",
                    "enabled": false,
                    "defaultEnabled": false,
                }],
                "nextCursor": null,
            }),
        );
    }
}
