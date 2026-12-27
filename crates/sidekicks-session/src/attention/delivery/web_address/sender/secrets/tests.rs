//! The person's calls on the web address and its secret, and the test message, over a test
//! database and a keychain in memory that refuses the calls a test names.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::OptionalExtension as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};
use sidekicks_contracts::attention::{
    AttentionDeliveryChannel, AttentionDeliveryOutcome, AttentionDeliveryResult,
    AttentionDeliverySecret, AttentionWebAddressReading,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::CredentialStore;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_std::scheduler::test_wall_clock::TestWallClock;
use sidekicks_store::credential_store::items::{SecretItems, SecretItemsStart};
use sidekicks_store::credential_store::os::TestStoreAccess;
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_store::credential_store::{KeychainRefusal, SecretKeychain};
use sidekicks_store::data_folder::lock::DataFolderAccess;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_workspace::machine_settings::FixedMachineSettings;
use tempfile::TempDir;
use tokio::sync::watch;

use super::WebAddressCallError;
use crate::attention::delivery::DeliveryDependencies;
use crate::attention::delivery::outcome::attempt_outcome_statement;
use crate::attention::delivery::web_address::SIGNING_SECRET_ACCOUNT;
use crate::attention::delivery::web_address::sender::WebAddressSender;
use crate::attention::projection::{MACHINE_VERSION_BUMP_SQL, statement};
use crate::attention::test_log::AttentionTestLog;

const DECIDE_SENT_SQL: &str = "INSERT INTO attention_deliveries
    (entry_id, banner_state, web_address_state, web_address_attempt_count)
  VALUES (@entry_id, 'withheld', 'pending', 0)";

// Two first saves at once leave the one secret shown standing: the second waits for the first and
// sees its address. Mutation: the secrets' lock not held across the save.
#[tokio::test]
async fn two_first_saves_at_once_leave_the_shown_secret_standing() {
    let fixture = Fixture::new().await;
    let (first, second) = tokio::join!(
        fixture.save("https://ntfy.sh/one"),
        fixture.save("https://ntfy.sh/two")
    );
    let shown: Vec<String> = [first, second]
        .into_iter()
        .filter_map(|saved| saved.expect("both saves are kept"))
        .collect();
    assert_eq!(shown.len(), 1, "one save shows a secret");
    assert_eq!(
        fixture.keychain.item(SIGNING_SECRET_ACCOUNT).as_ref(),
        shown.first()
    );
}

// A rotate replaces the secret and shows the new one; the list reads the address's scheme and host
// only; a removal takes the address, its secret, its outcome row and every message still to send,
// those dropped uncounted, the rows before the keychain's items, and a keychain that does not open
// changes nothing. Mutations: the path shown in the list; a removal leaving the secret, the
// outcome row or a waiting message; a dropped message counted; the keychain read before the rows
// dropped or moved after them; the keychain removals moved before the rows.
#[tokio::test]
async fn a_removal_takes_the_address_its_secret_its_row_and_its_messages() {
    let fixture = Fixture::new().await;
    let first = fixture
        .save("https://u:p@ntfy.sh:8443/topic?auth=SECRET")
        .await
        .expect("the save is kept")
        .expect("the first save shows a secret");
    let rotated = fixture
        .sender
        .rotate_signing_secret()
        .await
        .expect("an address is saved")
        .signing_secret;
    assert_ne!(rotated.as_str(), first);
    assert_eq!(
        fixture.keychain.item(SIGNING_SECRET_ACCOUNT).as_deref(),
        Some(rotated.as_str())
    );

    let entry = fixture.queue_message().await;

    let AttentionWebAddressReading::Saved { host } = fixture.sender.address().await else {
        panic!("the saved address is present");
    };
    assert_eq!(host.as_str(), "https://ntfy.sh");
    let outcomes = fixture
        .sender
        .read_outcomes()
        .await
        .expect("the list reads");
    assert_eq!(
        outcomes
            .web_address
            .last_outcome
            .map(|outcome| outcome.result),
        Some(AttentionDeliveryResult::Refused)
    );
    assert!(
        fixture
            .keychain
            .item(crate::attention::delivery::MAIL_PASSWORD_ACCOUNT)
            .is_none()
    );

    // A keychain that does not open refuses before any row changes.
    *lock(&fixture.keychain.is_refusing) = true;
    let (code, _) = refusal_of(
        fixture
            .sender
            .remove_address()
            .await
            .expect_err("the keychain cannot be used"),
    );
    assert_eq!(code, RefusalCode::AttentionDeliveryStoreUnavailable);
    *lock(&fixture.keychain.is_refusing) = false;
    assert_eq!(
        (
            fixture.count("SELECT COUNT(*) FROM attention_delivery_outcomes"),
            fixture.count("SELECT COUNT(*) FROM attention_web_address_sends"),
        ),
        (1, 1),
        "nothing changes"
    );

    // A keychain removal refused after the rows leaves the address saved, its rows gone.
    *lock(&fixture.keychain.is_refusing_removals) = true;
    let (code, _) = refusal_of(
        fixture
            .sender
            .remove_address()
            .await
            .expect_err("the keychain refuses the removal"),
    );
    assert_eq!(code, RefusalCode::AttentionDeliveryStoreUnavailable);
    *lock(&fixture.keychain.is_refusing_removals) = false;
    assert_eq!(
        (
            fixture.count("SELECT COUNT(*) FROM attention_delivery_outcomes"),
            fixture.count("SELECT COUNT(*) FROM attention_web_address_sends"),
        ),
        (0, 0),
        "the rows go first"
    );
    assert!(
        matches!(
            fixture.sender.address().await,
            AttentionWebAddressReading::Saved { .. }
        ),
        "the address stays saved"
    );

    fixture
        .sender
        .remove_address()
        .await
        .expect("the removal is kept");
    assert!(lock(&fixture.keychain.items).is_empty(), "both secrets go");
    let delivery: (String, i64) = fixture
        .log
        .database
        .reader()
        .query_row(
            "SELECT web_address_state, web_address_attempt_count FROM attention_deliveries
              WHERE entry_id = ?1",
            [&entry],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .expect("the delivery reads")
        .expect("the delivery stays");
    assert_eq!(delivery, ("undelivered".to_owned(), 0));
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM attention_web_address_sends"),
        0
    );
    assert_eq!(
        fixture.count("SELECT COUNT(*) FROM attention_delivery_outcomes"),
        0
    );
    assert_eq!(
        fixture.sender.address().await,
        AttentionWebAddressReading::Empty {}
    );
}

/// A keychain in memory that yields once in each write, so two calls interleave, and refuses the
/// calls a test names with the refusal of a store that does not open.
struct TestKeychain {
    items: Mutex<BTreeMap<String, String>>,
    // Every call refused while set.
    is_refusing: Mutex<bool>,
    // Every removal refused while set, every other call answered.
    is_refusing_removals: Mutex<bool>,
    // The account whose next write is refused.
    refused_write: Mutex<Option<&'static str>>,
    // A keychain whose store never opens, the source of each refusal.
    unopened: Arc<dyn SecretKeychain>,
    _folder: TempDir,
}

impl TestKeychain {
    fn new() -> Arc<Self> {
        let folder = tempfile::tempdir().expect("the test makes a temporary folder");
        let access = TestStoreAccess::new(CredentialStore::in_memory());
        access
            .opens
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let items = SecretItems::new(SecretItemsStart {
            data_folder: DataFolderAccess::for_test(folder.path()),
            runs_while_logged_out: false,
            access: access as _,
            call_timeout: Duration::from_secs(5),
        })
        .expect("the system gives random bytes");
        Arc::new(Self {
            items: Mutex::new(BTreeMap::new()),
            is_refusing: Mutex::new(false),
            is_refusing_removals: Mutex::new(false),
            refused_write: Mutex::new(None),
            unopened: Arc::new(items.keychain(KeychainService::DeliverySecrets)),
            _folder: folder,
        })
    }

    async fn refusal(&self) -> KeychainRefusal {
        self.unopened
            .accounts()
            .await
            .expect_err("a store that does not open refuses")
    }

    fn item(&self, account: &str) -> Option<String> {
        lock(&self.items).get(account).cloned()
    }
}

impl SecretKeychain for TestKeychain {
    fn write<'call>(
        &'call self,
        account: &'call str,
        value: &'call SecretString,
    ) -> BoxFuture<'call, Result<(), KeychainRefusal>> {
        async move {
            tokio::task::yield_now().await;
            let is_refused = *lock(&self.is_refusing)
                || lock(&self.refused_write)
                    .take_if(|refused| *refused == account)
                    .is_some();
            if is_refused {
                return Err(self.refusal().await);
            }
            lock(&self.items).insert(account.to_owned(), value.expose_secret().to_owned());
            Ok(())
        }
        .boxed()
    }

    fn read<'call>(
        &'call self,
        account: &'call str,
    ) -> BoxFuture<'call, Result<Option<SecretString>, KeychainRefusal>> {
        async move {
            if *lock(&self.is_refusing) {
                return Err(self.refusal().await);
            }
            Ok(self.item(account).map(SecretString::from))
        }
        .boxed()
    }

    fn remove<'call>(
        &'call self,
        account: &'call str,
    ) -> BoxFuture<'call, Result<bool, KeychainRefusal>> {
        async move {
            if *lock(&self.is_refusing) || *lock(&self.is_refusing_removals) {
                return Err(self.refusal().await);
            }
            Ok(lock(&self.items).remove(account).is_some())
        }
        .boxed()
    }

    fn accounts(&self) -> BoxFuture<'_, Result<Vec<String>, KeychainRefusal>> {
        async move {
            if *lock(&self.is_refusing) {
                return Err(self.refusal().await);
            }
            Ok(lock(&self.items).keys().cloned().collect())
        }
        .boxed()
    }
}

struct Fixture {
    log: AttentionTestLog,
    keychain: Arc<TestKeychain>,
    sender: WebAddressSender,
}

impl Fixture {
    /// A database with one named session and this machine's row, nothing saved in the keychain.
    async fn new() -> Self {
        let log = AttentionTestLog::new().await;
        let reader = log.database.reader();
        insert_session_row(
            &reader,
            log.session_id.text().as_str(),
            Some("Nightly bump"),
            None,
        );
        reader
            .execute(
                "INSERT INTO local_machine (singleton, machine_id, owner_user_id, name, minted_at)
                 VALUES (1, '018f0000-0000-7000-8000-0000000000a1',
                         '018f0000-0000-7000-8000-0000000000a2', 'studio-mac',
                         '2026-10-29T09:00:00.000Z')",
                [],
            )
            .expect("the test records this machine");
        let clock = Arc::new(TestWallClock::default());
        let scheduler = Arc::new(Scheduler::start(
            Arc::clone(&clock) as _,
            None,
            watch::channel(0).1,
        ));
        let keychain = TestKeychain::new();
        let sender = WebAddressSender::new(DeliveryDependencies {
            writer: Arc::clone(&log.writer),
            pool: Arc::clone(&log.pool),
            changes: log.changes.clone(),
            settings: Arc::new(FixedMachineSettings(MachineSettings::default())),
            keychain: Arc::clone(&keychain) as _,
            scheduler,
            clock: clock as _,
        });
        Self {
            log,
            keychain,
            sender,
        }
    }

    async fn save(&self, address: &str) -> Result<Option<String>, WebAddressCallError> {
        let address: AttentionDeliverySecret =
            serde_json::from_value(json!(address)).expect("the address reads as a secret");
        self.sender.save_address(&address).await.map(|saved| {
            saved
                .signing_secret
                .map(|secret| secret.as_str().to_owned())
        })
    }

    /// One decided wait whose message is queued, beside a recorded attempt; returns its entry.
    async fn queue_message(&self) -> String {
        let run_id = self.log.run(None);
        self.log
            .append(self.log.run_state(run_id, "waitingForInput", 2, json!({})))
            .await;
        let entry = self.log.entry_of(run_id);
        self.log
            .writer
            .write(vec![
                statement(
                    DECIDE_SENT_SQL,
                    vec![("@entry_id".into(), entry.clone().into())],
                ),
                statement(&MACHINE_VERSION_BUMP_SQL, Vec::new()),
                attempt_outcome_statement(
                    AttentionDeliveryChannel::WebAddress,
                    &AttentionDeliveryOutcome {
                        at: WireInstant::try_from("2026-10-29T09:00:00.000Z".to_owned())
                            .expect("an instant"),
                        result: AttentionDeliveryResult::Refused,
                        cause: None,
                        stage: None,
                        http_status: None,
                        smtp_code: None,
                        undelivered: SafeInt::ZERO,
                    },
                ),
            ])
            .await
            .expect("the test decides the entry and records an attempt");
        self.log
            .database
            .reader()
            .execute(
                "INSERT INTO attention_web_address_sends (entry_id, body, next_attempt_at)
                 VALUES (?1, x'7b7d', '2026-10-29T09:00:05.000Z')",
                [&entry],
            )
            .expect("the test queues the message");
        entry
    }

    fn count(&self, sql: &str) -> i64 {
        self.log
            .database
            .reader()
            .query_row(sql, [], |row| row.get(0))
            .expect("the test's count runs")
    }
}

fn refusal_of(error: WebAddressCallError) -> (RefusalCode, Option<Value>) {
    let WebAddressCallError::Refused(refusal) = error else {
        panic!("the call is refused, not failed");
    };
    (
        refusal.code,
        refusal.detail.map(|detail| Value::Object(*detail)),
    )
}
