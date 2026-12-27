//! The switching service's home on real processes: rejoined by its record after a restart and
//! listed for the backup, holding the conversations a purge deletes there, and apart from the
//! account home whose socket a terminal's plain `codex` joins.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_platforms::CAN_BIND_A_SOCKET_LISTENER;
use sidekicks_provider::driver::daemon_stop::{DaemonStopIntent, daemon_stop_deadline};
use sidekicks_provider::driver::session_control::{PurgeSessionParams, SessionConversation};
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

use super::stand_in::{per_home_services, this_daemon};
use crate::service::home::{CodexConversationHome, CodexHomeKind};
use crate::service::registry::switching_home;
use crate::service::supervisor::test_service::read_tree;
use crate::service::supervisor::{CodexService, CodexServiceDependencies, CodexServiceId};
use crate::service::switching::test_sign_in::{AccountHomes, compose_access_token, write_sign_in};
use crate::session::purge::{CodexServiceRestarts, purge_codex_conversations};

/// The conversation the purge deletes from the switching home.
const SWITCHING_THREAD: &str = "switching-thread-1";

/// The `ChatGPT` workspace the test's account signs in to.
const TEST_WORKSPACE: &str = "workspace-of-the-test-account";

/// A purge's restarts where every delete is answered, so none is restarting or restarted.
struct NoRestarts;

impl CodexServiceRestarts for NoRestarts {
    fn is_restarting(&self, _service_id: CodexServiceId) -> bool {
        false
    }

    fn restart(&self, _service: &Arc<CodexService>) {
        panic!("an answered delete restarts no service");
    }
}

// Signs the test's account in within its own home and has `dependencies`' switching service find
// it there as the current account, so each of its starts hands that account's tokens.
fn sign_in(dependencies: &CodexServiceDependencies, account_home: &Path) {
    write_sign_in(
        account_home,
        TEST_WORKSPACE,
        &compose_access_token(TEST_WORKSPACE),
    );
    AccountHomes {
        homes: HashMap::from([(test_provider_account_id(), account_home.to_owned())]),
        current: test_provider_account_id(),
        api_keys: HashMap::new(),
    }
    .register_on(&dependencies.provider_accounts);
}

// Fails when the purge sends an unpinned conversation's delete to its account's service, which
// then starts in the account home and writes there, instead of to the switching service.
#[tokio::test(flavor = "multi_thread")]
async fn a_purge_deletes_an_unpinned_conversation_from_the_switching_home_alone() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let services = per_home_services(CodexHomeKind::Account(test_provider_account_id()));
    let startup_timeout = services.dependencies.startup_timeout;
    let registry = this_daemon(&services);
    let account_home = services.home.codex_home.clone();
    sign_in(&services.dependencies, &account_home);
    let before = read_tree(&account_home);
    let mut runtime_metadata = Map::new();
    CodexConversationHome::Switching.keep_in(&mut runtime_metadata);
    let params = PurgeSessionParams {
        place: None,
        session_id: new_session_id(),
        conversations: vec![SessionConversation {
            plan_file_paths: Vec::new(),
            resume_handle: SWITCHING_THREAD.to_owned(),
            provider_account_id: test_provider_account_id(),
            runtime_metadata,
        }],
    };

    let purged = purge_codex_conversations(
        &registry,
        &NoRestarts,
        &services.folder.path().join("roles"),
        startup_timeout,
        &params,
    )
    .await;
    let after = read_tree(&account_home);
    registry
        .shutdown(DaemonStopIntent::Stop, daemon_stop_deadline())
        .await;
    let deleted: Vec<Value> = services
        .script
        .recorded_requests(&switching_home(&services.dependencies.data_folder))
        .into_iter()
        .filter(|request| request["method"] == "thread/delete")
        .map(|request| request["params"]["threadId"].clone())
        .collect();

    assert!(purged.is_ok(), "{purged:?}");
    assert_eq!(deleted, vec![Value::from(SWITCHING_THREAD)]);
    assert_eq!(before, after, "the purge touched the account home");
}
