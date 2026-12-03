use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use rstest::rstest;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    EntryIdentity, FILE_CHANGE_TIME_CAN_BE_COARSE, FileFacts, VolumeId, file_facts,
};
use sidekicks_std::file::time_precision::COARSEST_TIME_PRECISION;

use super::{ShadowComparison, ShadowPlaces, compare_shadow};
use crate::checkpoints::schema::NotKeptReason;
use crate::checkpoints::store::shadows::{Shadow, ShadowContent, ShadowId, VolumeFolder};

const SESSION: &str = "01900000-0000-7000-8000-000000000001";
fn session_id() -> SessionId {
    SessionId::new(SESSION).expect("a session id")
}

fn volume_id() -> VolumeId {
    "volume-one".parse().expect("a volume id")
}

fn recorded(path: impl AsRef<Path>) -> FilesystemPath {
    FilesystemPath::new(path.as_ref().to_string_lossy().into_owned()).expect("a test path")
}

/// The capture's clock in the compare cases, in nanoseconds since the epoch.
const TAKEN_AT_NANOSECONDS: i128 = 1_700_000_000_000_000_000;

/// The facts every compare case starts from: times ten seconds before the capture.
fn settled(facts: FileFacts) -> FileFacts {
    FileFacts {
        modified: TAKEN_AT_NANOSECONDS - 10_000_000_000,
        changed: TAKEN_AT_NANOSECONDS - 10_000_000_000,
        ..facts
    }
}

/// Half a second before the capture: within the one-second precision the cases take.
const RACY: i128 = TAKEN_AT_NANOSECONDS - 500_000_000;

// Kills a fact dropped from the compare, the racy rule removed for either time, a shadow with no
// facts read as unchanged and a gone file read as unchanged.
#[rstest]
#[case::unchanged(Some, |facts, _| Some(facts), ShadowComparison::Unchanged)]
#[case::size(
    Some,
    |facts: FileFacts, _| Some(FileFacts { size: facts.size + 1, ..facts }),
    ShadowComparison::Changed
)]
#[case::modified(
    Some,
    |facts: FileFacts, _| Some(FileFacts { modified: facts.modified + 1, ..facts }),
    ShadowComparison::Changed
)]
#[case::changed(
    Some,
    |facts: FileFacts, _| Some(FileFacts { changed: facts.changed + 1, ..facts }),
    ShadowComparison::Changed
)]
#[case::identity(
    Some,
    |facts, other| Some(FileFacts { identity: other, ..facts }),
    ShadowComparison::Changed
)]
#[case::link_count(
    Some,
    |facts: FileFacts, _| Some(FileFacts { link_count: facts.link_count + 1, ..facts }),
    ShadowComparison::Changed
)]
#[case::no_facts_kept(|_| None, |facts, _| Some(facts), ShadowComparison::Changed)]
#[case::gone(Some, |_, _| None, ShadowComparison::Changed)]
#[case::racy_by_modified(
    |facts| Some(FileFacts { modified: RACY, ..facts }),
    |facts, _| Some(FileFacts { modified: RACY, ..facts }),
    ShadowComparison::Changed
)]
#[case::racy_by_changed(
    |facts| Some(FileFacts { changed: RACY, ..facts }),
    |facts, _| Some(FileFacts { changed: RACY, ..facts }),
    ShadowComparison::Changed
)]
fn a_shadow_is_unchanged_only_when_every_fact_holds_and_none_is_racy(
    #[case] then: fn(FileFacts) -> Option<FileFacts>,
    #[case] now: fn(FileFacts, EntryIdentity) -> Option<FileFacts>,
    #[case] expected: ShadowComparison,
) {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let (first, second) = (scratch.path().join("first"), scratch.path().join("second"));
    fs::write(&first, b"first").expect("the first file is written");
    fs::write(&second, b"second").expect("the second file is written");
    let facts = settled(file_facts(&first).expect("the first file's facts read"));
    let other = file_facts(&second)
        .expect("the second file's facts read")
        .identity;
    let shadow = Shadow {
        shadow_id: ShadowId::mint(),
        session_id: session_id(),
        path: recorded(&first),
        content: ShadowContent::NotKept {
            reason: NotKeptReason::TooLarge,
        },
        facts: then(facts),
        taken_at: jiff::Timestamp::from_nanosecond(TAKEN_AT_NANOSECONDS).expect("an instant"),
        time_precision: Duration::from_secs(1),
    };

    assert_eq!(compare_shadow(&shadow, now(facts, other)), expected);
}

#[test]
fn coarse_inode_times_cannot_hide_a_write_during_capture_or_invalidate_an_older_shadow() {
    if !FILE_CHANGE_TIME_CAN_BE_COARSE {
        return;
    }
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let path = scratch.path().join("large");
    fs::write(&path, b"before").expect("the original bytes are written");
    let before = file_facts(&path).expect("the original facts read");
    let taken_at = jiff::Timestamp::from_nanosecond(TAKEN_AT_NANOSECONDS).expect("an instant");
    let same_tick = |facts| FileFacts {
        modified: RACY,
        changed: RACY,
        ..facts
    };
    let mut shadow = Shadow {
        shadow_id: ShadowId::mint(),
        session_id: session_id(),
        path: recorded(&path),
        content: ShadowContent::Cloned {
            clone_path: recorded(scratch.path().join("clone")),
            volume_id: None,
        },
        facts: Some(same_tick(before)),
        taken_at,
        time_precision: Duration::from_nanos(1),
    };

    fs::write(&path, b"latest").expect("different bytes of the same size are written");
    let after = same_tick(file_facts(&path).expect("the current facts read"));
    assert_eq!(
        shadow.facts,
        Some(after),
        "the modeled inode times collided"
    );
    assert_eq!(
        compare_shadow(&shadow, Some(after)),
        ShadowComparison::Changed
    );

    let stable = settled(after);
    shadow.facts = Some(stable);
    assert_eq!(
        compare_shadow(&shadow, Some(stable)),
        ShadowComparison::Unchanged
    );
}

// The capture's clock a few seconds ahead, past every time the test's writes set, so a file not
// touched since reads as settled even at the coarsest precision.
fn capture_clock() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5)
}

// Kills a removal that takes whatever path a shadow row holds, and one that knows only the capture
// folder: a clone path outside the session's capture folder and its volume folders is refused and
// its file left, and one inside the capture folder or a volume folder is removed.
#[test]
fn a_clone_is_removed_only_from_the_session_s_own_folders() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let volume_folder = scratch.path().join("volume").join(SESSION);
    fs::create_dir_all(&volume_folder).expect("the session's volume folder is made");
    let places = ShadowPlaces::open(
        &scratch.path().join("owner"),
        session_id(),
        vec![VolumeFolder {
            volume_id: volume_id(),
            folder: recorded(&volume_folder),
        }],
    )
    .expect("the capture folder is made");
    let shadow_at = |clone: &Path| Shadow {
        shadow_id: ShadowId::mint(),
        session_id: session_id(),
        path: recorded("/repo/big"),
        content: ShadowContent::Cloned {
            clone_path: recorded(clone),
            volume_id: None,
        },
        facts: None,
        taken_at: capture_clock(),
        time_precision: COARSEST_TIME_PRECISION,
    };
    let outside = scratch.path().join("big");
    fs::write(&outside, b"the person's file").expect("the file is written");
    let inside = places.capture_folder.join("clone");
    fs::write(&inside, b"a clone").expect("the clone is written");
    let on_volume = volume_folder.join("clone");
    fs::write(&on_volume, b"a clone").expect("the clone on the volume is written");

    let refused = places.remove_shadow_clone(&shadow_at(&outside));
    places
        .remove_shadow_clone(&shadow_at(&inside))
        .expect("a clone in the capture folder is removed");
    places
        .remove_shadow_clone(&shadow_at(&on_volume))
        .expect("a clone in the session's volume folder is removed");

    assert_eq!(
        refused.map_err(|error| error.kind()),
        Err(ErrorKind::InvalidInput)
    );
    assert!(
        outside.exists(),
        "a file outside the session's folders was removed"
    );
    assert!(!inside.exists(), "the clone stayed");
    assert!(!on_volume.exists(), "the clone on the volume stayed");
}
