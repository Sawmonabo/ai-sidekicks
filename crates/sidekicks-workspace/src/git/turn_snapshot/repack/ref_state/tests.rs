use std::time::{Duration, SystemTime};

use rstest::rstest;

use super::read_ref_state;
use crate::git::process::test_repository::{commit_empty, git_in, git_in_unless_refused};
use crate::git::process::{read_git_common_folder, test_git_runner};
use crate::git::turn_snapshot::repack::CaptureFolderPass;
use crate::git::turn_snapshot::repack::object_folders::read_object_folder_state;

// A read well after the last ref write, outside the window in which a later write could keep the
// facts it read.
const SETTLED_READ_DELAY: Duration = Duration::from_secs(3);

#[rstest]
#[tokio::test]
async fn a_pass_reads_unchanged_only_when_no_ref_of_any_worktree_moved(
    #[values("files", "reftable")] ref_format: &str,
) {
    let git = test_git_runner();
    let root = tempfile::tempdir().expect("the temporary folder is made");
    let format = format!("--ref-format={ref_format}");
    // A git without this ref format refuses it by name, so no such repository exists under it.
    if let Err(refusal) = git_in_unless_refused(
        &git,
        root.path(),
        &[
            "init",
            "--quiet",
            &format,
            "--initial-branch=main",
            "repository",
        ],
        ref_format,
    )
    .await
    {
        eprintln!("this git keeps no refs as {ref_format} · {refusal}");
        return;
    }
    let repository = root.path().join("repository");
    git_in(&git, &repository, &["config", "user.name", "Test"]).await;
    git_in(
        &git,
        &repository,
        &["config", "user.email", "test@example.invalid"],
    )
    .await;
    commit_empty(&git, &repository, "first").await;
    commit_empty(&git, &repository, "second").await;
    git_in(&git, &repository, &["branch", "other"]).await;
    let linked = root.path().join("linked");
    let linked_text = linked
        .to_str()
        .expect("the temporary folder's path is UTF-8");
    git_in(
        &git,
        &repository,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            linked_text,
            "HEAD",
        ],
    )
    .await;
    let common = read_git_common_folder(&git, None, &repository, None)
        .await
        .expect("the repository's git folder is read");
    let pass_at = |read_at| CaptureFolderPass {
        ref_state: read_ref_state(&common).expect("the refs' facts are read"),
        roots: None,
        object_folders: read_object_folder_state(&common.join("objects"))
            .expect("the object folders' facts are read"),
        counted_packs: None,
        last_mark: None,
        read_at,
    };
    let settled_pass = || pass_at(SystemTime::now() + SETTLED_READ_DELAY);
    let ref_state = || read_ref_state(&common).expect("the refs' facts are read");

    assert!(settled_pass().is_unchanged_by(&ref_state()));
    assert!(!pass_at(SystemTime::now()).is_unchanged_by(&ref_state()));

    let pass = settled_pass();
    git_in(&git, &repository, &["branch", "--quiet", "-D", "other"]).await;
    assert!(!pass.is_unchanged_by(&ref_state()));

    git_in(&git, &repository, &["branch", "other"]).await;
    git_in(&git, &repository, &["pack-refs", "--all"]).await;
    let pass = settled_pass();
    git_in(&git, &repository, &["branch", "--quiet", "-D", "other"]).await;
    assert!(!pass.is_unchanged_by(&ref_state()));

    let pass = settled_pass();
    git_in(
        &git,
        &linked,
        &["checkout", "--quiet", "--detach", "HEAD~1"],
    )
    .await;
    assert!(!pass.is_unchanged_by(&ref_state()));

    let pass = settled_pass();
    git_in(&git, &linked, &["update-ref", "refs/bisect/bad", "HEAD"]).await;
    assert!(!pass.is_unchanged_by(&ref_state()));

    let pass = settled_pass();
    git_in(&git, &repository, &["worktree", "remove", linked_text]).await;
    assert!(!pass.is_unchanged_by(&ref_state()));
}
