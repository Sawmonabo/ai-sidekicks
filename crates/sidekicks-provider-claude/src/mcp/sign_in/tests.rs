use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use rstest::rstest;
use secrecy::ExposeSecret;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    ProviderSignInReturn, ProviderSignInTakeover, ProviderSignInTakeoverRequest,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use tokio::sync::oneshot;
use url::Url;

use super::saved_credentials::read_claude_saved_sign_in;
use super::{CLAUDE_MCP_SIGN_IN_FOLDER, SIGN_IN_KEYCHAIN_ACCOUNT_FILE, sign_in_with_claude_client};
use crate::DESCRIPTOR;
use crate::account::credentials::{
    CLAUDE_CREDENTIALS_FILE, SECURE_STORAGE_FOLDER_VARIABLE, claude_keychain_account,
    claude_keychain_service,
};
use crate::session::scripted::channel::{ScriptedAnswer, ScriptedChannel};
use crate::session::scripted::driver::ScriptedDriver;
use crate::session::scripted::starts::ScriptedSignInPlace;

/// The server signed in to.
pub(super) const SERVER_NAME: &str = "docs";

/// Its address as the binding keeps it.
const SERVER_ADDRESS: &str = "https://docs.example.test/mcp";

/// An expiry in milliseconds since the epoch, as Claude Code keeps it.
const EXPIRY_MILLISECONDS: u64 = 1_767_225_600_000;

/// The person's own saved sign-ins, planted in their default Claude Code folder.
const PERSON_SIGN_INS: &str = concat!(
    r#"{"mcpOAuth":{"docs|person":{"serverName":"docs","#,
    r#""serverUrl":"https://docs.example.test/mcp","accessToken":"access-of-the-person","#,
    r#""expiresAt":1}}}"#,
);

/// The person's own Claude Code config, declaring the server.
pub(super) const PERSON_CONFIG: &str =
    r#"{"mcpServers":{"docs":{"type":"http","url":"https://docs.example.test/mcp"}}}"#;

/// Where the daemon's receiver takes the browser back, and where the browser came back.
const REDIRECT_URL: &str = "https://receiver.example.test/callback";
const RETURNED_URL: &str = "https://receiver.example.test/callback?code=one";

pub(super) fn name() -> McpServerName {
    McpServerName::new(SERVER_NAME.to_owned()).expect("a test server name is a name")
}

fn address() -> McpServerAddress {
    McpServerAddress::new(SERVER_ADDRESS).expect("a test address is a web address")
}

/// The person's server under this provider.
pub(super) fn user_binding() -> McpServerBindingRef {
    McpServerBindingRef::User {
        provider: DESCRIPTOR.provider_id(),
        server_name: name(),
    }
}

// One saved sign-in as Claude Code writes it.
fn saved(server_name: &str, server_url: &str, access_token: &str) -> Value {
    json!({
        "serverName": server_name,
        "serverUrl": server_url,
        "accessToken": access_token,
        "refreshToken": "refresh-one",
        "expiresAt": EXPIRY_MILLISECONDS,
        "scope": "read write",
        "clientId": "client-one",
        "clientSecret": "secret-one",
        "discoveryState": {"authorizationServerUrl": "https://auth.example.test"},
    })
}

// The folder each sign-in makes its own in, under the fixture's data folder.
fn sign_ins_folder(scripted: &ScriptedDriver) -> PathBuf {
    CLAUDE_MCP_SIGN_IN_FOLDER
        .iter()
        .fold(scripted.services.data_folder.clone(), |folder, part| {
            folder.join(part)
        })
}

// A channel whose `mcp_authenticate` answers an authorization address and takes the browser's
// return at the daemon's redirect address.
fn custom_scheme_channel() -> Arc<ScriptedChannel> {
    let channel = Arc::new(ScriptedChannel::default());
    channel.answer(
        "mcp_authenticate",
        ScriptedAnswer::Reply(json!({
            "authUrl": "https://auth.example.test/authorize",
            "requiresUserAction": true,
            "callbackExpected": true,
            "redirectScheme": "custom",
        })),
    );
    channel
}

// A request for `binding`'s sign-in, with the browser's legs the test drives.
fn request(
    binding: McpServerBindingRef,
) -> (
    ProviderSignInTakeoverRequest,
    oneshot::Receiver<Url>,
    oneshot::Sender<Url>,
) {
    let (authorization_url, opened) = oneshot::channel();
    let (returned, browser_return) = oneshot::channel();
    let request = ProviderSignInTakeoverRequest {
        provider_account_id: test_provider_account_id(),
        binding,
        root_folder: None,
        server_address: address(),
        every_project_rows: Vec::new(),
        project_rows: Vec::new(),
        owner_client_secret: None,
        owner_client_id: None,
        profile: None,
        lifetime: Duration::from_secs(30),
        authorization_url,
        browser_return: ProviderSignInReturn::ThroughDaemonReceiver {
            redirect_url: Url::parse(REDIRECT_URL).expect("an address"),
            browser_return,
        },
    };
    (request, opened, returned)
}

// Runs `binding`'s sign-in on `scripted`'s driver to its end, the browser opened and returned.
async fn sign_in(
    scripted: &ScriptedDriver,
    binding: McpServerBindingRef,
) -> (Url, Result<ProviderSignInTakeover, DriverError>) {
    let (request, opened, returned) = request(binding);
    let driver = Arc::clone(&scripted.driver);
    let signing_in = tokio::spawn(async move { driver.sign_in_with_own_client(request).await });
    let opened = opened
        .await
        .expect("the authorization address is handed out");
    returned
        .send(Url::parse(RETURNED_URL).expect("an address"))
        .expect("the sign-in waits for the browser");
    (opened, signing_in.await.expect("the sign-in runs"))
}

// Killed by reading the expiry as seconds, by matching on the name alone or the address alone,
// by reading the scope as one scope, by dropping the issuer the discovery kept, and by dropping
// the client secret.
#[test]
fn a_saved_sign_in_matches_by_name_and_address_and_its_expiry_reads_in_milliseconds() {
    let file = json!({"mcpOAuth": {
        "a": saved(SERVER_NAME, "https://other.example.test/mcp", "access-of-another-address"),
        "b": saved("other", SERVER_ADDRESS, "access-of-another-name"),
        "c": saved(SERVER_NAME, "https://DOCS.example.test/mcp/", "access-of-the-server"),
    }});

    let read = read_claude_saved_sign_in(
        serde_json::from_value(file).expect("Claude Code's credentials parse"),
        SERVER_ADDRESS,
        &name(),
        &address(),
    )
    .expect("the server's sign-in reads");

    let takeover = read.takeover;
    assert_eq!(
        takeover.access_token.expose_secret(),
        "access-of-the-server"
    );
    assert_eq!(
        takeover.expires_at,
        Some(UNIX_EPOCH + Duration::from_millis(EXPIRY_MILLISECONDS))
    );
    assert_eq!(takeover.scopes, ["read", "write"]);
    assert_eq!(takeover.client_id, "client-one");
    assert_eq!(
        takeover
            .client_secret
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("secret-one")
    );
    assert_eq!(
        takeover.issuer.as_deref(),
        Some("https://auth.example.test")
    );
}

// Killed by running the process on the account's or the person's own folders in place of
// one the daemon makes, by dropping the browser's return, and by leaving the folder behind.
#[tokio::test]
async fn a_claude_takeover_leaves_the_persons_saved_sign_ins_as_they_were() {
    let scripted = ScriptedDriver::new();
    let person_folder = scripted.home.join(".claude");
    std::fs::create_dir_all(&person_folder).expect("the person's folder is made");
    let planted = person_folder.join(CLAUDE_CREDENTIALS_FILE);
    std::fs::write(&planted, PERSON_SIGN_INS).expect("the person's sign-ins are planted");
    std::fs::write(scripted.home.join(".claude.json"), PERSON_CONFIG)
        .expect("the person's config is written");
    let channel = custom_scheme_channel();
    scripted.starts.script_mcp_sign_in(
        Arc::clone(&channel),
        json!({"mcpOAuth": {"docs|key": saved(SERVER_NAME, SERVER_ADDRESS, "access-one")}}),
        ScriptedSignInPlace::File,
    );

    let (opened, signed_in) = sign_in(&scripted, user_binding()).await;
    let signed_in = signed_in.expect("the sign-in reads back");

    assert_eq!(opened.as_str(), "https://auth.example.test/authorize");
    assert_eq!(signed_in.access_token.expose_secret(), "access-one");
    let handed_back = channel
        .control_requests()
        .into_iter()
        .find(|request| request["subtype"] == "mcp_oauth_callback_url")
        .expect("the browser's return is handed back");
    assert_eq!(
        handed_back["callbackUrl"],
        "https://receiver.example.test/callback?code=one"
    );
    assert_eq!(
        std::fs::read_to_string(&planted).expect("the person's sign-ins read"),
        PERSON_SIGN_INS
    );
    let sign_ins = sign_ins_folder(&scripted);
    let [start] = scripted
        .starts
        .take_sign_in_starts()
        .try_into()
        .ok()
        .expect("one");
    let config_folder = start
        .environment
        .iter()
        .find(|(variable, _value)| variable == "CLAUDE_CONFIG_DIR")
        .map(|(_variable, value)| std::path::PathBuf::from(value))
        .expect("the process names its config folder");
    assert_eq!(config_folder.parent(), Some(sign_ins.as_path()));
    let left = std::fs::read_dir(&sign_ins)
        .expect("the sign-ins' folder reads")
        .count();
    assert_eq!(left, 0, "the sign-in's own folder is removed");
}

// Where Claude Code keeps the sign-in in the keychain item named for the sign-in's own folder,
// the takeover reads it, client secret included, and removes the item. Killed by never reading
// the keychain, by leaving the item behind, and by dropping the client secret.
#[tokio::test]
async fn a_sign_in_saved_in_the_keychain_is_read_and_its_item_removed() {
    let scripted = ScriptedDriver::new();
    // Only a system whose providers keep their sign-in in a keychain item reads one.
    if scripted.starts.keychain.sign_in_move().is_none() {
        return;
    }
    std::fs::create_dir_all(&scripted.home).expect("the person's home is made");
    std::fs::write(scripted.home.join(".claude.json"), PERSON_CONFIG)
        .expect("the person's config is written");
    scripted.starts.script_mcp_sign_in(
        custom_scheme_channel(),
        json!({"mcpOAuth": {"docs|key": saved(SERVER_NAME, SERVER_ADDRESS, "access-one")}}),
        ScriptedSignInPlace::Keychain,
    );

    let (_opened, signed_in) = sign_in(&scripted, user_binding()).await;
    let signed_in = signed_in.expect("the keychain's sign-in reads back");

    assert_eq!(signed_in.access_token.expose_secret(), "access-one");
    assert_eq!(
        signed_in
            .client_secret
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("secret-one")
    );
    let [start] = scripted
        .starts
        .take_sign_in_starts()
        .try_into()
        .ok()
        .expect("one");
    let item = scripted.starts.keychain.item(
        &claude_keychain_service(&start.environment),
        &claude_keychain_account(&start.environment),
    );
    assert!(item.is_none(), "the sign-in's keychain item is removed");
}

// Beside an administrator's MCP file that declares the server, a sign-in for its organization
// binding starts one process handed no servers file, and one for the person's own binding of the
// same name starts none and makes no folder, since Claude Code loads no server of a person's
// there. Killed by `--mcp-config` passed beside the file, and by a person's server started where
// Claude Code cannot load it.
#[rstest]
#[case::managed(
    McpServerBindingRef::Managed { provider: DESCRIPTOR.provider_id(), server_name: name() },
    true
)]
#[tokio::test]
async fn a_sign_in_beside_a_managed_file_passes_no_servers_file(
    #[case] binding: McpServerBindingRef,
    #[case] is_signed_in: bool,
) {
    let scripted = ScriptedDriver::new();
    std::fs::create_dir_all(&scripted.home).expect("the person's home is made");
    std::fs::write(scripted.home.join(".claude.json"), PERSON_CONFIG)
        .expect("the person's config is written");
    let status = json!({"mcpServers": [
        {"name": SERVER_NAME, "scope": "enterprise", "status": "needs-auth"}
    ]});
    scripted
        .starts
        .script_account_servers(status.clone(), json!({"effective": {}}));
    let channel = custom_scheme_channel();
    channel.answer("mcp_status", ScriptedAnswer::Reply(status));
    scripted.starts.script_mcp_sign_in(
        channel,
        json!({"mcpOAuth": {"docs|key": saved(SERVER_NAME, SERVER_ADDRESS, "access-one")}}),
        ScriptedSignInPlace::File,
    );
    let servers: Map<String, Value> =
        serde_json::from_value(json!({SERVER_NAME: {"type": "http", "url": SERVER_ADDRESS}}))
            .expect("the file's servers are an object");
    let (request, opened, returned) = request(binding.clone());
    let driver = Arc::clone(&scripted.driver);
    let signing_in = tokio::spawn(async move {
        sign_in_with_claude_client(
            driver.sign_in_sources_for(Some(servers), None).await?,
            request,
        )
        .await
    });
    if is_signed_in {
        opened
            .await
            .expect("the authorization address is handed out");
        returned
            .send(Url::parse(RETURNED_URL).expect("an address"))
            .expect("the sign-in waits for the browser");
    }

    let signed_in = signing_in.await.expect("the sign-in runs");

    let starts = scripted.starts.take_sign_in_starts();
    if is_signed_in {
        assert_eq!(
            signed_in
                .expect("the sign-in reads back")
                .access_token
                .expose_secret(),
            "access-one"
        );
        let [start] = starts.try_into().ok().expect("one");
        assert_eq!(start.servers, None);
    } else {
        assert!(
            matches!(
                &signed_in,
                Err(DriverError::NoPersonServerEntry(no_entry)) if no_entry.binding == binding
            ),
            "a person's server reads the no-entry arm, not {signed_in:?}"
        );
        assert!(starts.is_empty());
        assert!(!sign_ins_folder(&scripted).exists());
    }
}

// A sign-in dropped while it waits for the browser leaves no folder, and the start's sweep removes
// a folder a stopped daemon left, with the keychain item named for it by its folder and the
// account its record names, one a row set. Killed by a folder with no drop guard, by a start that
// sweeps nothing, by a sweep that leaves the keychain item, and by one that names the account from
// an environment composed without the rows, which names the base's item.
#[tokio::test]
async fn a_dropped_sign_in_leaves_no_folder_and_the_sweep_removes_a_left_one() {
    let scripted = ScriptedDriver::new();
    std::fs::create_dir_all(&scripted.home).expect("the person's home is made");
    std::fs::write(scripted.home.join(".claude.json"), PERSON_CONFIG)
        .expect("the person's config is written");
    scripted.starts.script_mcp_sign_in(
        custom_scheme_channel(),
        json!({}),
        ScriptedSignInPlace::File,
    );
    let sign_ins = sign_ins_folder(&scripted);
    let (request, opened, _returned) = request(user_binding());
    let driver = Arc::clone(&scripted.driver);
    let signing_in = tokio::spawn(async move { driver.sign_in_with_own_client(request).await });
    opened
        .await
        .expect("the authorization address is handed out");
    let made = std::fs::read_dir(&sign_ins)
        .expect("the sign-ins' folder reads")
        .count();
    assert_eq!(made, 1, "the sign-in's own folder is made");

    signing_in.abort();
    let ended = signing_in.await;

    assert!(ended.is_err_and(|error| error.is_cancelled()));
    let left = std::fs::read_dir(&sign_ins)
        .expect("the sign-ins' folder reads")
        .count();
    assert_eq!(left, 0, "the dropped sign-in's folder is removed");

    let leftover = sign_ins.join("left-by-a-stopped-daemon");
    std::fs::create_dir_all(&leftover).expect("a leftover folder is planted");
    std::fs::write(leftover.join(CLAUDE_CREDENTIALS_FILE), "{}").expect("its file is planted");
    std::fs::write(leftover.join(SIGN_IN_KEYCHAIN_ACCOUNT_FILE), "row-user")
        .expect("its record is planted");
    let leftover_environment = [
        (
            SECURE_STORAGE_FOLDER_VARIABLE.to_owned(),
            leftover.to_string_lossy().into_owned(),
        ),
        ("USER".to_owned(), "row-user".to_owned()),
    ];
    let keychain = &scripted.starts.keychain;
    let (service, account) = (
        claude_keychain_service(&leftover_environment),
        claude_keychain_account(&leftover_environment),
    );
    keychain.put_item(&service, &account, b"{}");

    scripted
        .driver
        .remove_left_sign_in_folders()
        .await
        .expect("the sweep removes the leftovers");

    assert!(!sign_ins.exists(), "the left folder is removed");
    // Only a system whose providers keep their sign-in in a keychain item has one to remove.
    assert_eq!(
        keychain.item(&service, &account).is_none(),
        keychain.sign_in_move().is_some(),
        "the left folder's keychain item is removed"
    );
}
