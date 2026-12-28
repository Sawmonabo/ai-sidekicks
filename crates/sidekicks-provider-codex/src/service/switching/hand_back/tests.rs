use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use secrecy::SecretString;
use serde_json::{Value, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::account::home_lock::AccountHomeLock;
use sidekicks_provider::driver::contract::account::{
    FirstRequestAfterMove, SessionAccountMove, SessionToMove,
};
use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_std::port_registration::PortRegistration;
use tempfile::TempDir;
use tokio::sync::oneshot;

use crate::account::CodexAccountLegs;
use crate::account::switch::move_codex_sessions;
use crate::app_server_protocol::{
    ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD, ACCOUNT_LOGIN_START_METHOD,
};
use crate::rate_limits::CodexRateLimitFiling;
use crate::server_requests::compose_token_refresh_refusal;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::test_service::{
    ScriptedCodexService, start_scripted_account_service_for, start_scripted_switching_service,
};
use crate::service::switching::test_moves::{RecordedMoves, SessionQueue, switching_person};
use crate::service::switching::test_sign_in::{
    AccountHomes, TEST_PLAN, answer_through_login, compose_access_token, write_sign_in,
};

/// The `ChatGPT` workspace each test account signs in to, by account.
const WORKSPACE_LEFT: &str = "workspace-of-the-account-left";
const WORKSPACE_TO: &str = "workspace-of-the-account-moved-to";
const WORKSPACE_OTHER: &str = "workspace-of-an-account-a-later-switch-moves-onto";

/// The key sealed for the account left where it signs in with one.
const TEST_KEY: &str = "sk-the-key-of-the-account-left";

/// The switching service carrying the account a switch leaves, the home service of the account it
/// moves onto, where that account's renewal runs, a third account a later switch may move onto,
/// the legs over them, and two sessions on the switching service: one the switch names, with its
/// lead's binding, and one it does not.
struct Fixture {
    legs: Arc<CodexAccountLegs>,
    switching: ScriptedCodexService,
    home_to: ScriptedCodexService,
    moves: Arc<RecordedMoves>,
    named: SessionQueue,
    lead: SessionToMove,
    unnamed: SessionQueue,
    left: ProviderAccountId,
    to: ProviderAccountId,
    other: ProviderAccountId,
    tokens: HashMap<ProviderAccountId, String>,
    _folder: TempDir,
}

impl Fixture {
    // The fixture, the account left signing in with [`TEST_KEY`] where `is_left_on_a_key`, its
    // home still holding a `ChatGPT` sign-in.
    async fn new(is_left_on_a_key: bool) -> Self {
        let folder = tempfile::tempdir().expect("a scratch folder is made");
        let left = test_provider_account_id();
        let to = ProviderAccountId::new("account-2".to_owned()).expect("a valid account id");
        let other = ProviderAccountId::new("account-3".to_owned()).expect("a valid account id");
        let mut switching = start_scripted_switching_service();
        let home_to = start_scripted_account_service_for(to.clone());
        let homes = HashMap::from([
            (left.clone(), folder.path().join(WORKSPACE_LEFT)),
            (to.clone(), home_to.service.home().codex_home.clone()),
            (other.clone(), folder.path().join(WORKSPACE_OTHER)),
        ]);
        let mut tokens = HashMap::new();
        for (account, workspace) in [
            (&left, WORKSPACE_LEFT),
            (&to, WORKSPACE_TO),
            (&other, WORKSPACE_OTHER),
        ] {
            let token = compose_access_token(workspace);
            write_sign_in(&homes[account], workspace, &token);
            tokens.insert(account.clone(), token);
        }
        let api_keys = if is_left_on_a_key {
            HashMap::from([(left.clone(), SecretString::from(TEST_KEY))])
        } else {
            HashMap::new()
        };
        AccountHomes {
            homes,
            current: left.clone(),
            api_keys,
        }
        .register_on(&switching.dependencies.provider_accounts);
        let registry = CodexServiceRegistry::holding(&switching);
        registry.hold(&home_to.service);
        let moves = Arc::new(RecordedMoves::default());
        let home_lock = Arc::new(PortRegistration::new("account home lock"));
        assert!(
            home_lock
                .register(Arc::new(AccountHomeLock::default()))
                .is_ok()
        );
        let legs = CodexAccountLegs::new(
            registry,
            Arc::clone(&switching.dependencies),
            CodexRateLimitFiling::new(Arc::new(PortRegistration::new("usage"))),
            Arc::new(PortRegistration::new("provider account registry")),
            Arc::clone(&moves) as Arc<dyn RuntimeBindingWriter>,
            home_lock,
        );

        // The service carries the account left, as its start handed it.
        let service = Arc::clone(&switching.service);
        let connection = service.connection().expect("the service is up");
        let account = Arc::clone(&switching.dependencies.switching);
        let (handed, _login) = tokio::join!(
            account.hand_at_start(&service, &connection, None),
            answer_through_login(&mut switching, false)
        );
        handed.expect("the start's login is answered");

        let named = SessionQueue::new(new_session_id(), left.clone(), &moves);
        let unnamed = SessionQueue::new(new_session_id(), left.clone(), &moves);
        // The tasks end with the test's runtime.
        let _named_drained = named.attach(&switching.service);
        let _unnamed_drained = unnamed.attach(&switching.service);
        let lead = SessionToMove {
            target: named.session_id.into(),
            run_id: new_run_id(),
            binding_id: RuntimeBindingId::new(mint_uuid_v7().to_string()).expect("a binding id"),
        };
        Self {
            legs,
            switching,
            home_to,
            moves,
            named,
            lead,
            unnamed,
            left,
            to,
            other,
            tokens,
            _folder: folder,
        }
    }

    // Switches from the account left onto the other for `person`, naming the lead's session, and
    // answers the named session's move once it landed.
    async fn switch(&mut self, person: DeviceId) -> SessionAccountMove {
        let (report, results) = SessionAccountMove::collect_reports();
        let ((), _login) = tokio::join!(
            move_codex_sessions(
                &self.legs,
                self.to.clone(),
                vec![self.lead.clone()],
                person,
                oneshot::channel().0,
                report
            ),
            answer_through_login(&mut self.switching, false)
        );
        let moved = results();
        let mut moved = moved.into_iter();
        let named = moved
            .next()
            .expect("the switch answers the named session's move");
        assert!(moved.next().is_none());
        named.expect("the move lands")
    }

    // The account each binding of the two sessions was last moved onto: the lead's, the named
    // session's record's and the other session's record's.
    fn binding_accounts(&self) -> Vec<Option<ProviderAccountId>> {
        self.moves.last_accounts(&[
            &self.lead.binding_id,
            &self.named.record_binding,
            &self.unnamed.record_binding,
        ])
    }

    // Every request the switching service's connection sent that the test has not read.
    fn unread_requests(&mut self) -> Vec<Value> {
        std::iter::from_fn(|| self.switching.script.sent.try_recv().ok())
            .map(|text| serde_json::from_str(&text).expect("the connection sends JSON"))
            .collect()
    }
}

// Sends the switching service Codex's refresh of the tokens of the account moved onto, and answers
// that account's renewal leaving the refused token in place, so the login is dead.
async fn refuse_the_renewal(fixture: &mut Fixture) {
    fixture.switching.script.send(&json!({
        "jsonrpc": "2.0",
        "id": "refresh",
        "method": ACCOUNT_CHATGPT_AUTH_TOKENS_REFRESH_METHOD,
        "params": {"reason": "unauthorized", "previousAccountId": WORKSPACE_TO},
    }));
    let renewing = fixture.home_to.next_request("account/read").await;
    assert_eq!(
        renewing["params"]["refreshToken"],
        json!(true),
        "{renewing}"
    );
    fixture.home_to.script.answer(&renewing, &signed_in());
}

fn signed_in() -> Value {
    json!({"account": {"type": "chatgpt"}, "requiresOpenaiAuth": true})
}

async fn settle(moved: SessionAccountMove) -> FirstRequestAfterMove {
    moved
        .into_first_request()
        .await
        .expect("the first request settles")
}

// Killed by settling the watches as run at the check's answer once a hand-back took the window,
// by reporting the moves back, which would show a second move per session to the daemon, and by
// moving the sessions before Codex confirms that it took the previous credentials.
#[tokio::test]
async fn a_refused_login_after_a_switch_hands_the_previous_account_back() {
    let mut fixture = Fixture::new(false).await;
    let person = switching_person();
    let named_move = fixture.switch(person.clone()).await;

    // Codex runs the check's workspace check on the new login, which it refuses, and asks for
    // fresh tokens before it answers the read.
    let check = fixture.switching.next_request("account/read").await;
    refuse_the_renewal(&mut fixture).await;
    let answer = fixture.switching.script.next_sent().await;
    fixture.switching.script.answer(&check, &signed_in());
    let handed = answer_through_login(&mut fixture.switching, false).await;

    let named = settle(named_move).await;
    fixture.named.wait_until_seen(2).await;
    fixture.unnamed.wait_until_seen(2).await;
    let reported = fixture.moves.settle_reported().await;
    let left = fixture.left.clone();
    let to = fixture.to.clone();

    assert_eq!(
        answer,
        json!({
            "jsonrpc": "2.0",
            "id": "refresh",
            "error": compose_token_refresh_refusal(),
        })
    );
    assert_eq!(handed.methods, [ACCOUNT_LOGIN_START_METHOD]);
    assert_eq!(handed.carried_at_login, Some(to.clone()));
    assert_eq!(
        handed.login["params"],
        json!({
            "type": "chatgptAuthTokens",
            "accessToken": fixture.tokens[&left],
            "chatgptAccountId": WORKSPACE_LEFT,
            "chatgptPlanType": TEST_PLAN,
        })
    );
    assert_eq!(
        fixture.switching.service.provider_account_id(),
        Some(left.clone())
    );
    assert_eq!(named, FirstRequestAfterMove::HandedBack);
    assert_eq!(reported, [FirstRequestAfterMove::HandedBack]);
    assert_eq!(fixture.binding_accounts(), vec![Some(left.clone()); 3]);
    let moved_to_and_back = [
        format!("moved to {}", to.as_str()),
        format!("moved to {}", left.as_str()),
    ];
    assert_eq!(fixture.named.seen(), moved_to_and_back);
    assert_eq!(fixture.unnamed.seen(), moved_to_and_back);
    assert_eq!(
        fixture.moves.reported(),
        [(fixture.unnamed.session_id, to, Some(person))]
    );
    assert_eq!(
        fixture.unread_requests(),
        Vec::<Value>::new(),
        "the hand-back sent more than one login"
    );
}

// Killed by the key handed without checking that the service still carries the account the window
// moved onto: the account left's read is sent after the later switch, which it would undo, and
// the window's watch waits on that read instead of settling.
#[tokio::test]
async fn a_key_hand_back_sends_nothing_once_another_switch_landed() {
    let mut fixture = Fixture::new(true).await;
    let named_move = fixture.switch(switching_person()).await;
    let _check = fixture.switching.next_request("account/read").await;
    let switching = Arc::clone(&fixture.switching.dependencies.switching);
    let service = Arc::clone(&fixture.switching.service);
    let connection = service.connection().expect("the service is up");
    let other = fixture.other.clone();

    // The refresh hands back under the hand, as its answer does, so the key's task waits for it.
    let hand = switching.hands.lock().await;
    let rollback = switching
        .hand_back(
            &fixture.to,
            &connection,
            tokio_util::sync::CancellationToken::new(),
        )
        .expect("the refresh opens a key hand-back");
    rollback();
    assert_eq!(switching.carried_account(), Some(fixture.to.clone()));
    let (switched, landed) = tokio::join!(
        switching.hand_switch_holding(
            crate::service::switching::LoginOrigin::Serving,
            &service,
            &connection,
            other.clone(),
            Vec::new(),
            None
        ),
        answer_through_login(&mut fixture.switching, false)
    );
    switched.expect("the later switch's login is answered");
    drop(hand);
    let named = tokio::time::timeout(Duration::from_secs(5), settle(named_move))
        .await
        .expect("the window's watch settles");

    assert_eq!(landed.methods, [ACCOUNT_LOGIN_START_METHOD]);
    assert_eq!(named, FirstRequestAfterMove::Unobserved);
    assert_eq!(switching.carried_account(), Some(other.clone()));
    assert_eq!(service.provider_account_id(), Some(other));
    assert_eq!(
        fixture.unread_requests(),
        Vec::<Value>::new(),
        "the key was handed over the later switch"
    );
}
