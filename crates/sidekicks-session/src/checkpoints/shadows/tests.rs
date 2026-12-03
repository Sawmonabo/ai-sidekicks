use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rstest::rstest;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::{
    CloneRefusal, EntryIdentity, FileFacts, RegularFileOpen, Volume, VolumeId, file_facts,
    read_volume,
};
use sidekicks_std::file::clone_open_file::CloneOpenFileError;
use sidekicks_std::file::time_precision::COARSEST_TIME_PRECISION;

use super::{ShadowComparison, ShadowFiles, ShadowPlaces, ShadowTaken, compare_shadow};
use crate::checkpoints::schema::NotKeptReason;
use crate::checkpoints::store::shadows::{Shadow, ShadowContent, ShadowId, VolumeFolder};

const SESSION: &str = "01900000-0000-7000-8000-000000000001";
const CHECKOUT: &str = "/v/a/repo";
const VOLUME_TOP: &str = "/v";
const USER_FOLDER: &str = "/v/.ai-sidekicks-501";
fn session_id() -> SessionId {
    SessionId::new(SESSION).expect("a session id")
}

fn volume_id() -> VolumeId {
    "volume-one".parse().expect("a volume id")
}

fn recorded(path: impl AsRef<Path>) -> FilesystemPath {
    FilesystemPath::new(path.as_ref().to_string_lossy().into_owned()).expect("a test path")
}

/// What the open answers.
#[derive(Clone, Copy)]
enum Open {
    File,
    Gone,
    Link,
    SpecialFile,
    Fails,
}

/// What one clone answers.
#[derive(Clone, Copy)]
enum CloneAnswer {
    Made,
    Refused(CloneRefusal),
    Fails,
}

/// What each of the placement's reads answers.
struct Answers {
    open: Open,
    is_facts_read: bool,
    clones: &'static [CloneAnswer],
    volume: Result<(), ErrorKind>,
    known: &'static [&'static str],
    user_folder: Result<Option<&'static str>, ErrorKind>,
    is_session_folder_made: bool,
}

/// The facts a shadow is expected to hold.
#[derive(Clone, Copy)]
enum Facts {
    Unread,
    OfOpenFile,
    AtPath,
}

/// Where a shadow is expected to keep its clone.
#[derive(Clone, Copy)]
enum Content {
    NotKept(NotKeptReason),
    InCaptureFolder,
    In(&'static str),
}

/// The placement a case expects.
enum Kept {
    Gone,
    Shadow {
        content: Content,
        facts: Facts,
        volume_folder: Option<&'static str>,
    },
}

// Answers each read as its case says and records what was asked.
struct ScriptedFiles {
    answers: Answers,
    file: PathBuf,
    facts: FileFacts,
    clone_answers: std::slice::Iter<'static, CloneAnswer>,
    clones: Vec<PathBuf>,
    walks: Vec<PathBuf>,
    made: Vec<PathBuf>,
}

// The facts a read by path gives, told apart from the open file's.
fn facts_by_path(facts: FileFacts) -> FileFacts {
    FileFacts {
        size: facts.size + 1,
        ..facts
    }
}

impl ShadowFiles for ScriptedFiles {
    fn open(&mut self, _checkout: &Path, _relative: &Path) -> io::Result<RegularFileOpen> {
        match self.answers.open {
            Open::File => Ok(RegularFileOpen::Opened(
                File::open(&self.file).expect("the test file opens"),
            )),
            Open::Gone => Ok(RegularFileOpen::Gone),
            Open::Link => Ok(RegularFileOpen::Link),
            Open::SpecialFile => Ok(RegularFileOpen::SpecialFile),
            Open::Fails => Err(io::Error::from(ErrorKind::PermissionDenied)),
        }
    }

    fn facts_of(&mut self, _file: &File) -> io::Result<FileFacts> {
        if self.answers.is_facts_read {
            Ok(self.facts)
        } else {
            Err(io::Error::from(ErrorKind::PermissionDenied))
        }
    }

    fn facts_at(&mut self, _path: &Path) -> io::Result<FileFacts> {
        Ok(facts_by_path(self.facts))
    }

    fn clone_file(&mut self, _file: &File, destination: &Path) -> Result<(), CloneOpenFileError> {
        self.clones.push(
            destination
                .parent()
                .expect("a clone sits in a folder")
                .to_path_buf(),
        );
        match self
            .clone_answers
            .next()
            .expect("the case answers each clone")
        {
            CloneAnswer::Made => Ok(()),
            CloneAnswer::Refused(refusal) => Err(CloneOpenFileError::Refused(*refusal)),
            CloneAnswer::Fails => Err(CloneOpenFileError::Failed(io::Error::from(
                ErrorKind::StorageFull,
            ))),
        }
    }

    fn read_volume(&mut self, _path: &Path) -> io::Result<Volume> {
        self.answers
            .volume
            .map(|()| Volume {
                top: PathBuf::from(VOLUME_TOP),
                id: volume_id(),
            })
            .map_err(io::Error::from)
    }

    fn create_volume_folder(
        &mut self,
        _volume: &Volume,
        checkout: &Path,
    ) -> io::Result<Option<PathBuf>> {
        self.walks.push(checkout.to_path_buf());
        self.answers
            .user_folder
            .map(|folder| folder.map(PathBuf::from))
            .map_err(io::Error::from)
    }

    fn create_session_folder(&mut self, folder: &Path) -> io::Result<()> {
        self.made.push(folder.to_path_buf());
        if self.answers.is_session_folder_made {
            Ok(())
        } else {
            Err(io::Error::from(ErrorKind::StorageFull))
        }
    }
}

// The answers of a file that opens and reads, and a volume that reads, with no known folder.
const fn reads(clones: &'static [CloneAnswer]) -> Answers {
    Answers {
        open: Open::File,
        is_facts_read: true,
        clones,
        volume: Ok(()),
        known: &[],
        user_folder: Ok(Some(USER_FOLDER)),
        is_session_folder_made: true,
    }
}

const fn not_kept(reason: NotKeptReason, facts: Facts) -> Kept {
    Kept::Shadow {
        content: Content::NotKept(reason),
        facts,
        volume_folder: None,
    }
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

// The sorted names in `folder`.
fn listing(folder: &Path) -> Vec<OsString> {
    let mut names: Vec<OsString> = fs::read_dir(folder)
        .expect("the folder lists")
        .map(|entry| entry.expect("an entry reads").file_name())
        .collect();
    names.sort();
    names
}

// The capture's clock a few seconds ahead, past every time the test's writes set, so a file not
// touched since reads as settled even at the coarsest precision.
fn capture_clock() -> jiff::Timestamp {
    jiff::Timestamp::now() + jiff::SignedDuration::from_secs(5)
}

// Takes the shadow of `relative` under `checkout` and answers it with the folder it made.
fn take(
    places: &mut ShadowPlaces,
    checkout: &Path,
    relative: &str,
) -> (Shadow, Option<VolumeFolder>) {
    match places.take_shadow(
        checkout,
        Path::new(relative),
        recorded(checkout.join(relative)),
        capture_clock(),
    ) {
        ShadowTaken::Taken {
            shadow,
            volume_folder,
        } => (shadow, volume_folder),
        ShadowTaken::Gone => panic!("the file is there"),
    }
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
