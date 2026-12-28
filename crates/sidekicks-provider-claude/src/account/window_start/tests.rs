use std::path::Path;
use std::sync::{Arc, Weak};

use sidekicks_contracts::provider::account::record::CredentialGeneration;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::real_path;
use sidekicks_provider::driver::contract::account::{
    ProviderWindowTurnLegs, WindowScope, WindowTurnAnswer, WindowTurnReceipt,
};
use sidekicks_provider::driver::test_registry::TestProviderAccounts;
use sidekicks_provider::driver::{
    CurrentProviderAccount, ProviderAccountFolders, ProviderAccountReader,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::file::atomic_write::write_file_atomically;

use super::{CLAUDE_WINDOW_TURN_ARGUMENTS, CLAUDE_WINDOW_TURN_FOLDER, CLAUDE_WINDOW_TURN_LINE};
use crate::DESCRIPTOR;
use crate::account::test_account_legs;
use crate::mcp::organization::has_readable_managed_mcp_file;
use crate::session::scripted::claude_test_driver_services;
use crate::spawn::arguments::CLAUDE_NO_MCP_SERVERS;

/// The model the stand-in's start names.
const RESOLVED_MODEL: &str = "claude-haiku-5-5";

// A stand-in for Claude Code: it records its command line one argument a line, its homes, its
// folder and any token handed on its pipe; reads its input to the end, as a
// line given beside a piped input does; writes a session file into its configuration folder unless
// told to keep none, then reports a successful run with usage.
fn stand_in(record: &Path) -> String {
    format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > '{record}.arguments'
handed=''
if [ -n "$CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR" ]; then
  handed=$(cat <&"$CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR")
fi
printf '%s\n%s\n%s\n%s\n' "$CLAUDE_CONFIG_DIR" "$CLAUDE_SECURESTORAGE_CONFIG_DIR" "$PWD" \
  "$handed" > '{record}.homes'
for argument in "$@"; do
  if [ "$argument" = '--input-format' ]; then
    IFS= read -r request
    request_id=$(printf '%s\n' "$request" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
    printf '%s\n' '{{"type":"control_response","response":{{"subtype":"success","request_id":"'"$request_id"'","response":{{"models":[{{"value":"haiku","resolvedModel":"{RESOLVED_MODEL}","supportsEffort":true,"supportedEffortLevels":["low"]}}]}}}}}}'
    cat > /dev/null
    exit
  fi
done
cat > /dev/null
kept=yes
for argument in "$@"; do
  [ "$argument" = '--no-session-persistence' ] && kept=no
done
if [ "$kept" = yes ]; then
  mkdir -p "$CLAUDE_CONFIG_DIR/projects/window" "$CLAUDE_SECURESTORAGE_CONFIG_DIR/projects"
  printf '{{}}\n' > "$CLAUDE_CONFIG_DIR/projects/window/session.jsonl"
  printf '{{}}\n' > "$CLAUDE_SECURESTORAGE_CONFIG_DIR/projects/session.jsonl"
fi
printf '%s\n' '{{"type":"system","subtype":"init","model":"{RESOLVED_MODEL}","session_id":"s"}}'
printf '%s\n' '{{"type":"rate_limit_event","rate_limit_info":{{"unifiedWindows":{{'\
'"five_hour":{{"utilization":0.25,"resetsAt":1790125200}},'\
'"seven_day":{{"utilization":0.5,"resetsAt":1790524800}}}}}},"session_id":"s"}}'
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"result":"ok",'\
'"usage":{{"input_tokens":395,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,'\
'"output_tokens":51}},"session_id":"s"}}'
"#,
        record = record.display()
    )
}

// A quota window opens on the account store with a temporary configuration, no MCP tools,
// and no saved session. The driver meters the one request it reports.
#[tokio::test(flavor = "multi_thread")]
async fn the_smallest_turn_runs_its_one_command_line_on_the_account_s_store_and_keeps_nothing() {
    let scratch = tempfile::tempdir().expect("a scratch folder is made");
    // The folder as the stand-in's shell reads its own folder, past any link.
    let root = real_path(scratch.path()).expect("the scratch folder resolves");
    let programs = root.join("programs");
    tokio::fs::create_dir_all(&programs)
        .await
        .expect("the programs folder is made");
    let record = root.join("record");
    write_file_atomically(&programs.join("claude"), stand_in(&record), 0o755)
        .await
        .expect("the stand-in is written");
    let mut services = claude_test_driver_services();
    services.data_folder = root.join("data");
    services.provider_scratch_folder = root.join("scratch");
    services.home_folder = root.join("home");
    services.base_environment = sidekicks_platforms::LoginEnvironment::fixed([(
        "PATH".to_owned(),
        format!("{}:/usr/bin:/bin", programs.display()),
    )]);
    services
        .ports
        .provider_accounts
        .register(Arc::new(TestProviderAccounts::new(
            CurrentProviderAccount::NoneRegistered,
        )) as Arc<dyn ProviderAccountReader>)
        .expect("the accounts port is registered once");
    let legs = test_account_legs(&services, Weak::new());
    let configuration = root.join("account");
    let store = configuration.join("store");
    tokio::fs::create_dir_all(&store)
        .await
        .expect("the account's store is made");
    let folders = ProviderAccountFolders::existing(&configuration, &store)
        .expect("the account's folders are identified");

    let receipt = WindowTurnReceipt::until(
        WindowScope::Account,
        CredentialGeneration::new(1).expect("the initial generation"),
        tokio::time::Instant::now() + std::time::Duration::from_mins(1),
        || Some(jiff::Timestamp::now()),
    );
    legs.start_window(
        test_provider_account_id(),
        folders.clone(),
        None,
        receipt.clone(),
    )
    .await
    .expect("the turn answers");
    let Some(WindowTurnAnswer::Spent(spends)) = receipt.answer() else {
        panic!("the successful turn meters one request");
    };
    let [spend] = spends.as_slice() else {
        panic!("one request spends: {spends:?}");
    };
    assert_eq!(
        spend.model_id.as_ref().map(FreeFormText::as_str),
        Some(RESOLVED_MODEL)
    );
    assert_eq!(spend.input_tokens.map(SafeInt::get), Some(395));
    assert_eq!(spend.output_tokens.map(SafeInt::get), Some(51));
    let arguments = tokio::fs::read_to_string(record.with_extension("arguments"))
        .await
        .expect("the stand-in recorded its command line");
    let no_mcp_servers =
        (!has_readable_managed_mcp_file(DESCRIPTOR.managed_settings_folder().as_deref()).await)
            .then_some(CLAUDE_NO_MCP_SERVERS);
    let expected: String = CLAUDE_WINDOW_TURN_ARGUMENTS
        .iter()
        .copied()
        .chain(["--model", RESOLVED_MODEL, "--effort", "low"])
        .chain(no_mcp_servers)
        .chain([
            CLAUDE_WINDOW_TURN_LINE,
            "--permission-mode",
            "default",
            "--settings",
        ])
        .flat_map(|argument| [argument, "\n"])
        .collect();
    assert_eq!(
        arguments
            .lines()
            .any(|argument| argument == "--strict-mcp-config"),
        no_mcp_servers.is_some(),
        "the turn loads no MCP server unless an administrator's file does"
    );
    let (named, settings_file) = arguments
        .trim_end_matches('\n')
        .rsplit_once('\n')
        .expect("the command line ends in its settings file");
    assert_eq!(format!("{named}\n"), expected);
    assert!(
        Path::new(settings_file).starts_with(&services.data_folder),
        "the settings are read from a file of the daemon's own: {settings_file}"
    );
    let lines: Vec<&str> = arguments.lines().collect();
    assert!(
        lines
            .windows(2)
            .any(|pair| pair == ["--disallowedTools", "mcp__*"]),
        "the turn denies every MCP tool, an administrator's servers among them: {lines:?}"
    );
    let homes = tokio::fs::read_to_string(record.with_extension("homes"))
        .await
        .expect("the stand-in recorded its homes");
    let homes: Vec<&str> = homes.split('\n').collect();
    let turns_folder = CLAUDE_WINDOW_TURN_FOLDER
        .iter()
        .fold(services.data_folder.clone(), |folder, name| {
            folder.join(name)
        });
    assert!(
        Path::new(homes[0]).starts_with(&turns_folder),
        "the turn's configuration home is its own folder: {}",
        homes[0]
    );
    assert_eq!(Path::new(homes[1]), folders.credential_store_folder);
    let working_folder = Path::new(homes[2]);
    assert!(
        working_folder.starts_with(&services.data_folder)
            && !working_folder.starts_with(&turns_folder),
        "the turn runs in the daemon's empty folder: {}",
        homes[2]
    );
    assert_eq!(homes[3], "");
    let mut left = tokio::fs::read_dir(&turns_folder)
        .await
        .expect("the turns' folder stays");
    assert!(
        left.next_entry()
            .await
            .expect("the turns' folder lists")
            .is_none(),
        "the turn's own folder is removed after it"
    );
    let mut store = tokio::fs::read_dir(&folders.credential_store_folder)
        .await
        .expect("the store lists");
    assert!(
        store.next_entry().await.expect("the store lists").is_none(),
        "the turn keeps no session file in the account's store"
    );
}
