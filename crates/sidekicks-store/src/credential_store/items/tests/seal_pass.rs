//! The pass that seals the Linux items file again: its time for each seal, its one run while a
//! call waits, and a refused pass kept from starting again until the next start.

use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_platforms::{SealKey, is_superuser, make_unreadable, make_unwritable};

use super::sealed::{NO_SEAL_SERVICE, SEAL_FAILED, form};
use super::{
    Before, EARLIER, HELD_CALL_TIMEOUT, ITEMS, RECORD, SEALED, WORKFLOW, file_before, read_text,
    secret_items, status,
};
use crate::credential_store::SecretKeychain;
use crate::credential_store::file::SecretItemsFile;
use crate::credential_store::items::sealed_file::pass_unanswered;
use crate::credential_store::os::TestStoreAccess;
use crate::credential_store::seal::{TestSeal, TestSealAnswer};
use crate::credential_store::service::KeychainService;
use crate::data_folder::lock::DataFolderLock;

// How a case's pass is refused.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PassRefusal {
    // systemd's credential service refuses the item's seal.
    ItemSeal,
    // The file cannot be read once the probe passes.
    FileRead,
    // The items' seals come back weaker than the probe's.
    Weaker,
}

/// A pass sealing a plain file keeps running once its caller stops waiting, and a later call waits
/// for it and is served from the sealed file, one pass having run.
/// Mutation: run the pass inside the call's time, so each call drops it and starts it over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seal_pass_its_caller_left_lands_once() {
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let data_lock = DataFolderLock::take(folder.path()).expect("the test holds the folder");
    std::fs::write(folder.path().join(RECORD), NO_SEAL_SERVICE).expect("the test writes it");
    let plain = SecretItemsFile::new(data_lock.downgrade()).keychain(WORKFLOW, None);
    for account in [EARLIER, "second", "third", "fourth", "fifth"] {
        plain
            .write(account, &SecretString::from("earlier value"))
            .await
            .expect("the test fills the file");
    }
    let seal = TestSeal::new();
    // Five items' seals, each inside the check's 400 ms and 1.5 s in all, outlast the caller's
    // 1.2 s wait; the probe's are not delayed.
    seal.delay_seals_under(WORKFLOW, Duration::from_millis(300));
    let items = secret_items(
        &data_lock,
        &TestStoreAccess::sealing(Arc::clone(&seal)),
        false,
        Duration::from_millis(1_200),
    );
    let keychain = items.keychain(KeychainService::WorkflowSecrets);

    let scenario = async {
        let first = tokio::time::timeout(Duration::from_millis(1_200), keychain.read(EARLIER))
            .await
            .is_ok();
        seal.wait_for_seals(6).await;
        let later = keychain
            .read(EARLIER)
            .await
            .map_err(|refusal| refusal.cause());
        (first, later)
    };
    let (first, later) = tokio::time::timeout(Duration::from_secs(5), scenario)
        .await
        .expect("every call answers within its time");

    assert!(!first, "the caller stopped waiting while the pass ran");
    assert_eq!(
        later.map(|kept| kept.map(|kept| kept.expose_secret().to_owned())),
        Ok(Some("earlier value".to_owned()))
    );
    assert_eq!(seal.seals(), 7, "two probes and one seal per item");
    assert_eq!(
        read_text(&folder.path().join(RECORD)).as_deref(),
        Some(SEALED)
    );
    assert_eq!(form(folder.path()).as_deref(), Some("sealed"));
}

/// A seal that gives no answer within the check's time ends the pass, the file kept byte for byte
/// and its lock let go, so each later call and the relink answer with the pass's refusal within
/// their time rather than waiting on the file. Mutation: drop the time from the pass's seals in
/// `seal_held` (`within_pass_time`'s `timeout`), so the pass holds the lock and each call runs out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seal_with_no_answer_ends_the_pass_and_lets_the_file_go() {
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let data_lock = DataFolderLock::take(folder.path()).expect("the test holds the folder");
    std::fs::write(folder.path().join(RECORD), NO_SEAL_SERVICE).expect("the test writes it");
    let seal = TestSeal::new();
    file_before(&data_lock, &seal, Before::Plain).await;
    let bytes_before = std::fs::read(folder.path().join(ITEMS)).expect("the file is there");
    seal.delay_seals_under(WORKFLOW, Duration::from_secs(30));
    let items = secret_items(
        &data_lock,
        &TestStoreAccess::sealing(Arc::clone(&seal)),
        false,
        HELD_CALL_TIMEOUT,
    );
    let keychain = items.keychain(KeychainService::WorkflowSecrets);

    let scenario = async {
        let first = keychain.read(EARLIER).await.err();
        let later = keychain.read(EARLIER).await.err();
        let relink = items.empty_place().await.err();
        [first, later, relink]
    };
    let refusals = tokio::time::timeout(Duration::from_secs(5), scenario)
        .await
        .expect("every call answers within its time");

    let unanswered = pass_unanswered();
    for refusal in refusals {
        let refusal = refusal.expect("a pass with no answer refuses the call");
        assert_eq!(refusal.cause(), KeychainRefusalCause::Unavailable);
        assert_eq!(refusal.reason(), unanswered.reason());
    }
    assert_eq!(
        std::fs::read(folder.path().join(ITEMS)).expect("the file is there"),
        bytes_before
    );
    assert_eq!(
        read_text(&folder.path().join(RECORD)).as_deref(),
        Some(NO_SEAL_SERVICE)
    );
}

/// A pass the service or the file refuses, or that comes back weaker, starts no other this run: at
/// a first start a refused or weaker item seal records the plain file for the seal's failure and
/// serves it, accepted for the run; under a plain record a file that fails the pass refuses that
/// call, and the next is served plain with no pass. Mutation: never set `is_pass_refused`, so the
/// plain record's second call seals the item again; answer a weaker pass as one with no answer, so
/// each call refuses.
#[rstest]
#[case::first_start_whose_item_seal_refuses(
    None, PassRefusal::ItemSeal, true, Some(SEAL_FAILED), 0,
    Some(json!({"protection":"plain","reason":"sealFailed"}))
)]
#[case::plain_record_whose_file_fails_the_pass(
    Some(NO_SEAL_SERVICE), PassRefusal::FileRead, false, Some(NO_SEAL_SERVICE), 1,
    Some(json!({"protection":"plain","reason":"noSealService"}))
)]
#[case::first_start_whose_item_seals_come_back_weaker(
    None, PassRefusal::Weaker, true, Some(SEAL_FAILED), 0,
    Some(json!({"protection":"plain","reason":"sealFailed"}))
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_seal_pass_starts_no_other_this_run(
    #[case] record: Option<&str>,
    #[case] refusal: PassRefusal,
    #[case] is_first_served: bool,
    #[case] record_after: Option<&str>,
    #[case] second_seals: usize,
    #[case] status_after: super::Status,
) {
    // Root reads a file whatever its mode.
    if refusal == PassRefusal::FileRead && is_superuser() {
        return;
    }
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let data_lock = DataFolderLock::take(folder.path()).expect("the test holds the folder");
    if let Some(record) = record {
        std::fs::write(folder.path().join(RECORD), record).expect("the test writes the record");
    }
    let seal = TestSeal::new();
    file_before(&data_lock, &seal, Before::Plain).await;
    match refusal {
        PassRefusal::ItemSeal => seal.refuse_seals_under(WORKFLOW),
        // The probe's blob is built with the chip once asked for; the items' then come back
        // under the system key alone, below the probe's floor.
        PassRefusal::Weaker => seal.seal_with(SealKey::Chip, 0),
        PassRefusal::FileRead => {}
    }
    let items = secret_items(
        &data_lock,
        &TestStoreAccess::sealing(Arc::clone(&seal)),
        false,
        Duration::from_secs(5),
    );
    let keychain = items.keychain(KeychainService::WorkflowSecrets);

    // The file is darkened once the probe's seal is asked for, after its form is read.
    let seals = seal.seals();
    let release = seal.hold_next_seal();
    let darken = async {
        seal.wait_for_seals(seals + 1).await;
        let darkened = (refusal == PassRefusal::FileRead).then(|| {
            make_unreadable(&folder.path().join(ITEMS)).expect("the file is made unreadable")
        });
        if refusal == PassRefusal::Weaker {
            seal.seal_with(SealKey::SystemKey, 0);
        }
        drop(release);
        darkened
    };
    let scenario = async { tokio::join!(keychain.read(EARLIER), darken) };
    let (first, darkened) = tokio::time::timeout(Duration::from_secs(5), scenario)
        .await
        .expect("every call answers within its time");
    drop(darkened);
    let seals = seal.seals();
    let second = keychain.read(EARLIER).await;

    assert_eq!(first.is_ok(), is_first_served);
    assert_eq!(
        second
            .expect("the plain file serves")
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("earlier value")
    );
    assert_eq!(
        seal.seals() - seals,
        second_seals,
        "no pass seals the item again"
    );
    assert_eq!(form(folder.path()).as_deref(), Some("plain"));
    assert_eq!(
        read_text(&folder.path().join(RECORD)).as_deref(),
        record_after
    );
    assert_eq!(status(&items).await, status_after);
}

/// A cause the run checks again is forgotten once every sampled item opens, so a call whose pass
/// seals the items again leaves the status naming none. Mutation: drop `clear_opening` from
/// `open_sealed`, so the status keeps the cause from the earlier call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cause_is_forgotten_once_the_items_open_again() {
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let data_lock = DataFolderLock::take(folder.path()).expect("the test holds the folder");
    std::fs::write(folder.path().join(RECORD), SEALED).expect("the test writes the record");
    let seal = TestSeal::new();
    seal.seal_with(SealKey::SystemKey, 0);
    let sealed = SecretItemsFile::new(data_lock.downgrade())
        .keychain(WORKFLOW, Some(Arc::clone(&seal) as _));
    for account in [EARLIER, "second", "third", "fourth", "fifth"] {
        sealed
            .write(account, &SecretString::from("earlier value"))
            .await
            .expect("the test fills the file");
    }
    seal.answer(TestSealAnswer::Absent);
    let items = secret_items(
        &data_lock,
        &TestStoreAccess::sealing(Arc::clone(&seal)),
        false,
        Duration::from_millis(1_200),
    );
    let keychain = items.keychain(KeychainService::WorkflowSecrets);

    let missing = keychain.read(EARLIER).await.err();
    let status_missing = status(&items).await;
    seal.answer(TestSealAnswer::Serves);
    seal.seal_with(SealKey::Chip, 0);
    let opened = tokio::time::timeout(Duration::from_secs(5), keychain.read(EARLIER))
        .await
        .expect("the call answers within its time");
    let status_after = status(&items).await.expect("the file holds items");

    assert!(
        missing.is_some(),
        "the call with no seal service is refused"
    );
    assert!(
        opened.is_ok(),
        "the call once the items open again is served"
    );
    assert_eq!(
        status_missing,
        Some(json!({"protection":"sealedWithSystemKey","cannotOpen":"sealServiceMissing"}))
    );
    assert_eq!(status_after.get("cannotOpen"), None, "{status_after}");
}

/// An erase whose items file a pass still holds refuses within its own time, the file kept, so the
/// data folder stays and the erase can run again. Mutation: drop `within_call_time` from the
/// removal in `erase_all`, so the erase waits for the pass and deletes the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_erase_refuses_within_its_time_while_a_pass_holds_the_file() {
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let data_lock = DataFolderLock::take(folder.path()).expect("the test holds the folder");
    std::fs::write(folder.path().join(RECORD), NO_SEAL_SERVICE).expect("the test writes it");
    let plain = SecretItemsFile::new(data_lock.downgrade()).keychain(WORKFLOW, None);
    let accounts = [
        EARLIER, "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth",
        "tenth",
    ];
    for account in accounts {
        plain
            .write(account, &SecretString::from("earlier value"))
            .await
            .expect("the test fills the file");
    }
    let seal = TestSeal::new();
    // Ten items' seals, each inside the check's 200 ms and 1.5 s in all, outlast the caller's
    // 600 ms wait and the erase's own 600 ms after it; the probe's is not delayed.
    seal.delay_seals_under(WORKFLOW, Duration::from_millis(150));
    let items = secret_items(
        &data_lock,
        &TestStoreAccess::sealing(Arc::clone(&seal)),
        false,
        HELD_CALL_TIMEOUT,
    );
    let keychain = items.keychain(KeychainService::WorkflowSecrets);

    let scenario = async {
        let first = tokio::time::timeout(HELD_CALL_TIMEOUT, keychain.read(EARLIER))
            .await
            .is_ok();
        let erased = items.erase_all().await.err();
        let is_file_kept = folder.path().join(ITEMS).is_file();
        seal.wait_for_seals(accounts.len() + 1).await;
        (first, erased, is_file_kept)
    };
    let (first, erased, is_file_kept) = tokio::time::timeout(Duration::from_secs(5), scenario)
        .await
        .expect("every call answers within its time");

    assert!(!first, "the caller stopped waiting while the pass ran");
    let erased = erased.expect("the erase refuses while the pass holds the file");
    assert_eq!(erased.cause(), KeychainRefusalCause::Unavailable);
    assert!(
        erased
            .reason()
            .starts_with("a step on the secrets gave no answer within"),
        "{erased}"
    );
    assert!(is_file_kept, "the items file stays for the next erase");
}

/// A re-seal of a sealed file that fails on the file refuses that call and starts no other this
/// run: the next call probes once, seals no item, and is served from the file as it is. Mutation:
/// drop the `inspect_err` on `open_sealed`'s re-seal, so the second call seals the items again and
/// is refused again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_re_seal_that_fails_on_the_file_starts_no_other_this_run() {
    // Root writes into a folder whatever its mode.
    if is_superuser() {
        return;
    }
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let data_lock = DataFolderLock::take(folder.path()).expect("the test holds the folder");
    std::fs::write(folder.path().join(RECORD), SEALED).expect("the test writes the record");
    let seal = TestSeal::new();
    file_before(&data_lock, &seal, Before::Sealed(SealKey::SystemKey)).await;
    seal.seal_with(SealKey::Chip, 0);
    let unwritable = make_unwritable(folder.path()).expect("the folder is made unwritable");
    let items = secret_items(
        &data_lock,
        &TestStoreAccess::sealing(Arc::clone(&seal)),
        false,
        Duration::from_secs(5),
    );
    let keychain = items.keychain(KeychainService::WorkflowSecrets);

    let first = keychain.read(EARLIER).await;
    let seals = seal.seals();
    let second = keychain.read(EARLIER).await;
    drop(unwritable);

    assert!(first.is_err(), "the failed re-seal refuses the call");
    assert_eq!(
        second
            .expect("the sealed file serves as it is")
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("earlier value")
    );
    assert_eq!(
        seal.seals() - seals,
        1,
        "the probe alone seals; no pass runs"
    );
    assert_eq!(form(folder.path()).as_deref(), Some("sealed"));
}
