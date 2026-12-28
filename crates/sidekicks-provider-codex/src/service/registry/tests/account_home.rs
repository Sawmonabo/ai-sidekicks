//! An account's home and its lasting service: the home's kind as the account signs in, the store
//! its sign-in is kept in, a restart that keeps the service, a restart in the middle of a build
//! move that joins the second service, a record that does not read as one, an API-key account's
//! key handed at each start, a read no session names, which leaves no service running, and a
//! sign-in's own service, which no session's start joins.

use std::collections::HashMap;
use std::sync::Arc;

use rstest::rstest;
use secrecy::SecretString;
use serde_json::json;
use sidekicks_contracts::provider::account::sign_in::ProviderSignInArm;
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_platforms::{CAN_BIND_A_SOCKET_LISTENER, short_socket_folder};
use sidekicks_provider::account::credential_home::CredentialHome;
use sidekicks_provider::driver::ProviderAccountReader;
use sidekicks_provider::driver::contract::account::{ProviderSignInEnd, ProviderSignInLegs};
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, daemon_stop_deadline};
use sidekicks_provider::driver::session_control::DriverResumeResult;
use sidekicks_provider::driver::test_registry::{NothingServed, new_session_id};
use sidekicks_provider::runtime_binding::test_store::{
    binding_input, compose_test_resume_params, spawn_config_on, spawned_build,
    test_provider_account_id,
};
use sidekicks_std::port_registration::PortRegistration;

use super::stand_in::{
    CRASH_WAIT, account_home, another_daemon, cut_short_planned_restart, is_running,
    per_home_services, services_on, this_daemon, wait_for_end_and_record_removal, wait_until_gone,
};
use crate::DESCRIPTOR;
use crate::account::CodexAccountLegs;
use crate::rate_limits::CodexRateLimitFiling;
use crate::service::home::{CodexHomeKind, CodexServiceKind};
use crate::service::registry::transient::TRANSIENT_HOLDS;
use crate::service::supervisor::test_service::{
    CONVERSATION_WRITERS_NAME, HANG_UP_GRACE_NAME, RESUMED_TURN_NAME, WRITER_LET_GO_NAME,
};
use crate::service::switching::test_sign_in::AccountHomes;
use crate::session::errors::CodexError;
use crate::session::test_fixture::TestCodexSession;

/// The conversation of a session the build move had not moved when the daemon restarted.
const UNMOVED_THREAD: &str = "thread-unmoved";

/// The API key sealed for the test's account, which its service is handed at each start.
const TEST_KEY: &str = "sk-the-key-each-start-hands-the-service";

// Fails when an account's start after a daemon restarted in the middle of a build move reads only
// the home socket's record: it joins the first service, which the move replaced, and leaves the
// second running unjoined with the conversations moved to it, or launches a third beside both;
// and when the first is left running rather than drained to its end with its record removed.
// The resume of a session not yet moved, its conversation still written by the draining first,
// fails when Codex's refusal is answered at once, with no let-go there and no second try, and
// when it waits on the first's drain: a first that lets the conversation go has it resumed on the
// second while it still runs, once the first's unload came, and one that keeps writing it has the
// resume failed naming it, the first still running. The first lists the conversation loaded and
// unloads it a delay after the let-go, so a retry that does not wait for its `thread/closed` is
// refused again.
#[rstest]
#[case::the_first_lets_the_conversation_go(true)]
#[case::the_first_keeps_writing_it(false)]
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_during_a_build_move_joins_the_second_account_service_and_drains_the_first(
    #[case] is_writer_let_go: bool,
) {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let folder = short_socket_folder().expect("a scratch folder is made");
    let home = account_home(
        folder.path(),
        CodexHomeKind::Account(test_provider_account_id()),
    );
    let writers = folder.path().join("writers");
    let mut program_environment = vec![
        // The drained first answers on a while, as one finishing its replies does.
        (HANG_UP_GRACE_NAME.to_owned(), "2000".to_owned()),
        (
            CONVERSATION_WRITERS_NAME.to_owned(),
            writers.display().to_string(),
        ),
        (
            RESUMED_TURN_NAME.to_owned(),
            json!({"id": "turn-0", "items": [], "status": "completed"}).to_string(),
        ),
    ];
    if is_writer_let_go {
        program_environment.push((WRITER_LET_GO_NAME.to_owned(), "1".to_owned()));
    }
    let services = services_on(home, folder, |mut program| {
        program.environment.extend(program_environment);
        Arc::new(program)
    });
    let startup_timeout = services.dependencies.startup_timeout;
    let session = TestCodexSession::start().await;
    let mut unmoved = binding_input(
        spawn_config_on(test_provider_account_id()),
        spawned_build("0.130.0", "/opt/codex/bin"),
    );
    unmoved.provider_name = DESCRIPTOR.provider_id();
    unmoved.resume_handle = Some(UNMOVED_THREAD.to_owned());
    let unmoved = session
        .bindings
        .create(unmoved)
        .await
        .expect("the binding is recorded");
    let (first_process, second_process, _first_socket) = cut_short_planned_restart(&services).await;
    // The unmoved session's conversation is still loaded on the first.
    std::fs::create_dir_all(&writers).expect("the writers' folder is made");
    std::fs::write(writers.join(UNMOVED_THREAD), first_process.to_string())
        .expect("the writer is recorded");

    let daemon = Arc::new(this_daemon(&services));
    let joined = daemon
        .service_for(&test_provider_account_id())
        .await
        .expect("the home resolves");
    let started = joined.ensure_started(startup_timeout).await;
    let is_first_writing = is_running(first_process);
    let work = tempfile::tempdir().expect("a scratch folder is made");
    let resumed = session
        .establishment_on(work.path(), Arc::clone(&daemon))
        .resume_by_handle(&compose_test_resume_params(
            new_session_id(),
            &unmoved,
            Vec::new(),
        ))
        .await
        .expect("no local refusal");
    let is_first_running_at_resume = is_running(first_process);
    let writer = std::fs::read_to_string(writers.join(UNMOVED_THREAD));
    let joined_process = joined.process_id();
    let launches = services.launches().len();
    let is_first_drained =
        wait_for_end_and_record_removal(first_process, &services, startup_timeout).await;
    let is_second_running = is_running(second_process);
    daemon
        .shutdown(DaemonStopIntent::Stop, daemon_stop_deadline())
        .await;

    assert!(started.is_ok(), "{started:?}");
    assert_eq!(joined_process, Some(second_process));
    assert_eq!(launches, 2, "the start launched a third service");
    assert!(
        is_first_drained,
        "the replaced service did not end by itself"
    );
    assert!(is_second_running);
    assert!(is_first_writing, "the first ended before the resume");
    assert!(
        is_first_running_at_resume,
        "the resume waited on the first's drain"
    );
    if is_writer_let_go {
        assert!(
            matches!(resumed.result, DriverResumeResult::Resumed { .. }),
            "{:?}",
            resumed.result
        );
        assert_eq!(
            writer.ok(),
            Some(second_process.to_string()),
            "the second did not resume the conversation, the retry not waiting for the unload"
        );
    } else {
        let DriverResumeResult::Failed { failure, .. } = &resumed.result else {
            panic!(
                "the resume went through while the first wrote: {:?}",
                resumed.result
            );
        };
        assert!(
            failure.contains(&first_process.to_string()),
            "the failure does not name the first: {failure:?}"
        );
        assert_eq!(writer.ok(), Some(first_process.to_string()));
    }
}

// Fails when an API-key account's service is never handed its key, so it runs signed out; when
// only its first start hands it, so the next daemon's rejoin runs on whatever the service held; or
// when the key goes before the relay's environment, as no other start's hand does.
#[tokio::test(flavor = "multi_thread")]
async fn an_api_key_accounts_service_is_handed_its_key_at_each_start() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let services = per_home_services(CodexHomeKind::ApiKeyAccount(test_provider_account_id()));
    let startup_timeout = services.dependencies.startup_timeout;
    let codex_home = services.home.codex_home.clone();
    let seal_key = |provider_accounts: &PortRegistration<Arc<dyn ProviderAccountReader>>| {
        AccountHomes {
            homes: HashMap::from([(test_provider_account_id(), codex_home.clone())]),
            current: test_provider_account_id(),
            api_keys: HashMap::from([(test_provider_account_id(), SecretString::from(TEST_KEY))]),
        }
        .register_on(provider_accounts);
    };
    seal_key(&services.dependencies.provider_accounts);

    let first = this_daemon(&services);
    let kept = first
        .service_for(&test_provider_account_id())
        .await
        .expect("the home resolves");
    let started = kept.ensure_started(startup_timeout).await;
    first
        .shutdown(DaemonStopIntent::Restart, daemon_stop_deadline())
        .await;

    let next = another_daemon(&services);
    let joined = next
        .service_for(&test_provider_account_id())
        .await
        .expect("the home resolves");
    seal_key(&joined.dependencies().provider_accounts);
    let rejoined = joined.ensure_started(startup_timeout).await;
    // Read as the start answered: anything sent after, a resume among it, comes later.
    let sent = services.script.recorded_requests(&codex_home);
    next.shutdown(DaemonStopIntent::Stop, daemon_stop_deadline())
        .await;

    assert!(started.is_ok(), "{started:?}");
    assert!(rejoined.is_ok(), "{rejoined:?}");
    let handed: Vec<_> = sent
        .iter()
        .filter(|request| request["method"] != "initialize")
        .collect();
    let methods: Vec<&str> = handed
        .iter()
        .map(|request| request["method"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        methods,
        [
            "config/read",
            "environment/add",
            "account/login/start",
            "thread/loaded/list",
            "environment/add",
            "account/login/start"
        ],
        "each start hands the key after the relay's environment"
    );
    let login = json!({"type": "apiKey", "apiKey": TEST_KEY});
    assert_eq!(handed[2]["params"], login);
    assert_eq!(handed[5]["params"], login);
    assert!(!codex_home.join("auth.json").exists());
}

// Fails when a read no session names on an account whose lasting service is not serving starts
// that lasting service, which then runs on with nothing of the read's keeping it, or leaves the
// service it ran on running or held once the read settled; and when the same read on an account
// whose lasting service serves runs on another service or stops that one.
#[rstest]
#[case::with_no_service_serving(false)]
#[case::with_the_lasting_service_serving(true)]
#[tokio::test(flavor = "multi_thread")]
async fn a_read_with_no_session_leaves_no_service_but_the_lasting_one_serving(
    #[case] is_lasting_serving: bool,
) {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let services = per_home_services(CodexHomeKind::Account(test_provider_account_id()));
    let codex_home = services.home.codex_home.clone();
    let daemon = this_daemon(&services);
    let lasting = if is_lasting_serving {
        let lasting = daemon
            .service_for(&test_provider_account_id())
            .await
            .expect("the home resolves");
        lasting
            .ensure_started(services.dependencies.startup_timeout)
            .await
            .expect("the lasting service starts");
        Some(lasting)
    } else {
        None
    };

    let (read_on, process_id) = daemon
        .read_on_account_home(&test_provider_account_id(), None, |service| async move {
            let process_id = service.process_id();
            Ok::<_, CodexError>((service, process_id))
        })
        .await
        .expect("the read runs");
    // The home's hold is let go only once the transient service the read held has stopped.
    let retired =
        tokio::time::timeout(CRASH_WAIT, TRANSIENT_HOLDS.acquire(services.home.clone())).await;
    let process_id = process_id.expect("the read ran on a process");
    let is_process_gone = if is_lasting_serving {
        !is_running(process_id)
    } else {
        wait_until_gone(process_id).await
    };
    let is_home_held =
        daemon.service_on(&codex_home).is_some() || daemon.has_transient_on(&codex_home);
    let is_lasting_left_serving = lasting.as_ref().is_some_and(|lasting| lasting.is_serving());
    let launches = services.launches().len();
    daemon
        .shutdown(DaemonStopIntent::Stop, daemon_stop_deadline())
        .await;

    assert!(
        retired.is_ok(),
        "the read's hold on the home was never let go"
    );
    assert_eq!(
        launches, 1,
        "the read started a service beside the one it ran on"
    );
    if let Some(lasting) = &lasting {
        assert!(
            Arc::ptr_eq(&read_on, lasting),
            "the read ran on another service"
        );
        assert!(
            is_lasting_left_serving,
            "the read stopped the lasting service"
        );
        assert!(!is_process_gone, "the lasting service's process ended");
    } else {
        assert_eq!(read_on.kind(), CodexServiceKind::Transient);
        assert!(is_process_gone, "the transient service runs on");
        assert!(!is_home_held, "a service is still held on the home");
    }
}

// Fails when an account's own sign-in runs on a service a session's start can join: the lasting
// service's start then joins the sign-in's process through its record, one launch serving both,
// and the sign-in's cancel stops the process the session's lasting service runs on.
#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_s_own_service_is_never_the_one_a_session_starts_on() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let services = per_home_services(CodexHomeKind::Account(test_provider_account_id()));
    let codex_home = services.home.codex_home.clone();
    let daemon = Arc::new(this_daemon(&services));
    let legs = CodexAccountLegs::new(
        Arc::clone(&daemon),
        Arc::clone(&services.dependencies),
        CodexRateLimitFiling::new(Arc::new(PortRegistration::new("usage"))),
        Arc::new(PortRegistration::new("provider account registry")),
        Arc::new(NothingServed),
        Arc::new(PortRegistration::new("account home lock")),
    );

    let sign_in = legs
        .start_sign_in(
            test_provider_account_id(),
            CredentialHome::existing(codex_home, Some(&DESCRIPTOR)).expect("the selected home"),
            ProviderSignInArm::DeviceCode,
            &mut sidekicks_provider::driver::contract::account::ProviderSignInStart::new(
                tokio_util::sync::CancellationToken::new(),
            ),
        )
        .await
        .expect("the sign-in starts");
    let lasting = daemon
        .service_for(&test_provider_account_id())
        .await
        .expect("the home resolves");
    let started = lasting
        .ensure_started(services.dependencies.startup_timeout)
        .await;
    let canceled = sign_in.input.cancel().await;
    // Answered only once the sign-in's own service has stopped.
    let end = tokio::time::timeout(CRASH_WAIT, sign_in.completion).await;
    let launches = services.launches();
    let sign_in_process = launches.first().map(|launch| launch.process.id());
    let lasting_process = lasting.process_id();
    let is_sign_in_gone = match sign_in_process {
        Some(process_id) => wait_until_gone(process_id).await,
        None => false,
    };
    let is_lasting_serving = lasting.is_serving();
    let is_lasting_running = lasting_process.is_some_and(is_running);
    daemon
        .shutdown(DaemonStopIntent::Stop, daemon_stop_deadline())
        .await;

    assert!(started.is_ok(), "{started:?}");
    assert!(
        matches!(canceled, Ok(SignInAttemptCancelStatus::Canceled)),
        "{canceled:?}"
    );
    assert_eq!(end.ok(), Some(ProviderSignInEnd::Canceled));
    assert_eq!(
        launches.len(),
        2,
        "the lasting service joined the sign-in's process"
    );
    assert_ne!(sign_in_process, lasting_process);
    assert!(is_sign_in_gone, "the sign-in's own service runs on");
    assert!(
        is_lasting_serving && is_lasting_running,
        "the sign-in's end stopped the lasting service"
    );
}
