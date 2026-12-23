//! The check a branch-name pattern passes before it is saved, for the machine's `Branch names` and
//! a project's own pattern alike: git's own branch-name rule over the name the pattern fills in,
//! then whether that name clashes with a branch in each repository the pattern applies to.
//! The rule is read as `check-ref-format` over the ref the branch would be, which opens no
//! repository, so the daemon's own folder never decides; `--branch` would read that folder's
//! repository and fail in a broken one with the code of a refused name.

use std::error::Error;
use std::path::{Path, PathBuf};

use sidekicks_contracts::machine::settings::{
    BRANCH_NAME_TITLE_PLACEHOLDER, BranchNamePattern, ProjectBranchPatternRefusedDetails,
};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::wire::text::NonEmptyText;

use crate::git::process::{GitCall, GitError, GitRunner, in_folder};

/// The placeholder a branch-name pattern may hold for the session's short id.
pub(crate) const BRANCH_NAME_SESSION_PLACEHOLDER: &str = "{session}";

/// What a branch-name pattern's placeholders are filled with.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BranchNamePatternValues<'a> {
    /// The tail derived from the session's title.
    pub(crate) title: &'a str,
    /// The session's short id, the last 8 hex characters of its id.
    pub(crate) session: &'a str,
}

/// The branch name `pattern` makes: `{title}` and every `{session}` replaced by their values.
pub(crate) fn fill_branch_name_pattern(
    pattern: &str,
    values: BranchNamePatternValues<'_>,
) -> String {
    pattern
        .replace(BRANCH_NAME_TITLE_PLACEHOLDER, values.title)
        .replace(BRANCH_NAME_SESSION_PLACEHOLDER, values.session)
}

// What a pattern is filled with at save, before any session exists: a short id's shape (8 hex
// characters) and a tail's (lowercase letters), so git judges the parts the person typed.
const SAMPLE_PATTERN_VALUES: BranchNamePatternValues<'static> = BranchNamePatternValues {
    title: "title",
    session: "0123abcd",
};

// Git's exit code for a ref name its format rule refuses.
const GIT_FORMAT_REFUSED_EXIT_CODE: i32 = 1;

// The end of git's `fatal:` line refusing a branch name.
const GIT_INVALID_BRANCH_NAME_ENDING: &str = "is not a valid branch name";

// The daemon's line for a branch name starting with `-`, which git would read as an option.
const OPTION_LIKE_BRANCH_NAME_LINE: &str = "a branch name cannot start with -";

// The daemon's line for a refused branch name when git printed no line naming it.
const INVALID_BRANCH_NAME_LINE: &str = "the branch name is not one git takes";

// Git's exit code for a fatal failure: a folder that is gone or holds no repository, and a ref
// transaction it could not prepare.
const GIT_REFUSED_EXIT_CODE: i32 = 128;

/// The prefix git writes before its fatal line.
pub(crate) const GIT_FATAL_PREFIX: &str = "fatal: ";

// The prefix git writes before a failed transaction's own words.
const GIT_PREPARE_PREFIX: &str = "prepare: ";

// The start of the clause the files backend writes before a ref refusal's own words.
const GIT_LOCK_CLAUSE_PREFIX: &str = "cannot lock ref '";

/// An attached project as the clash check reads it: where its repository is, where it runs, and
/// whether it keeps a pattern of its own.
#[derive(Clone, Debug)]
pub(crate) struct BranchPatternProject {
    /// The project, named by the refusal a clash in its repository raises.
    pub(crate) id: ProjectId,
    /// Its repository's folder, in its place's own form.
    pub(crate) folder: PathBuf,
    /// Where the folder is: `None` on macOS and Linux.
    pub(crate) place: Option<Place>,
    /// Its mount's version control, absent while cloning.
    pub(crate) vcs_type: Option<VcsType>,
    /// Whether it keeps a pattern of its own, which the machine's pattern does not reach.
    pub(crate) has_own_pattern: bool,
}

/// Why the machine's `pattern` cannot be saved, or `None` when it can: git's branch-name rule over
/// the filled name, then a clash with a branch in each of `projects` that keeps no pattern of its
/// own, one git transaction per project in order, the first clash refused naming its project. The
/// caller runs it only when the change carries a pattern. `{session}` is filled with a sample id,
/// so a clash on a real session's id, and one in a project attached after the save, are refused
/// by git when the worktree is made. Fails as [`find_project_branch_pattern_refusal`] does.
pub(crate) async fn find_machine_branch_pattern_refusal(
    git: &GitRunner,
    pattern: &BranchNamePattern,
    projects: &[BranchPatternProject],
) -> Result<Option<ProjectBranchPatternRefusedDetails>, GitError> {
    find_branch_pattern_refusal(
        git,
        pattern,
        projects.iter().filter(|project| !project.has_own_pattern),
    )
    .await
}

/// Why `pattern` cannot be saved for `project`, or `None` when it can: the project's own pattern,
/// or the machine's when the project's is cleared, checked by git's branch-name rule and against
/// the branches of the project's repository alone. The caller runs it only when the change carries
/// a pattern or clears one. `{session}` is filled with a sample id, so a clash on a real session's
/// id is refused by git when the worktree is made. A project still cloning, one with no commit and
/// one whose folder is gone or holds no repository are not checked for a clash, the last logged.
/// Fails when git could not run, a WSL 2 place among the reasons, which is never read as a refusal.
pub(crate) async fn find_project_branch_pattern_refusal(
    git: &GitRunner,
    pattern: &BranchNamePattern,
    project: &BranchPatternProject,
) -> Result<Option<ProjectBranchPatternRefusedDetails>, GitError> {
    find_branch_pattern_refusal(git, pattern, std::iter::once(project)).await
}

// Git's branch-name rule over the filled sample name, then a clash in each project in turn.
async fn find_branch_pattern_refusal<'a>(
    git: &GitRunner,
    pattern: &BranchNamePattern,
    projects: impl Iterator<Item = &'a BranchPatternProject>,
) -> Result<Option<ProjectBranchPatternRefusedDetails>, GitError> {
    let branch_name = fill_branch_name_pattern(pattern.as_str(), SAMPLE_PATTERN_VALUES);
    if read_branch_name_refusal(git, None, &branch_name)
        .await?
        .is_some()
    {
        return Ok(Some(ProjectBranchPatternRefusedDetails::NotABranchName {}));
    }
    for project in projects {
        if let Some(git_message) = find_branch_clash(git, project, &branch_name).await? {
            return Ok(Some(
                ProjectBranchPatternRefusedDetails::ClashesWithBranch {
                    git_message,
                    project_id: project.id,
                },
            ));
        }
    }
    Ok(None)
}

/// The line refusing `branch_name` under git's own branch-name rule, `None` when git takes it.
/// The format check over the ref the branch would be, which opens no repository, decides first; a
/// name it takes is then checked in the branch form, which also refuses a name git keeps for
/// itself, such as `HEAD`. A refused name's line is git's own `fatal:` line from the branch form,
/// and a name starting with `-`, which would reach git as an option, gets the daemon's line. Fails
/// with the git failure when a check itself could not run.
pub(crate) async fn read_branch_name_refusal(
    git: &GitRunner,
    place: Option<&Place>,
    branch_name: &str,
) -> Result<Option<String>, GitError> {
    if branch_name.starts_with('-') {
        return Ok(Some(OPTION_LIKE_BRANCH_NAME_LINE.to_owned()));
    }
    match git
        .run(
            place,
            GitCall::read([
                "check-ref-format".to_owned(),
                format!("refs/heads/{branch_name}"),
            ]),
        )
        .await
    {
        Ok(_) => read_git_branch_name_line(git, place, branch_name).await,
        Err(refusal) if refusal.exit_code() == Some(GIT_FORMAT_REFUSED_EXIT_CODE) => Ok(Some(
            read_git_branch_name_line(git, place, branch_name)
                .await?
                .unwrap_or_else(|| INVALID_BRANCH_NAME_LINE.to_owned()),
        )),
        Err(failure) => Err(failure),
    }
}

// Git's `fatal:` line refusing `branch_name` in the branch form of the check, `None` when that form
// takes it or refuses it without a line naming an invalid branch, as a broken repository in the
// daemon's folder would make it. Fails when the check could not run.
async fn read_git_branch_name_line(
    git: &GitRunner,
    place: Option<&Place>,
    branch_name: &str,
) -> Result<Option<String>, GitError> {
    let refused = git
        .run(
            place,
            GitCall::read(["check-ref-format", "--branch", branch_name]),
        )
        .await;
    let Err(failure) = refused else {
        return Ok(None);
    };
    if let GitError::Exited { stderr, .. } = &failure
        && let Some(line) =
            last_fatal_line(stderr).filter(|line| line.ends_with(GIT_INVALID_BRANCH_NAME_ENDING))
    {
        return Ok(Some(line.to_owned()));
    }
    match failure.exit_code() {
        Some(_) => Ok(None),
        None => Err(failure),
    }
}

// Git's line for a clash of `branch_name` with a branch in `project`'s repository, or `None`
// when there is none or the repository cannot be checked: a transaction creating the branch at
// `HEAD` is prepared, which takes the ref's locks as a real creation would, then aborted, which
// releases them and writes nothing. It runs as a read, so no hook in the repository's hooks folder
// sees it; git before 2.55 still runs a `reference-transaction` hook its config declares, whose
// refusal is no clash's line, so the check then fails rather than answering.
async fn find_branch_clash(
    git: &GitRunner,
    project: &BranchPatternProject,
    branch_name: &str,
) -> Result<Option<NonEmptyText>, GitError> {
    if project.vcs_type != Some(VcsType::Git) {
        return Ok(None);
    }
    let place = project.place.as_ref();
    // With no commit there is no branch to clash with, and the transaction would fail on `HEAD`.
    match git
        .run(
            place,
            GitCall::read(in_folder(
                &project.folder,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
            )),
        )
        .await
    {
        Ok(_) => {}
        Err(missing) if missing.exit_code() == Some(GIT_REFUSED_EXIT_CODE) => {
            tracing::warn!(
                error = &missing as &(dyn Error + 'static),
                project_id = %project.id,
                "a project's folder is gone or holds no repository, so its branches were not \
                 checked against a branch-name pattern"
            );
            return Ok(None);
        }
        Err(no_commit) if no_commit.exit_code().is_some() => return Ok(None),
        Err(failure) => return Err(failure),
    }
    Ok(branch_clash_line(git, place, &project.folder, branch_name)
        .await?
        .as_deref()
        .and_then(strip_clash_message)
        .and_then(|line| NonEmptyText::new(line.to_owned())))
}

/// `feature` and `feature/x` cannot both be branches: one would be a folder of the other's file.
pub(crate) fn do_branches_conflict(existing: &str, candidate: &str) -> bool {
    existing == candidate
        || existing
            .strip_prefix(candidate)
            .is_some_and(|rest| rest.starts_with('/'))
        || candidate
            .strip_prefix(existing)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Tries an already format-checked ref in a transaction that always aborts. The worktree
/// form shows Git's whole refusal. A project setting extracts the reason from the same line.
pub(crate) async fn branch_clash_line(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
    branch_name: &str,
) -> Result<Option<String>, GitError> {
    let reference = format!("refs/heads/{branch_name}");
    let transaction = format!("start\ncreate {reference} HEAD\nprepare\nabort\n");
    let Err(failure) = git
        .run(
            place,
            GitCall::read(in_folder(folder, &["update-ref", "--stdin"]))
                .with_input(transaction.into_bytes()),
        )
        .await
    else {
        return Ok(None);
    };
    // A failure that is no refused preparation is git's fault, never read as a clash.
    if let GitError::Exited {
        code: Some(GIT_REFUSED_EXIT_CODE),
        stderr,
        ..
    } = &failure
        && let Some(line) = last_fatal_line(stderr)
        && strip_clash_message(line).is_some()
    {
        return Ok(Some(line.to_owned()));
    }
    Err(failure)
}

// Git's words for a refused preparation: its last `fatal: ` line without that prefix, then without
// `prepare: `, then without any `cannot lock ref` clause. `None` when no line is a refused
// preparation.
fn strip_clash_message(stderr: &str) -> Option<&str> {
    let words = last_fatal_line(stderr)?
        .strip_prefix(GIT_FATAL_PREFIX)?
        .strip_prefix(GIT_PREPARE_PREFIX)?;
    Some(strip_lock_clause(words))
}

/// Git's last `fatal: ` line in `stderr`, whole and with its line end trimmed; `None` when git
/// wrote none.
pub(crate) fn last_fatal_line(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .rev()
        .find(|line| line.starts_with(GIT_FATAL_PREFIX))
        .map(str::trim_end)
}

/// The words of git's refusal of a ref without the files backend's leading
/// `cannot lock ref '<ref>': ` clause, which reftable leaves out, and which the files backend
/// leaves out too when the clashing ref is packed; `words` as given when it has no such clause. A
/// ref name holds no `:`, so the clause ends at the first `': `.
pub(crate) fn strip_lock_clause(words: &str) -> &str {
    words
        .strip_prefix(GIT_LOCK_CLAUSE_PREFIX)
        .and_then(|rest| rest.split_once("': "))
        .map_or(words, |(_reference, after)| after)
}
