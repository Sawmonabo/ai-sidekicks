use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use secrecy::ExposeSecret;
use serde_json::{Value, json};
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_platforms::{CAN_BIND_A_SOCKET_LISTENER, short_socket_folder};
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    ProviderSignInReturn, ProviderSignInTakeover, ProviderSignInTakeoverRequest,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use tokio::sync::oneshot;

use super::{CODEX_CREDENTIALS_FILE, read_codex_saved_sign_in, sign_in_with_codex_client};
use crate::DESCRIPTOR;
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::registry::{CodexServiceRegistry, OneHome, home_socket_path};
use crate::service::supervisor::CodexServiceSocket;
use crate::service::supervisor::test_service::{
    APP_SERVER_STAND_IN, CodexServiceScript, ProgramPerHome, SAVED_LOGIN_NAME, TestCodexProgram,
    UnheardEvents, script_codex_service, test_codex_service_dependencies,
    write_codex_service_script,
};
use crate::transport::connection::scripted_service::ScriptedService;

/// The server signed in to.
const SERVER_NAME: &str = "docs";

/// Its address as the binding keeps it.
const SERVER_ADDRESS: &str = "https://docs.example.test/mcp";

/// An expiry in milliseconds since the epoch, as Codex keeps it.
const EXPIRY_MILLISECONDS: u64 = 1_767_225_600_000;

/// The access token the sign-in's own home gets.
const SIGNED_IN_ACCESS: &str = "access-of-the-sign-in";

/// The person's own saved sign-ins, planted outside the daemon's folders.
const PERSON_SIGN_INS: &str = concat!(
    r#"{"docs|person":{"server_name":"docs","server_url":"https://docs.example.test/mcp","#,
    r#""client_id":"person-client","access_token":"access-of-the-person","expires_at":1,"#,
    r#""scopes":[]}}"#,
);

/// A registry whose throwaway services answer logins, beside a person's Codex folder holding
/// their own saved sign-ins, the scripted service on that folder, and where those sign-ins are.
struct CodexSignInFixture {
    _service_script: CodexServiceScript,
    folder: tempfile::TempDir,
    registry: Arc<CodexServiceRegistry>,
    script: ScriptedService,
    person_sign_ins: PathBuf,
}

// Killed by reading the expiry as seconds, by matching a saved sign-in on its name alone or
// its address alone, and by an address match that does not fold the host's case.
#[test]
fn a_saved_sign_in_matches_by_name_and_address_and_its_expiry_reads_in_milliseconds() {
    let file = json!({
        "a": saved(SERVER_NAME, "https://other.example.test/mcp", "access-of-another-address"),
        "b": saved("other", SERVER_ADDRESS, "access-of-another-name"),
        "c": saved(SERVER_NAME, "https://DOCS.example.test/mcp", "access-of-the-server"),
    });

    let read = read_codex_saved_sign_in(&file.to_string(), &name(), &address())
        .expect("the server's sign-in reads");

    assert_eq!(read.access_token.expose_secret(), "access-of-the-server");
    assert_eq!(
        read.refresh_token.as_ref().map(ExposeSecret::expose_secret),
        Some("refresh-one")
    );
    assert_eq!(
        read.expires_at,
        Some(UNIX_EPOCH + Duration::from_millis(EXPIRY_MILLISECONDS))
    );
    assert_eq!(read.scopes, ["read", "write"]);
    assert_eq!(read.client_id, "client-one");
}

// Killed by running the login on the person's own Codex folder, or on any folder but one the
// daemon makes for the sign-in, and by leaving that folder behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_codex_takeover_leaves_the_persons_saved_sign_ins_as_they_were() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let mut fixture = codex_sign_in_fixture();

    let (opened, signed_in) = sign_in_with_servers(
        &mut fixture,
        json!({SERVER_NAME: {"url": SERVER_ADDRESS, "enabled": true}}),
    )
    .await;
    let signed_in = signed_in.expect("the sign-in reads back");

    assert_eq!(
        opened
            .expect("the authorization address is handed out")
            .as_str(),
        "https://auth.example.test/authorize"
    );
    assert_eq!(signed_in.access_token.expose_secret(), SIGNED_IN_ACCESS);
    assert_eq!(
        std::fs::read_to_string(&fixture.person_sign_ins).expect("the person's sign-ins read"),
        PERSON_SIGN_INS
    );
    let left = std::fs::read_dir(fixture.registry.mcp_sign_in_folder())
        .expect("the sign-ins' folder reads")
        .count();
    assert_eq!(left, 0, "the sign-in's own folder is removed");
}

fn codex_sign_in_fixture() -> CodexSignInFixture {
    let folder = short_socket_folder().expect("a scratch folder is made");
    let service_script = write_codex_service_script(folder.path(), APP_SERVER_STAND_IN, None);
    let dependencies = test_codex_service_dependencies(
        folder.path(),
        Arc::new(ProgramPerHome {
            program: TestCodexProgram {
                program: service_script.path().to_owned(),
                environment: vec![(
                    SAVED_LOGIN_NAME.to_owned(),
                    saved(SERVER_NAME, SERVER_ADDRESS, SIGNED_IN_ACCESS).to_string(),
                )],
            },
            records_folder: folder.path().to_owned(),
        }),
        Arc::new(UnheardEvents),
        Arc::new(UnrecordedChildren),
    );
    let person_home = CodexServiceHome {
        codex_home: dependencies.personal_home.current(),
        kind: CodexHomeKind::PersonalFolder,
    };
    std::fs::create_dir_all(&person_home.codex_home).expect("the person's folder is made");
    let person_sign_ins = person_home.codex_home.join(CODEX_CREDENTIALS_FILE);
    std::fs::write(&person_sign_ins, PERSON_SIGN_INS).expect("the person's sign-ins are planted");
    let socket = home_socket_path(&person_home.codex_home);
    let (on_folder, script) = script_codex_service(
        person_home.clone(),
        CodexServiceSocket {
            path: socket.clone(),
            home_socket: socket,
        },
        CodexServiceKind::Terminal,
        Arc::clone(&dependencies),
    );
    let registry = CodexServiceRegistry::holding_service_on(
        &on_folder,
        Arc::clone(&dependencies),
        Arc::new(OneHome(person_home)),
    );
    CodexSignInFixture {
        _service_script: service_script,
        folder,
        registry,
        script,
        person_sign_ins,
    }
}

/// Runs the user binding's sign-in on `fixture`'s registry, answering the config read with
/// `servers` as the person's `mcp_servers`; answers the address handed out, if one was, and how
/// the sign-in ended.
async fn sign_in_with_servers(
    fixture: &mut CodexSignInFixture,
    servers: Value,
) -> (
    Option<url::Url>,
    Result<ProviderSignInTakeover, DriverError>,
) {
    let (authorization_url, opened) = oneshot::channel();
    let request = ProviderSignInTakeoverRequest {
        provider_account_id: test_provider_account_id(),
        binding: McpServerBindingRef::User {
            provider: DESCRIPTOR.provider_id(),
            server_name: name(),
        },
        root_folder: None,
        server_address: address(),
        every_project_rows: Vec::new(),
        project_rows: Vec::new(),
        owner_client_secret: None,
        owner_client_id: None,
        profile: None,
        lifetime: Duration::from_secs(30),
        authorization_url,
        browser_return: ProviderSignInReturn::OwnListener,
    };
    let home_folder = person_home_folder(fixture);
    let signing_in = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        async move { sign_in_with_codex_client(&registry, &home_folder, request).await }
    });
    answer_config_read(fixture, servers).await;
    let signed_in = signing_in.await.expect("the sign-in runs");
    (opened.await.ok(), signed_in)
}

// The person's home folder the reads take, under `fixture`'s scratch folder.
fn person_home_folder(fixture: &CodexSignInFixture) -> PathBuf {
    fixture.folder.path().join("person")
}

// Answers the next config read on the person's folder with `servers` as their `mcp_servers`.
async fn answer_config_read(fixture: &mut CodexSignInFixture, servers: Value) {
    let config_read = fixture.script.next_sent().await;
    assert_eq!(config_read["method"], "config/read", "{config_read}");
    fixture.script.answer(
        &config_read,
        &json!({"config": {"mcp_servers": servers}, "origins": {}}),
    );
}

fn name() -> McpServerName {
    McpServerName::new(SERVER_NAME.to_owned()).expect("a test server name is a name")
}

fn address() -> McpServerAddress {
    McpServerAddress::new(SERVER_ADDRESS).expect("a test address is a web address")
}

// One saved sign-in as Codex writes it.
fn saved(server_name: &str, server_url: &str, access_token: &str) -> Value {
    json!({
        "server_name": server_name,
        "server_url": server_url,
        "client_id": "client-one",
        "access_token": access_token,
        "expires_at": EXPIRY_MILLISECONDS,
        "refresh_token": "refresh-one",
        "scopes": ["read", "write"],
    })
}
