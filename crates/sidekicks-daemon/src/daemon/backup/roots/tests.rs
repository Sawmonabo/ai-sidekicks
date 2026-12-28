use std::fs;
use std::io;
use std::path::{Component, Path};
use std::str::FromStr as _;
use std::sync::Arc;

use rstest::rstest;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::{HeldFolder, VolumeId, read_volume, real_path};
use sidekicks_session::checkpoints::store::shadows::{VolumeFolder, VolumeFolderId};
use sidekicks_session::checkpoints::volume_folders::{VolumeFolderState, restored_clone_folder};
use sidekicks_store::backup_mirror::{MirrorDirectory, MirrorRoot};
use sidekicks_store::data_folder::data_folder;

use super::{permits_restore, volume_clone_root, workflow_capture_roots};

const SESSION: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0e";

// Where a run takes a root's copy from.
#[derive(Clone, Copy, Debug)]
enum ExpectedSource {
    VolumeFolder,
    Place,
    KeptAsIs,
}

// Each row of the table of where a run copies a clone root from: the volume folder while it is
// there, the restored copy where the volume folder is not and a restored copy is, and nowhere
// otherwise or when the read failed. Killed by an absent volume's copy emptied, by a restored copy
// passed over, and by a present volume folder passed over.
#[rstest]
#[case::present_folder_and_restored(
    Some(VolumeFolderState::Mounted { is_present: true }),
    true,
    ExpectedSource::VolumeFolder,
)]
#[case::absent_volume_and_restored(Some(VolumeFolderState::Absent), true, ExpectedSource::Place)]
#[case::missing_folder(
    Some(VolumeFolderState::Mounted { is_present: false }),
    false,
    ExpectedSource::KeptAsIs,
)]
#[case::failed_read_and_restored(None, true, ExpectedSource::KeptAsIs)]
fn a_clone_root_is_copied_from_where_its_clones_are(
    #[case] state: Option<VolumeFolderState>,
    #[case] is_restored_present: bool,
    #[case] expected: ExpectedSource,
) {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = &scratch.path().join("home");
    let data_folder = data_folder(home);
    let session_id = SessionId::new(SESSION).expect("a session id");
    let volume = real_path(scratch.path())
        .expect("the scratch folder resolves")
        .join(SESSION);
    let volume_folder = volume_folder(
        &read_volume(volume.parent().expect("a parent"))
            .expect("volume")
            .id
            .to_string(),
        &volume,
    );
    let place = restored_clone_folder(
        &data_folder,
        &session_id,
        &volume_folder.volume_id,
        volume_folder.folder_id,
    );
    if is_restored_present {
        fs::create_dir_all(&place).expect("the restored folder");
    }
    let read = state
        .ok_or_else(|| io::Error::from(io::ErrorKind::PermissionDenied))
        .map(|state| {
            let held = (state == VolumeFolderState::Mounted { is_present: true }).then(|| {
                fs::create_dir(&volume).expect("the volume folder");
                HeldFolder::open(&volume).expect("held")
            });
            (state, held)
        });
    let root = volume_clone_root(home, &data_folder, &volume_folder, Arc::default(), read)
        .expect("the root is under the home folder");
    let listed = MirrorRoot::under_home(root.name().to_owned(), home, &place).expect("a root");
    let restored = || {
        MirrorDirectory::clones(
            &data_folder,
            &place,
            &HeldFolder::open(&place).expect("held"),
        )
        .expect("the selected restored folder")
    };
    let expected_root = match expected {
        ExpectedSource::VolumeFolder => listed.copied_from(
            MirrorDirectory::volume_clones(
                &volume,
                &volume_folder.volume_id,
                &HeldFolder::open(&volume).expect("held"),
            )
            .expect("the selected volume")
            .registered_clones(Arc::default(), Some((&data_folder, &place))),
        ),
        ExpectedSource::Place => {
            listed.selected(restored().registered_clones(Arc::default(), None))
        }
        ExpectedSource::KeptAsIs => listed.retaining_clones(Arc::default()),
    };
    assert_eq!(root, expected_root);
}

// A volume id holding spaces and separators, as Linux's and Windows' do, is spelled into neither
// the root's name nor its place, so the root is one plain name under the home folder that a
// restore reads back. Killed by the volume id spelled into the name or the place.
#[rstest]
#[case::linux("/dev/sdb1 / ext4")]
#[case::windows(r"\\?\Volume{0a1b2c3d-0000-0000-0000-000000000000}\")]
fn a_clone_root_is_one_plain_name_under_the_home_folder(#[case] volume_id: &str) {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = &scratch.path().join("home");
    let data_folder = data_folder(home);
    let session_id = SessionId::new(SESSION).expect("a session id");
    let volume_folder = volume_folder(volume_id, &scratch.path().join(SESSION));
    let restored = restored_clone_folder(
        &data_folder,
        &session_id,
        &volume_folder.volume_id,
        volume_folder.folder_id,
    );
    fs::create_dir_all(&restored).expect("the restored folder");
    let root = volume_clone_root(
        home,
        &data_folder,
        &volume_folder,
        Arc::default(),
        Ok((VolumeFolderState::Absent, None)),
    )
    .expect("the root is under the home folder");

    assert!(
        root.name()
            .starts_with(&format!("restored-clones-{SESSION}-"))
    );
    assert!(!root.name().contains(['/', '\\', ' ']));
    assert!(matches!(
        Path::new(root.name())
            .components()
            .collect::<Vec<_>>()
            .as_slice(),
        [Component::Normal(_)]
    ));
    let place = root.place(home);
    assert_eq!(
        place,
        restored_clone_folder(
            &data_folder,
            &session_id,
            &volume_folder.volume_id,
            volume_folder.folder_id
        )
    );
    assert!(place.starts_with(data_folder));
    let listed = serde_json::to_value(&root).expect("the root serializes");
    let read_back: MirrorRoot = serde_json::from_value(listed).expect("a restore reads the root");
    assert_eq!(read_back.place(home), place);
    assert!(permits_restore(home, &read_back));
    let outside = MirrorRoot::under_home(root.name().to_owned(), home, &home.join("projects"))
        .expect("a relative path inside the home");
    assert!(!permits_restore(home, &outside));
}

// A data folder holding a run with a capture folder, a run with only a working file, and a
// version's package gives one root, over the first run's captures folder alone. Killed by the
// workflow roots left out (no root), by a root over the run's folder or the workflows' folder (its
// place), and by a run with no captures folder given a root (two roots).
#[test]
fn the_roots_hold_each_workflow_runs_capture_folder_and_nothing_else_of_it() {
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let home = scratch.path();
    let data_folder = data_folder(home);
    let definition = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0e";
    let run = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0f";
    let workflow = data_folder.join("workflows").join(definition);
    let run_folder = workflow.join("runs").join(run);
    let capture_folder = run_folder.join("captures").join("a".repeat(64));
    fs::create_dir_all(&capture_folder).expect("the capture folder is made");
    fs::write(capture_folder.join("HEAD"), "ref: refs/heads/main\n").expect("written");
    let other = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d10";
    let working = workflow.join("runs").join(other);
    fs::create_dir_all(&working).expect("the second run's folder is made");
    fs::write(working.join("notes.md"), "working\n").expect("written");
    let step = workflow.join("versions/v/steps/s");
    fs::create_dir_all(&step).expect("the step's folder is made");
    fs::write(step.join("package.json"), "{}\n").expect("written");

    let runs = [run, other].map(|id| {
        (
            WorkflowDefinitionId::new(definition).expect("the workflow id"),
            WorkflowRunId::new(id).expect("the run id"),
        )
    });
    let roots = workflow_capture_roots(home, &data_folder, &runs).expect("the roots are listed");

    let expected = MirrorRoot::under_home(
        format!("workflow-captures-{definition}-{run}"),
        home,
        &run_folder.join("captures"),
    )
    .expect("a root");
    assert_eq!(roots, [expected]);
    assert!(permits_restore(home, &roots[0]));
    let too_wide = MirrorRoot::under_home(roots[0].name().to_owned(), home, &run_folder)
        .expect("a relative path inside the home");
    assert!(!permits_restore(home, &too_wide));
}

fn volume_folder(volume_id: &str, path: &Path) -> VolumeFolder {
    VolumeFolder {
        folder_id: VolumeFolderId::mint(),
        session_id: SessionId::new(SESSION).expect("a session id"),
        place: None,
        volume_id: VolumeId::from_str(volume_id).expect("a volume id"),
        folder: FilesystemPath::new(path.to_str().expect("text").to_owned()).expect("a folder"),
    }
}
