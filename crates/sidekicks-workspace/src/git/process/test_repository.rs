//! Git in a test's scratch repository: running a call there, or one a git without the feature it
//! needs refuses, and making a repository with one commit.

use std::path::{Path, PathBuf};

use super::{GitCall, GitError, GitOutput, GitRunner, in_folder};

/// The words a git built without its file-watch daemon answers `fsmonitor--daemon start` with.
pub const UNSUPPORTED_FILE_WATCH_REFUSAL: &str = "not supported on this platform";

/// Runs git with `arguments` in `folder` and answers what it printed, trimmed. Panics when git
/// fails.
pub async fn git_in(git: &GitRunner, folder: &Path, arguments: &[&str]) -> String {
    run_trimmed(git, GitCall::read(in_folder(folder, arguments))).await
}

/// Runs git with `arguments` in `folder` and answers what it printed, trimmed, or, when git fails
/// with `refusal` in its standard error, that standard error, trimmed: the installed git lacks
/// the feature the call needs. Panics on any other failure.
pub async fn git_in_unless_refused(
    git: &GitRunner,
    folder: &Path,
    arguments: &[&str],
    refusal: &str,
) -> Result<String, String> {
    let call = GitCall::read(in_folder(folder, arguments));
    match git.run(None, call).await {
        Err(GitError::Exited { stderr, .. }) if stderr.contains(refusal) => {
            Err(stderr.trim().to_owned())
        }
        result => {
            let output = result.expect("git runs in the test repository");
            Ok(trimmed_stdout(&output))
        }
    }
}

/// Runs git with `arguments` in `folder`, writing `input` to it, and answers what it printed,
/// trimmed. Panics when git fails.
pub async fn git_in_with_input(
    git: &GitRunner,
    folder: &Path,
    arguments: &[&str],
    input: &str,
) -> String {
    let call = GitCall::read(in_folder(folder, arguments)).with_input(input.as_bytes().to_vec());
    run_trimmed(git, call).await
}

/// Runs git with `arguments` in `folder` against the index file `index` and answers what it
/// printed, trimmed. Panics when git fails.
pub async fn git_in_with_index(
    git: &GitRunner,
    folder: &Path,
    arguments: &[&str],
    index: &Path,
) -> String {
    let call =
        GitCall::read(in_folder(folder, arguments)).with_environment("GIT_INDEX_FILE", index);
    run_trimmed(git, call).await
}

async fn run_trimmed(git: &GitRunner, call: GitCall) -> String {
    let output = git
        .run(None, call)
        .await
        .expect("git runs in the test repository");
    trimmed_stdout(&output)
}

fn trimmed_stdout(output: &GitOutput) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Makes the repository `name` in `parent` on branch `main`, with the test's author in its config
/// and one empty commit, and answers its folder. Panics when git fails.
pub async fn make_test_repository(git: &GitRunner, parent: &Path, name: &str) -> PathBuf {
    git_in(
        git,
        parent,
        &["init", "--quiet", "--initial-branch=main", name],
    )
    .await;
    let repository = parent.join(name);
    git_in(git, &repository, &["config", "user.name", "Test"]).await;
    git_in(
        git,
        &repository,
        &["config", "user.email", "test@example.invalid"],
    )
    .await;
    commit_empty(git, &repository, "start").await;
    repository
}

/// Commits what is staged in `folder` with `message`, unsigned, even when nothing is. Panics when
/// git fails.
pub async fn commit_empty(git: &GitRunner, folder: &Path, message: &str) {
    git_in(
        git,
        folder,
        &[
            "-c",
            "commit.gpgSign=false",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            message,
        ],
    )
    .await;
}
