//! Codex's two memory stores, its first `memories/` and its second `memories_v2/`, and the rule
//! that picks one for a home; and the memory import of the store Codex picks for the person, into
//! the same store of the account home and of the switching home, which holds the memories of every
//! session that follows the current account whichever account pays for it. Neither home carries
//! the person's config, so the folders standing in each then pick that store there.

use std::io;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use sidekicks_provider::driver::contract::account::MemoryImportStore;
use sidekicks_provider::wsl::GuestHome;
use tokio::runtime::Handle;

use crate::account::CodexAccountLegs;
use crate::app_server_protocol::{EXPERIMENTAL_FEATURE_LIST_METHOD, ExperimentalFeatureListParams};
use crate::config_read::read_codex_config;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::registry::{CodexServiceRegistry, personal_folder, switching_home};
use crate::session::errors::CodexError;
use crate::thread::settings::memories::CODEX_MEMORIES_FEATURE;
use crate::transport::connection::{
    CodexAppServerConnection, CodexPageCursors, read_codex_object, unreadable_reply,
};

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

// One page of `experimentalFeature/list`, as far as each feature's name and whether it is on.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexFeaturePage {
    data: Vec<CodexFeatureRow>,
    next_cursor: Option<String>,
}

// One feature as Codex lists it: its name and whether Codex has it on.
#[derive(Deserialize)]
struct CodexFeatureRow {
    name: String,
    enabled: bool,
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
    if let Some(store) = settings.version {
        return store;
    }
    if settings.is_memory_feature_on
        && settings.dual_write != Some(false)
        && matches!(
            tokio::fs::try_exists(codex_home.join(CodexMemoryStore::First.folder_name())).await,
            Ok(false)
        )
    {
        return CodexMemoryStore::Second;
    }
    CodexMemoryStore::First
}

/// The person's own Codex memory store, the one Codex picks for them by the settings it reports
/// for them, with the same store of the two homes it lands in for the account whose home is
/// `home`; a store the person does not have is skipped by the import. Asks Codex for the person's
/// settings, and fails as that read fails.
pub(super) fn codex_memory_import_stores(
    legs: &CodexAccountLegs,
    home: &Path,
    guest: Option<&Arc<GuestHome>>,
) -> io::Result<Vec<MemoryImportStore>> {
    let (personal, data) = match guest {
        Some(guest) => (personal_folder(guest), &guest.data),
        None => (
            legs.registry.personal_home(),
            &legs.dependencies.data_folder,
        ),
    };
    let host_personal = guest.map_or_else(|| personal.clone(), |guest| guest.host_path(&personal));
    let store = Handle::current().block_on(read_personal_memory_store(
        &legs.registry,
        guest,
        &host_personal,
    ))?;
    let folder = store.folder_name();
    Ok(vec![MemoryImportStore {
        source: personal.join(folder),
        destinations: vec![home.join(folder), switching_home(data).join(folder)],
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

// The store Codex picks for the person's own folder `personal_home`, by the config Codex loads
// there for no project folder and the memory feature's switch it reports for that config. Fails
// as either read fails, and as a setting of a type Codex does not read.
async fn read_personal_memory_store(
    registry: &CodexServiceRegistry,
    guest: Option<&Arc<GuestHome>>,
    personal_home: &Path,
) -> io::Result<CodexMemoryStore> {
    let (config, is_memory_feature_on) = registry
        .read_on_personal_folder(guest, PersonalFolderRead::Config, |service| async move {
            let connection = service.connection()?;
            let config = read_codex_config::<Value>(&connection, None, false).await?;
            let is_memory_feature_on = read_memory_feature_switch(&connection, None).await?;
            Ok((config.config, is_memory_feature_on))
        })
        .await
        .map_err(io::Error::other)?;
    let settings = CodexMemorySettings::read(config, is_memory_feature_on)?;
    Ok(resolve_codex_memory_store(personal_home, settings).await)
}

/// Whether Codex has the memory feature on, as the `memories` row of the feature list it gives for
/// the loaded conversation `thread_id` reports it, that conversation's config deciding, or for no
/// conversation, the config it loads for no project folder deciding; off where the
/// list ends with no such row, since Codex lists every feature it has. Fails as a request fails,
/// and with `CodexError::Transport` for a page it cannot read or a page naming the cursor it was
/// sent.
pub(crate) async fn read_memory_feature_switch(
    connection: &CodexAppServerConnection,
    thread_id: Option<String>,
) -> Result<bool, CodexError> {
    let mut cursor = None;
    let mut cursors = CodexPageCursors::default();
    loop {
        let reply = connection
            .request(
                EXPERIMENTAL_FEATURE_LIST_METHOD,
                &ExperimentalFeatureListParams {
                    compact: None,
                    cursor: cursor.clone(),
                    limit: None,
                    names: None,
                    thread_id: thread_id.clone(),
                },
            )
            .await?;
        let page = read_codex_object::<CodexFeaturePage>(reply.get())
            .ok_or_else(|| unreadable_reply(EXPERIMENTAL_FEATURE_LIST_METHOD))?;
        if let Some(row) = page
            .data
            .iter()
            .find(|row| row.name == CODEX_MEMORIES_FEATURE)
        {
            return Ok(row.enabled);
        }
        cursor = cursors.next(EXPERIMENTAL_FEATURE_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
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
    // Codex's own memories land in the account's home and in the switching home, each file
    // counted once, a file the switching home already holds kept, and the person's own folder left
    // as it was. Killed by the switching home left out, by a file counted per home, by an overwrite
    // there, by a config read sent with a folder, and by a feature list read for a conversation.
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
            answer_memory_reads(&mut scripted, &config),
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
        let switching = switching_home(&scripted.dependencies.data_folder);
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
