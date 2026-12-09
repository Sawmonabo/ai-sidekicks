use std::path::Path;
use std::sync::Arc;

use sidekicks_platforms::{CAN_BIND_A_SOCKET_LISTENER, CAN_LINK_A_SOCKET, short_socket_folder};
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::test_registry::NothingServed;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_std::port_registration::PortRegistration;

use super::{CODEX_FILE_CREDENTIAL_STORE, CodexAccountLegs, account_service_home};
use crate::rate_limits::CodexRateLimitFiling;
use crate::service::home::{CodexHomeKind, CodexServiceHome};
use crate::service::registry::{CodexServiceRegistry, OneHome};
use crate::service::supervisor::CodexProgramResolver;
use crate::service::supervisor::test_service::{
    CODEX_HOME_NAME, CodexServiceScript, LAUNCH_ARGUMENTS_FILE, TestCodexProgram, UnheardEvents,
    serve_as_codex_service_stand_in, test_codex_service_dependencies, write_codex_service_script,
};
use crate::session::errors::CodexError;

/// The stand-in Codex service: this test program, run by the script the transient service starts
/// as Codex.
const APP_SERVER_STAND_IN: &str = "account::tests::an_app_server_stand_in";

// Listens as Codex does, answering the daemon's start. Skips unless a test's script started it.
#[tokio::test]
#[ignore = "run only as a transient service's Codex"]
async fn an_app_server_stand_in() {
    serve_as_codex_service_stand_in().await;
}

/// Legs whose services run this test program as Codex through a script in `folder`, resolved
/// through what `program` makes of it, on `codex_home` with `environment` added; answered with
/// the script, whose drop ends what it launched.
pub(super) fn stand_in_legs(
    folder: &Path,
    codex_home: &Path,
    environment: &[(&str, &str)],
    program: impl FnOnce(TestCodexProgram) -> Arc<dyn CodexProgramResolver>,
) -> (Arc<CodexAccountLegs>, CodexServiceScript) {
    let script = write_codex_service_script(folder, APP_SERVER_STAND_IN, None);
    let dependencies = test_codex_service_dependencies(
        folder,
        program(TestCodexProgram {
            program: script.path().to_owned(),
            environment: std::iter::once((
                CODEX_HOME_NAME.to_owned(),
                codex_home.display().to_string(),
            ))
            .chain(
                environment
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
            )
            .collect(),
        }),
        Arc::new(UnheardEvents),
        Arc::new(UnrecordedChildren),
    );
    let registry = Arc::new(CodexServiceRegistry::new(
        Arc::new(OneHome(CodexServiceHome {
            codex_home: folder.join("unpinned"),
            kind: CodexHomeKind::Account(test_provider_account_id()),
        })),
        Arc::clone(&dependencies),
    ));
    let legs = CodexAccountLegs::new(
        registry,
        dependencies,
        CodexRateLimitFiling::new(Arc::new(PortRegistration::new("usage"))),
        Arc::new(PortRegistration::new("provider account registry")),
        Arc::new(NothingServed),
        Arc::new(PortRegistration::new("account home lock")),
    );
    (legs, script)
}

// Fails when the transient service an account's own act starts on its home starts without the
// file store, where Codex may save the sign-in it takes outside the home's `auth.json`, or names
// the store twice, once from the services' shared switches and once from its home's.
#[tokio::test(flavor = "multi_thread")]
async fn an_account_act_s_transient_service_keeps_its_sign_in_in_the_home_s_file() {
    if !CAN_LINK_A_SOCKET || !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let folder = short_socket_folder().expect("a scratch folder is made");
    let codex_home = folder.path().join("account");
    std::fs::create_dir_all(&codex_home).expect("the home is made");
    let (legs, _script) =
        stand_in_legs(folder.path(), &codex_home, &[], |program| Arc::new(program));

    let started = legs
        .registry
        .read_on_home(
            account_service_home(test_provider_account_id(), codex_home),
            |service| async move { Ok::<_, CodexError>(service.is_serving()) },
        )
        .await;

    assert!(
        started.expect("the transient service starts"),
        "the transient service did not start"
    );
    let arguments = std::fs::read_to_string(folder.path().join(LAUNCH_ARGUMENTS_FILE))
        .expect("the launch's arguments were kept");
    let file_stores = arguments
        .lines()
        .filter(|argument| *argument == CODEX_FILE_CREDENTIAL_STORE)
        .count();
    assert_eq!(file_stores, 1, "{arguments}");
}
