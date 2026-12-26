use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    FILE_CHANGE_TIMES_MAY_MISS_WRITES, FileFacts, create_missing_private_folders, file_facts,
    read_volume, real_path, volume_user_folder_name,
};
use sidekicks_std::file::time_precision::COARSEST_TIME_PRECISION;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::session_storage_folder;

use super::{
    CaptureRoot, ShadowComparison, ShadowFiles, ShadowPlaces, compare_shadow,
    compare_shadow_prefix, large_folder,
};
use crate::checkpoints::schema::NotKeptReason;
use crate::checkpoints::store::shadows::{
    Shadow, ShadowContent, ShadowId, VolumeFolder, VolumeFolderId,
};

const SESSION: &str = "01900000-0000-7000-8000-000000000001";
/// The capture's clock in the compare cases, in nanoseconds since the epoch.
const TAKEN_AT_NANOSECONDS: i128 = 1_700_000_000_000_000_000;

/// Half a second before the capture: within the one-second precision the cases take.
const RACY: i128 = TAKEN_AT_NANOSECONDS - 500_000_000;
const RACY_COMPARISON: ShadowComparison = if FILE_CHANGE_TIMES_MAY_MISS_WRITES {
    ShadowComparison::Unverified
} else {
    ShadowComparison::Changed
};

#[test]
fn a_shadow_is_unchanged_only_when_every_fact_holds_and_none_is_racy() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let (first, second) = (scratch.path().join("first"), scratch.path().join("second"));
    fs::write(&first, b"first").expect("the first file is written");
    fs::write(&second, b"second").expect("the second file is written");
    let facts = settled(file_facts(&first).expect("the first file's facts read"));
    let other = file_facts(&second)
        .expect("the second file's facts read")
        .identity;
    let mut shadow = Shadow {
        shadow_id: ShadowId::mint(),
        session_id: session_id(),
        path: recorded(&first),
        content: ShadowContent::NotKept {
            reason: NotKeptReason::TooLarge,
        },
        facts: Some(facts),
        taken_at: jiff::Timestamp::from_nanosecond(TAKEN_AT_NANOSECONDS).expect("an instant"),
        time_precision: Duration::from_secs(1),
    };

    assert_eq!(
        compare_shadow(&shadow, Some(facts)),
        ShadowComparison::Unchanged
    );
    for (changed_fact, now) in [
        (
            "size",
            FileFacts {
                size: facts.size + 1,
                ..facts
            },
        ),
        (
            "modified",
            FileFacts {
                modified: facts.modified + 1,
                ..facts
            },
        ),
        (
            "changed",
            FileFacts {
                changed: facts.changed + 1,
                ..facts
            },
        ),
        (
            "identity",
            FileFacts {
                identity: other,
                ..facts
            },
        ),
        (
            "link count",
            FileFacts {
                link_count: facts.link_count + 1,
                ..facts
            },
        ),
    ] {
        assert_eq!(
            compare_shadow(&shadow, Some(now)),
            ShadowComparison::Changed,
            "{changed_fact}"
        );
    }
    assert_eq!(compare_shadow(&shadow, None), ShadowComparison::Changed);
    shadow.facts = None;
    assert_eq!(
        compare_shadow(&shadow, Some(facts)),
        ShadowComparison::Changed
    );

    for racy in [
        FileFacts {
            modified: RACY,
            ..facts
        },
        FileFacts {
            changed: RACY,
            ..facts
        },
    ] {
        shadow.facts = Some(racy);
        assert_eq!(
            compare_shadow(&shadow, Some(racy)),
            RACY_COMPARISON,
            "{racy:?}"
        );
    }
}

#[test]
fn a_coarse_timestamp_collision_requires_byte_evidence_before_saving_a_version() {
    if !FILE_CHANGE_TIMES_MAY_MISS_WRITES {
        return;
    }
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let path = scratch.path().join("large");
    let files = ShadowFiles {
        data: &CaptureRoot::Native(RemovalRoot::open(scratch.path()).expect("the root is held")),
        session: session_id(),
        volumes: &[],
    };
    let shadow_id = ShadowId::mint();
    let folder = large_folder(&session_storage_folder(files.data.path(), &files.session));
    create_missing_private_folders(&folder).expect("the capture folder is made");
    let clone = folder.join(shadow_id.text().as_str());
    fs::write(&clone, b"before").expect("the capture keeps the original bytes");
    fs::write(&path, b"before").expect("the original bytes are written");
    let before = file_facts(&path).expect("the original facts read");
    fs::write(&path, b"latest").expect("different bytes of the same size are written");
    let after = file_facts(&path).expect("the current facts read");
    // Model a filesystem whose second write lies in the same inode timestamp tick.
    let before = FileFacts {
        modified: after.modified,
        changed: after.changed,
        ..before
    };
    assert_eq!(before, after, "the modeled inode times collided");
    let taken_at = jiff::Timestamp::from_nanosecond(after.changed + 500_000_000)
        .expect("an instant near the file's write");
    let shadow = Shadow {
        shadow_id,
        session_id: session_id(),
        path: recorded(&path),
        content: ShadowContent::Cloned {
            clone_path: recorded(&clone),
            volume_id: None,
        },
        facts: Some(before),
        taken_at,
        time_precision: Duration::from_nanos(1),
    };

    assert_eq!(
        compare_shadow(&shadow, Some(after)),
        ShadowComparison::Unverified
    );
    let mut remaining = 16;
    assert_eq!(
        compare_shadow_prefix(&shadow, &files, scratch.path(), &mut remaining)
            .expect("the bytes read"),
        ShadowComparison::Changed,
    );
    assert_eq!(remaining, 4, "both sides spend the window's read budget");
    let mut empty_budget = 0;
    assert_eq!(
        compare_shadow_prefix(&shadow, &files, scratch.path(), &mut empty_budget)
            .expect("no bytes are read"),
        ShadowComparison::Unverified,
    );
}

// Kills a removal that takes whatever path a shadow row holds, and one that knows only the capture
// folder: a clone path outside the session's capture folder and its volume folders is refused and
// its file left, and one inside the capture folder or a volume folder is removed.
#[test]
fn a_clone_is_removed_only_from_the_session_s_own_folders() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let volume_folder = real_path(scratch.path())
        .expect("the scratch path resolves")
        .join(volume_user_folder_name().expect("the user's folder name reads"))
        .join(SESSION);
    create_missing_private_folders(&volume_folder).expect("the session's volume folder is made");
    let volume_id = read_volume(&volume_folder).expect("the volume reads").id;
    let places = ShadowPlaces::open(
        RemovalRoot::open(scratch.path()).expect("the root is held"),
        session_id(),
        vec![VolumeFolder {
            folder_id: VolumeFolderId::mint(),
            session_id: session_id(),
            place: None,
            volume_id: volume_id.clone(),
            folder: recorded(&volume_folder),
        }],
    )
    .expect("the capture folder is made");
    let shadow_at = |clone: &Path, shadow_id| Shadow {
        shadow_id,
        session_id: session_id(),
        path: recorded("/repo/big"),
        content: ShadowContent::Cloned {
            clone_path: recorded(clone),
            volume_id: clone.starts_with(&volume_folder).then(|| volume_id.clone()),
        },
        facts: None,
        taken_at: capture_clock(),
        time_precision: COARSEST_TIME_PRECISION,
    };
    let [outside_id, inside_id, volume_shadow_id] = std::array::from_fn(|_| ShadowId::mint());
    let outside = scratch.path().join(outside_id.text().as_str());
    fs::write(&outside, b"the person's file").expect("the file is written");
    let inside = places.capture_folder.join(inside_id.text().as_str());
    fs::write(&inside, b"a clone").expect("the clone is written");
    let on_volume = volume_folder.join(volume_shadow_id.text().as_str());
    fs::write(&on_volume, b"a clone").expect("the clone on the volume is written");

    let refused = places.remove_shadow_clone(&shadow_at(&outside, outside_id));
    places
        .remove_shadow_clone(&shadow_at(&inside, inside_id))
        .expect("a clone in the capture folder is removed");
    places
        .remove_shadow_clone(&shadow_at(&on_volume, volume_shadow_id))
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

// The capture's clock a few seconds ahead, past every time the test's writes set, so a file not
// touched since reads as settled even at the coarsest precision.
fn capture_clock() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5)
}

/// The facts every compare case starts from: times ten seconds before the capture.
fn settled(facts: FileFacts) -> FileFacts {
    FileFacts {
        modified: TAKEN_AT_NANOSECONDS - 10_000_000_000,
        changed: TAKEN_AT_NANOSECONDS - 10_000_000_000,
        ..facts
    }
}

fn session_id() -> SessionId {
    SessionId::new(SESSION).expect("a session id")
}

fn recorded(path: impl AsRef<Path>) -> FilesystemPath {
    FilesystemPath::new(path.as_ref().to_string_lossy().into_owned()).expect("a test path")
}
