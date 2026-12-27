//! The staged set's tests: staging order, a retry's answer, each refusal's cause, the provider's
//! limit at its edge, and an unstage that keeps the artifact.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::session::draft::{
    SessionAttachmentLimitReason, SessionAttachmentRefusal, SessionAttachmentRefusalCause,
    SessionAttachmentSummary, StagedSessionAttachment,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::WallClockTimer;
use sidekicks_provider::driver::attachments::PictureRefusal;

use super::{StagedAttachmentStore, StagingSource, copy_failed};
use crate::admission::UploadAdmission;
use crate::ingest::limits::MAX_ACTIVE_INGEST_STREAMS;
use crate::ingest::service::ArtifactIngestService;
use crate::test_store::ArtifactTestStore;

/// The largest plain text file the stand-in provider takes.
const STAND_IN_LIMIT_BYTES: u64 = 8;

/// The free room the disk-full test's volume reports.
const SMALL_VOLUME_FREE_BYTES: u64 = 2;

#[tokio::test]
async fn three_files_stage_in_the_order_they_were_staged() {
    let store = ArtifactTestStore::open().await;
    let staging = staging_store(&store, Arc::clone(&store.admission));
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let mut staged = Vec::new();
    for (name, contents) in [("a.txt", "one"), ("b.txt", "three"), ("c.txt", "seven")] {
        let summary = staging
            .stage(
                store.session_id,
                &client_id(),
                None,
                file(&folder, name, contents),
                None,
            )
            .await
            .expect("the stage is no fault")
            .expect("a text file stages");
        assert_eq!(summary.file_name.as_str(), name);
        assert_eq!(summary.mime_type.as_str(), "text/plain");
        assert_eq!(
            summary.size_bytes.get(),
            u64::try_from(contents.len()).expect("a length fits in u64")
        );
        staged.push(summary);
    }
    assert_eq!(set_of(&staging, &store).await, staged);
}

#[tokio::test]
async fn a_retried_item_finds_its_first_answer() {
    let store = ArtifactTestStore::open().await;
    let staging = staging_store(&store, Arc::clone(&store.admission));
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let staged_id = client_id();
    let mut expected = Vec::new();
    for name in ["first.txt", "second.txt"] {
        let summary = staging
            .stage(
                store.session_id,
                &staged_id,
                None,
                StagingSource::Bytes {
                    file_name: name.to_owned(),
                    bytes: name.as_bytes().to_vec(),
                },
                None,
            )
            .await
            .expect("the stage is no fault")
            .expect("a resource's text stages");
        expected.push(StagedSessionAttachment {
            client_staging_id: staged_id.clone(),
            artifact_id: summary.artifact_id,
        });
    }
    let refused_id = client_id();
    let cause = staging
        .stage(
            store.session_id,
            &refused_id,
            None,
            folder_source(folder.path()),
            None,
        )
        .await
        .expect("the stage is no fault")
        .expect_err("a folder is refused");
    let refusal = SessionAttachmentRefusal {
        client_staging_id: refused_id.clone(),
        part: None,
        name: NonEmptyText::new("folder".to_owned()).expect("a name has words"),
        cause,
    };
    staging
        .reserve_pick(
            store.session_id,
            &refused_id,
            std::slice::from_ref(&refusal),
        )
        .await
        .expect("the refusal is kept");

    let refused_contents = ["third.txt", "fourth.txt"].map(|name| SessionAttachmentRefusal {
        client_staging_id: staged_id.clone(),
        part: None,
        name: NonEmptyText::new(name.to_owned()).expect("a file name is nonempty"),
        cause: copy_failed("Read failed"),
    });
    staging
        .reserve_pick(store.session_id, &staged_id, &refused_contents)
        .await
        .expect("both refused contents are kept");
    let retried = staging
        .earlier_answer(store.session_id, &staged_id)
        .await
        .expect("the read is no fault")
        .expect("the resource has an answer");
    assert_eq!(retried.staged, expected);
    assert_eq!(retried.refused, refused_contents);
    let refused = staging
        .earlier_answer(store.session_id, &refused_id)
        .await
        .expect("the read is no fault")
        .expect("the folder has an answer");
    assert_eq!(refused.staged, Vec::new());
    assert_eq!(refused.refused, [refusal]);
    let other_session = SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
    let unrelated = staging
        .earlier_answer(other_session, &staged_id)
        .await
        .expect("the read is no fault");
    assert!(unrelated.is_none());
    let unknown = staging
        .earlier_answer(store.session_id, &client_id())
        .await
        .expect("the read is no fault");
    assert!(unknown.is_none());
    assert_eq!(
        set_of(&staging, &store).await.len(),
        expected.len(),
        "the retry staged nothing more"
    );
}

#[tokio::test]
async fn each_refused_file_carries_its_own_cause() {
    let store = ArtifactTestStore::open().await;
    let staging = staging_store(&store, Arc::clone(&store.admission));
    let folder = tempfile::tempdir().expect("the test makes a folder");

    let folder_cause = refused_cause(&staging, &store, folder_source(folder.path())).await;
    assert!(matches!(
        folder_cause,
        SessionAttachmentRefusalCause::Limit(limit)
            if limit.reason == SessionAttachmentLimitReason::Folder
    ));

    let missing = folder.path().join("missing.txt");
    let copy_cause = refused_cause(
        &staging,
        &store,
        StagingSource::File {
            path: missing,
            file_name: None,
        },
    )
    .await;
    assert!(matches!(
        copy_cause,
        SessionAttachmentRefusalCause::CopyFailed(failure)
            if failure.detail.as_str() == "File not found"
    ));

    // Every upload place taken, so the file only waits on the others.
    let mut open_uploads = Vec::new();
    for _ in 0..MAX_ACTIVE_INGEST_STREAMS {
        open_uploads.push(
            store
                .admission
                .admit(1, None)
                .await
                .expect("an upload admits"),
        );
    }
    let busy_cause = refused_cause(&staging, &store, file(&folder, "busy.txt", "abc")).await;
    assert!(matches!(
        busy_cause,
        SessionAttachmentRefusalCause::IngestBusy(_)
    ));
    drop(open_uploads);

    let small_volume = staging_store(
        &store,
        Arc::new(UploadAdmission::new(
            crate::test_store::test_spool(folder.path()),
            |_folder| Ok(SMALL_VOLUME_FREE_BYTES),
        )),
    );
    let full_cause = refused_cause(&small_volume, &store, file(&folder, "full.txt", "abc")).await;
    assert!(matches!(
        full_cause,
        SessionAttachmentRefusalCause::DiskFull(full)
            if full.available_bytes.get() == SMALL_VOLUME_FREE_BYTES
    ));

    assert_eq!(set_of(&staging, &store).await, Vec::new());
    assert_eq!(
        store.count_rows("artifact_manifests"),
        0,
        "no refusal stored anything"
    );
}

#[tokio::test]
async fn a_file_past_the_providers_limit_is_refused_in_its_words_and_one_at_it_stages() {
    let store = ArtifactTestStore::open().await;
    let staging = staging_store(&store, Arc::clone(&store.admission));
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let limit = PictureRefusal {
        refusal: stand_in_refusal,
    };

    let refused = staging
        .stage(
            store.session_id,
            &client_id(),
            None,
            file(&folder, "past.txt", "123456789"),
            Some(&limit),
        )
        .await
        .expect("the stage is no fault")
        .expect_err("a file past the limit is refused");
    assert!(matches!(
        refused,
        SessionAttachmentRefusalCause::ProviderRefused(provider)
            if provider.provider_message.as_str() == "text/plain of 9 bytes is too large"
    ));
    assert_eq!(
        store.count_rows("artifact_manifests"),
        0,
        "the refused file is not kept"
    );

    let staged = staging
        .stage(
            store.session_id,
            &client_id(),
            None,
            file(&folder, "at.txt", "12345678"),
            Some(&limit),
        )
        .await
        .expect("the stage is no fault")
        .expect("a file at the limit stages");
    assert_eq!(set_of(&staging, &store).await, [staged]);
}

#[tokio::test]
async fn unstaging_answers_the_set_left_and_keeps_the_artifact() {
    let store = ArtifactTestStore::open().await;
    let staging = staging_store(&store, Arc::clone(&store.admission));
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let mut staged = Vec::new();
    for name in ["a.txt", "b.txt"] {
        staged.push(
            staging
                .stage(
                    store.session_id,
                    &client_id(),
                    None,
                    file(&folder, name, name),
                    None,
                )
                .await
                .expect("the stage is no fault")
                .expect("a text file stages"),
        );
    }
    let never_staged = crate::id::mint_artifact_id();
    let unchanged = staging
        .unstage(store.session_id, &never_staged)
        .await
        .expect("an unstage of an id not staged is no fault");
    assert_eq!(unchanged, staged);

    let left = staging
        .unstage(store.session_id, &staged[0].artifact_id)
        .await
        .expect("the unstage is no fault");
    assert_eq!(left, staged[1..]);
    assert_eq!(
        store.count_rows("artifact_manifests"),
        2,
        "the unstaged artifact is kept"
    );
    assert_eq!(store.count_rows("artifact_payload_refs"), 2);
}

/// The staging store over the test store's pieces, admitting through `admission`.
fn staging_store(
    store: &ArtifactTestStore,
    admission: Arc<UploadAdmission>,
) -> StagedAttachmentStore {
    let ingest = Arc::new(ArtifactIngestService::new(
        Arc::clone(&store.appender),
        Arc::clone(&store.reads),
        store.pipeline(admission),
        Arc::new(WallClockTimer::new().expect("the test arms a wall clock")),
    ));
    StagedAttachmentStore::new(Arc::clone(&store.reads), Arc::clone(&store.writer), ingest)
}

/// The session's staged set as the store reads it.
async fn set_of(
    staging: &StagedAttachmentStore,
    store: &ArtifactTestStore,
) -> Vec<SessionAttachmentSummary> {
    staging
        .staged_set(store.session_id)
        .await
        .expect("the set reads")
}

/// Why staging `source` was refused.
async fn refused_cause(
    staging: &StagedAttachmentStore,
    store: &ArtifactTestStore,
    source: StagingSource,
) -> SessionAttachmentRefusalCause {
    staging
        .stage(store.session_id, &client_id(), None, source, None)
        .await
        .expect("the stage is no fault")
        .expect_err("the item is refused")
}

/// A file named `name` holding `contents` in `folder`, to stage by its path.
fn file(folder: &tempfile::TempDir, name: &str, contents: &str) -> StagingSource {
    let path: PathBuf = folder.path().join(name);
    std::fs::write(&path, contents).expect("the test writes its file");
    StagingSource::File {
        path,
        file_name: None,
    }
}

/// The folder at `path`, to stage by its path.
fn folder_source(path: &Path) -> StagingSource {
    StagingSource::File {
        file_name: None,
        path: path.to_owned(),
    }
}

/// A fresh client staging id.
fn client_id() -> ClientUuid {
    ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a client UUID")
}

/// A stand-in provider's refusal: a plain text file past [`STAND_IN_LIMIT_BYTES`], in words that
/// name the media type it was handed.
fn stand_in_refusal(media_type: &str, byte_length: u64) -> Option<String> {
    (media_type == "text/plain" && byte_length > STAND_IN_LIMIT_BYTES)
        .then(|| format!("{media_type} of {byte_length} bytes is too large"))
}
