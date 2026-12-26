use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use secrecy::SecretString;
use serde_json::{Value, json};
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountId, ProviderAuthMode,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{PathRules, ProgramStart, Spawner, has_file_mode};
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::{
    AccountFoldersError, CurrentProviderAccount, ProviderAccountFolders, ProviderAccountReader,
};
use sidekicks_provider::pricing::receiver::TelemetryTarget;
use sidekicks_provider::pricing::receiver::bearers::{TelemetryBearers, TelemetryHolderId};
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_provider::spawn_environment::{ReservedEnvironmentNames, SessionEnvironment};
use sidekicks_std::file::atomic_write::write_file_atomically;
use sidekicks_std::port_registration::PortRegistration;

use super::ClaudeProcessLauncher;
use crate::DESCRIPTOR;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{
    ClaudeProcessEnd, ClaudeProcessLaunch, ClaudeProcessLifetime, ClaudeProcessListener,
    ClaudeStreamFrame,
};
use crate::session::transport::inbound::ClaudeInboundRequestEvent;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessEnvironmentRequest, ClaudeProcessHome,
    compose_claude_process_environment,
};
use crate::spawn::settings::private_file::compose_claude_private_files_folder;
use crate::spawn::settings::{ClaudeLaunchSettings, ClaudeSpawnSettings};

/// The token sealed for the test's account.
const SEALED_TOKEN: &str = "sk-ant-oat01-sealed-test-token-5d2e8b";

/// An accounts reader answering every account's sign-in as `mode` and the token sealed for it,
/// counting the token reads.
struct SealedToken {
    mode: ProviderAuthMode,
    tokens_read: AtomicUsize,
}

struct NoSession;

// A stand-in that records its arguments and a copy of the file its last one names, says it has,
// then waits on its input until the daemon closes it.
const SETTINGS_STAND_IN: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$RECORD/arguments"
for last; do :; done
cp "$last" "$RECORD/settings"
: > "$RECORD/recorded"
cat > /dev/null
"#;

// Killed by the document inline on the command line, by the token in an argument, by the file
// left after the process's end, by the file's mode left to the umask, by the person's hooks left
// on in a short process, which no one watches, by one token shared by every process,
// and by the token's guard dropped before the reap or kept after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_reads_its_settings_from_a_private_file_gone_at_its_end() {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let program = folder.path().join("claude-stand-in");
    write_file_atomically(&program, SETTINGS_STAND_IN, 0o755)
        .await
        .expect("the stand-in is written");
    let bearers = Arc::new(TelemetryBearers::default());
    let launcher = compose_launcher(
        folder.path(),
        Arc::new(SealedToken {
            mode: ProviderAuthMode::OauthSubscription,
            tokens_read: AtomicUsize::new(0),
        }),
        Some(TelemetryTarget::new(43_210, Arc::clone(&bearers))),
    );
    let resolve = |authorization: &str| {
        bearers
            .resolve(&DESCRIPTOR.provider_id(), Some(authorization.as_bytes()))
            .map(|admission| admission.holder())
    };

    let process = launcher
        .start(
            compose_launch(folder.path(), program.clone()),
            Arc::new(NoSession),
            None,
        )
        .await
        .expect("the process starts");
    let recorded = folder.path().join("recorded");
    poll_until(|| recorded.exists(), |is_recorded| *is_recorded).await;
    let authorization = recorded_authorization(folder.path());
    let token = authorization
        .strip_prefix("Bearer ")
        .expect("the authorization presents a bearer");

    let arguments = std::fs::read_to_string(folder.path().join("arguments"))
        .expect("the stand-in recorded its arguments");
    let arguments: Vec<&str> = arguments.lines().collect();
    let [.., flag, path] = arguments.as_slice() else {
        panic!("the process has its settings arguments: {arguments:?}");
    };
    assert_eq!(*flag, "--settings");
    let path = Path::new(path);
    assert_eq!(
        path.parent(),
        Some(compose_claude_private_files_folder(folder.path()).as_path())
    );
    assert!(
        !arguments.iter().any(|argument| argument.contains(token)),
        "no argument carries the token"
    );
    assert!(
        has_file_mode(path, 0o600).expect("the settings file is there while the process runs"),
        "the file is private to the daemon's user"
    );
    let settings: Value = serde_json::from_str(
        &std::fs::read_to_string(folder.path().join("settings"))
            .expect("the stand-in copied the file"),
    )
    .expect("the file holds the document");
    assert_eq!(
        settings["env"]["OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"],
        "http://127.0.0.1:43210/telemetry/claude/v1/logs"
    );
    assert_eq!(
        settings["env"]["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"],
        "http://127.0.0.1:43210/telemetry/claude/v1/traces"
    );
    assert_eq!(
        settings["env"]["OTEL_EXPORTER_OTLP_HEADERS"],
        format!("authorization=Bearer {token}")
    );
    assert_eq!(settings["otelHeadersHelper"], "");
    assert_eq!(settings["disableAllHooks"], true);
    assert_eq!(
        resolve(&authorization),
        Some(TelemetryHolderId::new(process.identity().spawn_sequence)),
        "the token names its own process while it runs"
    );

    let beside_folder = tempfile::tempdir().expect("a scratch folder is made");
    let beside = launcher
        .start(
            compose_launch(beside_folder.path(), program),
            Arc::new(NoSession),
            None,
        )
        .await
        .expect("the process beside it starts");
    let beside_recorded = beside_folder.path().join("recorded");
    poll_until(|| beside_recorded.exists(), |is_recorded| *is_recorded).await;
    let beside_authorization = recorded_authorization(beside_folder.path());
    assert_ne!(
        beside_authorization, authorization,
        "each process has its own token"
    );
    assert_eq!(
        resolve(&beside_authorization),
        Some(TelemetryHolderId::new(beside.identity().spawn_sequence))
    );

    process.stop(Duration::from_secs(10), None).await;
    let ended = tokio::time::timeout(Duration::from_secs(30), process.exited())
        .await
        .expect("the stand-in exits once its input closes");
    assert!(ended.is_ok(), "{ended:?}");
    poll_until(|| path.exists(), |is_there| !*is_there).await;
    assert_eq!(
        resolve(&authorization),
        None,
        "a reaped process's token is refused"
    );
    assert!(
        resolve(&beside_authorization).is_some(),
        "the process beside it keeps its own"
    );
    beside.stop(Duration::from_secs(10), None).await;
}

// Killed by the token placed in the process's environment, which the model's command inherits,
// and by a descriptor left readable: a write end left open never lets the stand-in's read end, and
// a descriptor the command could read again would hand it the token. Also killed by a start that
// hands no token, where the stand-in reads none.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_the_model_runs_on_a_token_account_reads_no_token() {
    let (folder, _accounts) = run_stand_in(ProviderAuthMode::OauthToken).await;

    let recorded =
        |name| std::fs::read_to_string(folder.path().join(name)).expect("the stand-in recorded it");
    assert_eq!(
        recorded("handed"),
        SEALED_TOKEN,
        "the process is handed its token"
    );
    let command_environment = recorded("command-environment");
    assert!(
        command_environment.contains("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR="),
        "the command's environment is recorded whole: {command_environment}"
    );
    assert!(
        !command_environment.contains(SEALED_TOKEN),
        "the command's environment holds no token"
    );
    assert!(
        !recorded("command-descriptor").contains(SEALED_TOKEN),
        "the command reads no token from the inherited descriptor"
    );
}

// A stand-in that records the token handed on its descriptor, its whole environment and a copy
// of the settings file its last argument names, then exits.
const ACCOUNT_STAND_IN: &str = r#"#!/bin/bash
cat <&"$CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR" > "$RECORD/handed"
env > "$RECORD/environment"
for last; do :; done
cp "$last" "$RECORD/settings"
"#;

// Killed by a sign-in or routing variable of the person's shell reaching the process, by one of
// the copy's sign-in, routing or helper settings left unpinned, which would bill the person's key
// or send the account's requests to their gateway, by a telemetry endpoint left on,
// by an override that hides installed plugins, and by the token's descriptor pinned in the document, where it would blank the pipe the
// account's token arrives on.
#[tokio::test(flavor = "multi_thread")]
async fn an_account_process_signs_in_as_the_account_over_the_persons_settings_copy() {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let program = folder.path().join("claude-stand-in");
    write_file_atomically(&program, ACCOUNT_STAND_IN, 0o755)
        .await
        .expect("the stand-in is written");
    let account_home = folder.path().join("accounts").join("one");
    std::fs::create_dir_all(&account_home).expect("the account's home is made");
    let person_key = "sk-ant-api03-person-key";
    let person_gateway = "http://127.0.0.1:9/person-gateway";
    std::fs::write(
        account_home.join("settings.json"),
        json!({
            "env": {
                "ANTHROPIC_API_KEY": person_key,
                "ANTHROPIC_BASE_URL": person_gateway,
                "CLAUDE_CODE_USE_GATEWAY": "1",
                "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT": "http://127.0.0.1:9/person-metrics",
                "DISABLE_TELEMETRY": "1",
            },
            "apiKeyHelper": "/person/key-helper",
            "enabledPlugins": {"person-plugin@market": true, "off-plugin@market": false},
        })
        .to_string(),
    )
    .expect("the copy is written");
    let base = [
        ("PATH", "/usr/bin:/bin"),
        ("RECORD", &*folder.path().to_string_lossy()),
        ("ANTHROPIC_API_KEY", person_key),
        ("ANTHROPIC_BASE_URL", person_gateway),
    ]
    .map(|(name, value)| (name.to_owned(), value.to_owned()));
    let reserved_names = ReservedEnvironmentNames::of_providers(&[&DESCRIPTOR]);
    let environment = compose_claude_process_environment(
        ClaudeProcessEnvironmentRequest {
            session: SessionEnvironment {
                base: &base,
                every_project_rows: &[],
                project_rows: &[],
                reserved_names: &reserved_names,
                rules: PathRules::NATIVE,
            },
            deny_env_vars: &[],
            home: ClaudeProcessHome::Account {
                folders: &ClaudeAccountFolders {
                    config_folder: account_home.to_string_lossy().into_owned(),
                    credential_store_folder: account_home.join("store").to_string_lossy().into(),
                },
            },
            provider_scratch_folder: folder.path(),
        },
        &[],
    )
    .expect("the environment composes");
    let launcher = compose_launcher(
        folder.path(),
        Arc::new(SealedToken {
            mode: ProviderAuthMode::OauthToken,
            tokens_read: AtomicUsize::new(0),
        }),
        None,
    );
    let mut launch = compose_launch(folder.path(), program);
    launch.environment = environment;

    let process = launcher
        .start(launch, Arc::new(NoSession), None)
        .await
        .expect("the process starts");
    let ended = tokio::time::timeout(Duration::from_secs(30), process.exited())
        .await
        .expect("the stand-in exits");

    assert!(ended.is_ok(), "{ended:?}");
    let recorded =
        |name| std::fs::read_to_string(folder.path().join(name)).expect("the stand-in recorded it");
    assert_eq!(
        recorded("handed"),
        SEALED_TOKEN,
        "it signs in with the account's token"
    );
    let environment = recorded("environment");
    assert!(!environment.contains(person_key), "{environment}");
    assert!(!environment.contains(person_gateway), "{environment}");
    let settings: Value = serde_json::from_str(&recorded("settings")).expect("the document");
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "CLAUDE_CODE_USE_GATEWAY",
        "CLAUDE_CODE_USE_BEDROCK",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    ] {
        assert_eq!(settings["env"][name], "", "{name}");
    }
    assert_eq!(
        settings["env"]["CLAUDE_CONFIG_DIR"],
        account_home.to_string_lossy().as_ref()
    );
    assert_eq!(
        settings["env"].get("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR"),
        None
    );
    assert_eq!(
        settings["env"].get("DISABLE_TELEMETRY"),
        None,
        "the person's opt-out stays"
    );
    assert_eq!(settings["apiKeyHelper"], "");
    assert!(settings.get("enabledPlugins").is_none());
    assert!(environment.contains("CLAUDE_CODE_SYNC_PLUGIN_INSTALL=1"));
    assert_eq!(settings["disableRemoteControl"], true);
}

impl ProviderAccountReader for SealedToken {
    fn resolve_account_folders(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<ProviderAccountFolders, AccountFoldersError>> {
        async { Err(AccountFoldersError::NotFound) }.boxed()
    }

    fn current_account(
        &self,
        _provider_id: ProviderId,
    ) -> BoxFuture<'_, Result<CurrentProviderAccount, Box<dyn Error + Send + Sync>>> {
        async { Ok(CurrentProviderAccount::NoneRegistered) }.boxed()
    }

    fn read_credential_generation(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<CredentialGeneration, Box<dyn Error + Send + Sync>>> {
        async { Err("no generation in this test".into()) }.boxed()
    }

    fn read_observed_auth_mode(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<ProviderAuthMode>, Box<dyn Error + Send + Sync>>> {
        let mode = self.mode;
        async move { Ok(Some(mode)) }.boxed()
    }

    fn read_sealed_token(
        &self,
        _provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<SecretString>, Box<dyn Error + Send + Sync>>> {
        self.tokens_read.fetch_add(1, Ordering::SeqCst);
        async { Ok(Some(SecretString::from(SEALED_TOKEN))) }.boxed()
    }
}

impl ClaudeProcessListener for NoSession {
    fn take_frame(&self, _frame: ClaudeStreamFrame) {}

    fn take_request(&self, _event: ClaudeInboundRequestEvent) {}

    fn take_exit(&self, _end: ClaudeProcessEnd) {}

    fn is_turn_ending(&self, _frame: &ClaudeStreamFrame) -> bool {
        true
    }
}

// A stand-in that reads its token from the descriptor its environment names, as Claude Code does,
// keeps that descriptor open, and runs a command as the model would, which records its whole
// environment and what it reads from the same descriptor number.
const STAND_IN: &str = r#"#!/bin/bash
handed=$(cat <&"$CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR")
printf '%s' "$handed" > "$RECORD/handed"
bash -c 'env > "$RECORD/command-environment"; '\
'cat <&"$CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR" > "$RECORD/command-descriptor" 2>&1'
"#;

// Starts the stand-in through a launcher whose accounts answer every sign-in as `mode`, for a
// launch naming an account and carrying no token, and waits for it to exit; answers the folder
// it recorded in and the accounts reader.
async fn run_stand_in(mode: ProviderAuthMode) -> (tempfile::TempDir, Arc<SealedToken>) {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let program = folder.path().join("claude-stand-in");
    write_file_atomically(&program, STAND_IN, 0o755)
        .await
        .expect("the stand-in is written");
    let accounts = Arc::new(SealedToken {
        mode,
        tokens_read: AtomicUsize::new(0),
    });
    let launcher = compose_launcher(
        folder.path(),
        Arc::clone(&accounts) as Arc<dyn ProviderAccountReader>,
        None,
    );

    let process = launcher
        .start(
            compose_launch(folder.path(), program),
            Arc::new(NoSession),
            None,
        )
        .await
        .expect("the process starts");
    let ended = tokio::time::timeout(Duration::from_secs(30), process.exited())
        .await
        .expect("the stand-in reads its token to the end and exits");
    assert!(ended.is_ok(), "{ended:?}");
    (folder, accounts)
}

// A launcher whose data folder is `folder`, reading accounts through `accounts` and with `target`
// registered where given.
fn compose_launcher(
    folder: &Path,
    accounts: Arc<dyn ProviderAccountReader>,
    target: Option<TelemetryTarget>,
) -> ClaudeProcessLauncher {
    let provider_accounts = PortRegistration::new("provider accounts");
    provider_accounts
        .register(accounts)
        .expect("a new registration takes its port");
    let telemetry_target = PortRegistration::new("telemetry target");
    if let Some(target) = target {
        telemetry_target
            .register(Arc::new(target))
            .expect("a new registration takes its port");
    }
    ClaudeProcessLauncher::new(
        Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts"),
        Arc::new(UnrecordedChildren),
        Arc::new(ProviderProcessRegistry::default()),
        Arc::new(provider_accounts),
        Arc::new(telemetry_target),
        DriverPorts::new().raw_provider_messages,
        folder,
    )
}

// A launch of `program` on the test's account with a short process's settings, recording into
// `folder`.
fn compose_launch(folder: &Path, program: PathBuf) -> ClaudeProcessLaunch {
    ClaudeProcessLaunch {
        lifetime: ClaudeProcessLifetime::Short,
        guest: None,
        start: ProgramStart {
            program,
            leading_arguments: Vec::new(),
        },
        arguments: Vec::new(),
        settings: ClaudeLaunchSettings::Daemon(Box::new(ClaudeSpawnSettings::short_process())),
        project_tool_servers: None,
        environment: vec![
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("RECORD".to_owned(), folder.to_string_lossy().into_owned()),
        ],
        working_folder: PathBuf::from(folder),
        provider_session_id: "conversation".to_owned(),
        account: ClaudeProcessAccount::new(Some(test_provider_account_id())),
        token: None,
        telemetry_target: None,
    }
}

// The `Authorization` value the copied settings document in `folder` presents its exports with.
fn recorded_authorization(folder: &Path) -> String {
    let settings: Value = serde_json::from_str(
        &std::fs::read_to_string(folder.join("settings")).expect("the stand-in copied the file"),
    )
    .expect("the file holds the document");
    settings["env"]["OTEL_EXPORTER_OTLP_HEADERS"]
        .as_str()
        .and_then(|headers| headers.strip_prefix("authorization="))
        .expect("the document presents an authorization")
        .to_owned()
}
