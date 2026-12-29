use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::Timestamp;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::folders::RepoMountAttachRequest;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_platforms::real_path;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::writer::test_file::TestDatabase;

use super::{CaptureFolder, git_folder_argument};
use crate::git::process::test_repository::{git_in, make_test_repository};
use crate::git::process::{
    GitCall, GitRunner, read_git_common_folder, strip_line_end, test_git_runner,
};
use crate::git::turn_snapshot::capture::TURN_SNAPSHOT_SUBJECT;
use crate::git::turn_snapshot::capture_steps::SnapshotCheckout;
use crate::git::turn_snapshot::command_capture::before_images::BeforeImage;
use crate::git::turn_snapshot::command_capture::evidence::FileEvidence;
use crate::git::turn_snapshot::command_capture::{CommandCaptureService, TreeChange};
use crate::git::turn_snapshot::repack::CapturePacking;
use crate::git::turn_snapshot::service::test_support::{checkout_of, utf8};
use crate::git::turn_snapshot::source::{CheckoutIdentity, CheckoutSource};
use crate::git::worktree::schema::schema_parts;
use crate::repo::mount::service::RepoMountService;
use crate::repo::root_resolver::RepoRootResolver;
use crate::test_rows::{project_and_mount_rows, workspace_mount_id};

// A snapshot written through the steps into a capture folder adds nothing to the repository's own
// objects or refs, and a call in the repository reads it once the folder is attached. Fails when
// a write keeps the repository's object folder, the ref goes to the repository, or the read leaves
// the folder unattached.
#[tokio::test]
async fn a_capture_writes_into_its_folder_and_leaves_the_repository_as_it_was() {
    let git = test_git_runner();
    let root = tempfile::tempdir().expect("the temporary folder is made");
    let repository = make_test_repository(&git, root.path(), "repository").await;
    let repository = real_path(&repository).expect("the repository resolves");
    // The person's signing setting would sign the snapshot commit.
    git_in(&git, &repository, &["config", "commit.gpgSign", "false"]).await;
    tokio::fs::write(repository.join("notes.txt"), "a note\n")
        .await
        .expect("the untracked file is written");
    let git_common_folder = read_git_common_folder(&git, None, &repository, None)
        .await
        .expect("the repository's git folder is read");
    let capture_folder = CaptureFolder::open_or_create(
        &git,
        None,
        &CapturePacking::new(git.clone(), Arc::default()),
        &root.path().join("owner"),
        &git_common_folder,
        workspace_mount_id(),
    )
    .await
    .expect("the capture folder is made");
    let repository_objects = files_under(&git_common_folder.join("objects"));
    let checkout = SnapshotCheckout {
        git: &git,
        place: None,
        root: &repository,
        capture_folder: &capture_folder,
    };
    let scratch_index = root.path().join("scratch.index");
    let snapshot_ref = "refs/sidekicks/runs/test/epoch-0/turn-0";

    let base = checkout
        .resolve_base_commit()
        .await
        .expect("the base resolves")
        .expect("the repository has a commit");
    checkout
        .stage_listing(&scratch_index, b"notes.txt\0")
        .await
        .expect("the listing is staged");
    let tree = checkout
        .write_snapshot_tree(&scratch_index)
        .await
        .expect("the tree is written");
    let commit = checkout
        .commit_snapshot_tree(
            &tree,
            Some(&base),
            TURN_SNAPSHOT_SUBJECT,
            &[],
            None,
            &[],
            &FileEvidence::default(),
            Timestamp::from_second(1_800_000_000).expect("the instant is in range"),
        )
        .await
        .expect("the snapshot is committed");
    let written = checkout
        .write_create_only_ref(snapshot_ref, &commit, None)
        .await
        .expect("the ref is written");

    assert_eq!(written, None);
    assert_eq!(
        files_under(&git_common_folder.join("objects")),
        repository_objects
    );
    assert_eq!(
        git_in(&git, &repository, &["for-each-ref", "refs/sidekicks/"]).await,
        ""
    );
    assert_eq!(
        answer_in_git_folder(
            &git,
            capture_folder.folder(),
            &["rev-parse", snapshot_ref],
            &[]
        )
        .await
        .as_deref(),
        Some(commit.as_str())
    );
    let attached = capture_folder.read_environment();
    let commit_type = answer_in_git_folder(
        &git,
        &git_common_folder,
        &["cat-file", "-t", commit.as_str()],
        &attached,
    )
    .await;
    assert_eq!(commit_type.as_deref(), Some("commit"));
}

// Even ignored paths must round-trip byte for byte, without a .git entry in the project.
#[tokio::test]
async fn plain_folder_capture_and_undo() {
    let git = test_git_runner();
    let root = tempfile::tempdir().expect("the temporary folder is made");
    let folder = root.path().join("project");
    std::fs::create_dir(&folder).expect("the project folder is made");
    let folder = real_path(&folder).expect("the folder resolves");
    let file = folder.join("notes.txt");
    let original = b"before\r\n";
    std::fs::write(&file, original).expect("the file is written");
    std::fs::write(folder.join(".gitignore"), "*.txt\n").expect("the ignore rule is written");
    std::fs::write(folder.join(".gitattributes"), "*.txt text\n")
        .expect("the attribute is written");
    let entries = files_under(&folder);

    let database = TestDatabase::new(schema_parts());
    let mounts = RepoMountService::for_test(&database, RepoRootResolver::new(git.clone())).await;
    let id = workspace_mount_id().text();
    let [project, _] = project_and_mount_rows(id.as_str(), None);
    database
        .reader()
        .execute_batch(&project)
        .expect("the project is stored");
    let resolved = mounts
        .resolve_folder(&RepoMountAttachRequest {
            local_path: FilesystemPath::new(utf8(&folder).to_owned()).expect("the path fits"),
            place: None,
        })
        .await
        .expect("the plain folder resolves");
    let target = mounts
        .attach_target_of(&resolved)
        .await
        .expect("the folder is available");
    let mount = mounts
        .insert_attached_mount(
            &target,
            ProjectId::new(id.as_str()).expect("a UUID"),
            Vec::new(),
        )
        .await
        .expect("the folder attaches");
    assert_eq!(mount.vcs_type, VcsType::None);
    let owner = root.path().join("owner");
    let packing = Arc::new(CapturePacking::new(git.clone(), Arc::default()));
    let captures = CommandCaptureService::new(
        git,
        Arc::new(KeyedLock::new()),
        Arc::clone(&packing),
        Arc::default(),
    );
    let mut input = checkout_of(&folder, &owner);
    let identity = CheckoutIdentity::sample(packing.git(), None, &folder, &folder, None)
        .await
        .expect("the folder is observed");
    input.source = CheckoutSource::admitted(
        folder.clone(),
        folder.clone(),
        None,
        None,
        Box::new(identity),
    );
    input.lineage_id = mount.repo_mount_id;
    let before = captures
        .capture_before(None, &input)
        .await
        .expect("the initial capture succeeds");
    packing.pack(None, &before.objects).await;
    std::fs::write(&file, "changed\n").expect("the file changes");
    let after = captures
        .capture_after(
            None,
            &input,
            &before.tree,
            &before.evidence,
            before.shadow_paths(),
        )
        .await
        .expect("the change is captured");
    packing.pack(None, &after.capture.objects).await;
    let [
        TreeChange::Modified {
            path,
            before: prior,
            ..
        },
    ] = after.changes.as_slice()
    else {
        panic!("only notes.txt changed: {:?}", after.changes);
    };
    assert_eq!(path, Path::new("notes.txt"));
    let mut images = captures
        .read_before_images(None, &before.objects, vec![prior.object.clone()])
        .await
        .expect("the packed before-image is found");
    let batch = images
        .next_batch()
        .await
        .expect("the image reads")
        .expect("one group");
    let [(_, BeforeImage::Read(bytes))] = batch.as_slice() else {
        panic!("the original bytes are missing");
    };
    std::fs::write(folder.join(path), bytes).expect("the before-image is restored");
    assert_eq!(
        std::fs::read(file).expect("the restored file reads"),
        original
    );
    assert_eq!(files_under(&folder), entries);
    assert!(!folder.join(".git").exists());
}

// What `arguments` against the git folder `folder` printed, its line end dropped, run with
// `environment`; `None` when git refused.
async fn answer_in_git_folder(
    git: &GitRunner,
    folder: &Path,
    arguments: &[&str],
    environment: &[(&str, &std::ffi::OsStr)],
) -> Option<String> {
    let mut call = GitCall::read(
        [git_folder_argument(folder)]
            .into_iter()
            .chain(arguments.iter().map(OsString::from)),
    );
    for (name, value) in environment {
        call = call.with_environment(*name, *value);
    }
    let output = git.run(None, call).await.ok()?;
    Some(String::from_utf8(strip_line_end(output.stdout)).expect("git answers in UTF-8"))
}

// Every file under `folder`, relative to it, sorted.
fn files_under(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).expect("the folder lists") {
            let path = entry.expect("the entry reads").path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(
                    path.strip_prefix(folder)
                        .expect("the file is under the folder")
                        .to_path_buf(),
                );
            }
        }
    }
    files.sort();
    files
}
