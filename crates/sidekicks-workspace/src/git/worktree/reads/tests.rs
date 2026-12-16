use std::path::{Path, PathBuf};

use rstest::rstest;
use sidekicks_contracts::repo::folders::RepoMountRootResolutionReason;
use sidekicks_platforms::{Spawner, real_path};
use sidekicks_std::file::atomic_write::write_file_atomically;

use super::{read_listed_worktrees, unquote_git_text};
use crate::git::process::test_repository::{git_in, make_test_repository};
use crate::git::process::{GitCall, GitError, GitLimits, GitRunner, test_git_runner};
use crate::repo::errors::RepoRefusal;
use crate::repo::root_resolver::RepoRootResolver;

#[rstest]
// Fails when an octal escape is read as a character rather than one byte of a UTF-8 name.
#[case::utf8_and_a_newline(
    br#""caf\303\251\nname""#.as_slice(),
    Some("café\nname".as_bytes())
)]
// Fails when an escape git never writes is read as some byte instead of refused.
#[case::an_unknown_escape(br#""a\qb""#.as_slice(), None)]
fn unquote_git_text_reads_what_git_quoted(#[case] value: &[u8], #[case] expected: Option<&[u8]>) {
    assert_eq!(unquote_git_text(value).as_deref(), expected);
}

// Fails when a linked tree's path holding a space or a newline is split or cut, or when a path
// read from NUL-ended records is not marked exact.
#[tokio::test]
async fn listed_worktrees_keep_a_path_holding_a_space_or_a_newline() {
    let git = test_git_runner();
    let (_temporary, root, repository) = repository_with_a_commit(&git).await;
    let mut linked = vec![root.join("with space")];
    // Only a system whose names may hold a newline makes this folder; git then adds a tree there.
    let newline_folder = root.join("with\nnewline");
    if std::fs::create_dir(&newline_folder).is_ok() {
        std::fs::remove_dir(&newline_folder).expect("the probe folder is removed");
        linked.push(newline_folder);
    }
    for folder in &linked {
        let folder = folder.to_str().expect("the test's folders are UTF-8");
        let add = ["worktree", "add", "--quiet", "--detach", folder];
        git_in(&git, &repository, &add).await;
    }

    let listed = read_listed_worktrees(&git, None, &repository, None)
        .await
        .expect("the list reads");

    assert_eq!(listed.len(), linked.len() + 1);
    assert_eq!(listed[0].path, repository);
    assert!(listed[0].is_main_checkout);
    // git lists linked trees in the order their records' folder reads, which no system fixes.
    let mut linked_paths: Vec<&Path> = listed[1..]
        .iter()
        .map(|worktree| worktree.path.as_path())
        .collect();
    linked_paths.sort();
    let mut expected: Vec<&Path> = linked.iter().map(PathBuf::as_path).collect();
    expected.sort();
    assert_eq!(linked_paths, expected);
    assert!(listed.iter().all(|worktree| worktree.is_path_exact));
    assert!(
        listed[1..]
            .iter()
            .all(|worktree| !worktree.is_main_checkout)
    );
}

// Fails when a git that refuses `-z` is not read again by lines, or when a record that read may
// have split at a newline in its path is taken as a gone tree instead of refused.
#[tokio::test]
async fn a_worktree_list_without_nul_records_is_read_by_lines_and_a_split_path_refused() {
    let temporary = tempfile::tempdir().expect("the temporary folder is made");
    let root = real_path(temporary.path()).expect("the temporary folder resolves");
    let main = root.join("main");
    std::fs::create_dir(&main).expect("the main checkout's folder is made");
    let programs = root.join("programs");
    std::fs::create_dir(&programs).expect("the programs folder is made");
    let calls = root.join("calls");
    // git before 2.36: `-z` is an unknown switch, and a path holding a newline splits its record.
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\nfor argument in \"$@\"; do\n  \
         if [ \"$argument\" = -z ]; then echo \"error: unknown switch\" >&2; exit 129; fi\n\
         done\nprintf 'worktree {main}\\nHEAD {commit}\\nbranch refs/heads/main\\n\\n'\n\
         printf 'worktree {root}/with\\nnewline\\nHEAD {commit}\\ndetached\\n\\n'\n",
        calls = calls.display(),
        main = main.display(),
        root = root.display(),
        commit = "1".repeat(40),
    );
    let fake_git = programs.join("git");
    write_file_atomically(&fake_git, script, 0o755)
        .await
        .expect("the fake git is written");
    if std::process::Command::new(&fake_git).output().is_err() {
        // A system that runs no shell script has no fake git to ask.
        return;
    }
    let search_path = [("PATH".to_owned(), programs.to_string_lossy().into_owned())];
    let login = sidekicks_platforms::LoginEnvironmentSender::new([].into());
    let git = GitRunner::new(
        Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts"),
        sidekicks_platforms::LoginEnvironment::new(&login),
        GitLimits::DAEMON,
    );
    assert!(matches!(
        git.run(None, GitCall::read(["--version"])).await,
        Err(GitError::NotFound)
    ));
    drop(login.send_replace(search_path.into()));
    std::fs::remove_file(&calls).expect("the probe call's line is cleared");

    let listed = read_listed_worktrees(&git, None, &main, None)
        .await
        .expect("the newline form reads");
    let trees = RepoRootResolver::new(git)
        .list_working_trees(None, &main)
        .await;

    let paths: Vec<&Path> = listed.iter().map(|tree| tree.path.as_path()).collect();
    assert_eq!(paths, [main.as_path(), root.join("with").as_path()]);
    assert!(listed.iter().all(|tree| !tree.is_path_exact));
    let calls = std::fs::read_to_string(&calls).expect("the fake git kept its calls");
    assert!(
        calls
            .lines()
            .next()
            .is_some_and(|call| call.ends_with(" -z"))
            && calls
                .lines()
                .nth(1)
                .is_some_and(|call| !call.contains("-z")),
        "{calls}"
    );
    assert!(
        matches!(
            trees,
            Err(RepoRefusal::RootResolutionFailed {
                reason: RepoMountRootResolutionReason::VcsError,
                ..
            })
        ),
        "{trees:?}"
    );
}

// A new repository with one commit, in a temporary folder resolved through its links, as git
// records the folders it lists: the temporary folder, its resolved path and the repository's.
async fn repository_with_a_commit(git: &GitRunner) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temporary = tempfile::tempdir().expect("the temporary folder is made");
    let root = real_path(temporary.path()).expect("the temporary folder resolves");
    let repository = make_test_repository(git, &root, "repository").await;
    (temporary, root, repository)
}
