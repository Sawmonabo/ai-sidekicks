//! The fork of a Claude Code conversation up to one of its entries, made by the Agent SDK's own
//! `forkSession` run under bun in a config folder of the daemon's own that holds only a copy of
//! the source conversation, so the one file the SDK writes there is the fork, which is copied
//! beside its source once the fork answers and is otherwise removed with that folder.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use sidekicks_platforms::{HeldFolder, Spawner, distribution_of};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot, PublishedCopy};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::AgentSdkModule;
use super::call::{
    AGENT_SDK_CALL_OUTPUT_BOUND, AgentSdkCall, AgentSdkRunError, agent_sdk_script,
    conversation_read_deadline, run_agent_sdk_call,
};

// Forks the conversation its inputs name up to their entry, under their title, and prints the
// fork's id.
const FORK_SCRIPT: &str = agent_sdk_script!(
    "const [sessionId, upToMessageId, title] = inputs; \
     const options = title ? { upToMessageId, title } : { upToMessageId }; \
     const forked = await sdk.forkSession(sessionId, options); \
     process.stdout.write(JSON.stringify({ sessionId: forked.sessionId }));"
);

// The extension of a conversation's file, which the fork's file shares.
const CONVERSATION_FILE_EXTENSION: &str = "jsonl";

// The folder of a config folder that holds one folder per project, which the SDK searches for the
// source conversation when it is named no project, and the one project folder the fork's own
// config folder holds.
const PROJECTS_FOLDER_NAME: &str = "projects";
const FORK_PROJECT_FOLDER_NAME: &str = "project";

// The title Claude Code keeps beside a conversation, in a folder named as it is, which the SDK
// names an untitled fork after.
const TITLE_FILE_NAME: &str = "custom-title.json";

/// A fork's runtime, checked before the predecessor can be stopped.
pub(crate) enum PreparedFork {
    /// This daemon holds the installed SDK.
    Local(super::call::AgentSdkReady, PathBuf),
    /// The distribution owns staging and publication.
    Guest(Arc<GuestHome>),
}

/// The conversation and message to keep, with the name to apply to its copy.
pub(crate) struct ForkSource {
    /// The directory holding the source file as seen by the daemon.
    pub(crate) project: PathBuf,
    /// The id of the source conversation.
    pub(crate) conversation: String,
    /// Last message to retain.
    pub(crate) entry: String,
    /// The title for the copy.
    pub(crate) title: String,
    /// File size used to compute the deadline.
    pub(crate) bytes: u64,
}

impl PreparedFork {
    /// Prepares the runtime on the disk holding the conversation. Fails before a session stops.
    pub(crate) async fn prepare(
        sdk: &super::call::ClaudeAgentSdkCalls,
        spawner: &Spawner,
        guest: Option<Arc<GuestHome>>,
    ) -> Result<Self, DriverError> {
        use crate::lifecycle::internal;
        if let Some(guest) = guest {
            crate::session::distribution::Request::PrepareFork
                .send::<()>(spawner, &guest)
                .await?;
            return Ok(Self::Guest(guest));
        }
        Ok(Self::Local(
            sdk.ready().await.map_err(internal)?,
            sdk.fork_work_folder().await.map_err(internal)?,
        ))
    }

    /// Creates the copy on its source's disk and preserves the provider's refusal.
    pub(crate) async fn run(
        self,
        spawner: &Spawner,
        environment: &[(String, String)],
        source: ForkSource,
    ) -> Result<String, ClaudeForkError> {
        match self {
            Self::Local(ready, work_folder) => {
                let request = ClaudeForkRequest {
                    work_folder,
                    project_folder: source.project,
                    source_conversation_id: source.conversation,
                    entry_id: source.entry,
                    title: source.title,
                    source_bytes: source.bytes,
                    environment: environment.to_vec(),
                };
                fork_claude_conversation(spawner, &ready.bun, &ready.module, request).await
            }
            Self::Guest(guest) => {
                let project = distribution_of(&source.project)
                    .filter(|path| path.distro == guest.place.distro.as_str())
                    .ok_or_else(|| ClaudeForkError::Staging(io::ErrorKind::InvalidInput.into()))?;
                let request = crate::session::distribution::Request::Fork {
                    project: project.linux_path.into(),
                    source: source.conversation,
                    entry: source.entry,
                    title: source.title,
                    bytes: source.bytes,
                };
                let result: Result<String, String> = request
                    .send(spawner, &guest)
                    .await
                    .map_err(ClaudeForkError::Distribution)?;
                result
                    .map_err(|message| ClaudeForkError::Run(AgentSdkRunError::Refused { message }))
            }
        }
    }
}

/// One fork of a Claude Code conversation: whose, up to which entry, under which title.
pub(crate) struct ClaudeForkRequest {
    /// The session's spawn environment, which the fork runs in less every bun and Node setting.
    pub(crate) environment: Vec<(String, String)>,
    /// A path where nothing stands yet, in a folder of the daemon's own: the fork makes its own
    /// config folder there and removes it whole on every exit.
    pub(crate) work_folder: PathBuf,
    /// The folder holding the source conversation's file, where the fork's file is put.
    pub(crate) project_folder: PathBuf,
    /// The conversation forked.
    pub(crate) source_conversation_id: String,
    /// The last entry the fork keeps.
    pub(crate) entry_id: String,
    /// The fork's title; an empty one names it after its source.
    pub(crate) title: String,
    /// The length of the source conversation file, in bytes, which sets the fork's deadline.
    pub(crate) source_bytes: u64,
}

/// Why a fork answered no conversation.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeForkError {
    /// The distribution could not finish the fork.
    #[error("the distribution could not fork the conversation")]
    Distribution(#[source] DriverError),
    /// The fork's own config folder could not be made, or the source conversation could not be
    /// copied into it.
    #[error("the source conversation could not be copied into the fork's own folder")]
    Staging(#[source] io::Error),
    /// The fork's file could not be confirmed beside its source.
    #[error("the fork's conversation file could not be put beside its source")]
    Publishing(#[source] io::Error),
    /// bun did not run the fork to its end within its deadline, or the SDK refused the fork.
    #[error("the Agent SDK's fork answered nothing")]
    Run(#[source] AgentSdkRunError),
    /// bun exited 0 without answering a conversation id in the form the SDK names a fork's file.
    #[error("the Agent SDK's fork answered no conversation id")]
    UnreadableAnswer,
}

// What the fork's script prints once the SDK has written the fork.
#[derive(Deserialize)]
struct ForkAnswer {
    #[serde(rename = "sessionId")]
    session_id: String,
}

struct WorkFolder {
    path: PathBuf,
    held: HeldFolder,
}

// The fork's own config folder, removed once the fork's processes have ended: awaited on every
// answer the fork reaches, and on a task of its own when the fork's future is dropped first.
struct WorkFolderRemoval {
    // `None` once the removal ran.
    folder: Option<Arc<WorkFolder>>,
    // The tasks that end a failed run's processes.
    tree_ends: TaskTracker,
}

// The publishing worker owns the result until it reaches the caller,
// including the wait for the scratch folder to be removed.
struct PendingFork {
    id: String,
    publication: Option<(CopyRoot, PublishedCopy)>,
}

/// The fork's conversation id, exactly as the SDK named the fork's file, which then stands in the
/// project folder beside its source, or why there is none. Runs the SDK in `module` under the bun
/// at `bun`, in a config folder made at the request's work folder that holds only a copy of the
/// source conversation and its title, so the SDK writes nothing anywhere else; the caller bounds
/// its own waits for both. That folder is removed once the fork's processes have ended, whatever
/// the fork answered and also when the caller drops the fork's future, so a fork that fails leaves
/// no file, and no file of the project folder is touched but the new one.
pub(crate) async fn fork_claude_conversation(
    spawner: &Spawner,
    bun: &Path,
    module: &AgentSdkModule,
    request: ClaudeForkRequest,
) -> Result<String, ClaudeForkError> {
    // A folder that stood already is not the fork's own, so it is never filled or removed.
    let path = request.work_folder.clone();
    let removal = tokio::task::spawn_blocking(move || {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let held =
            HeldFolder::open_stored(parent, parent)?.create_held_private_child(parent, name)?;
        Ok::<_, io::Error>(WorkFolderRemoval {
            folder: Some(Arc::new(WorkFolder { path, held })),
            tree_ends: TaskTracker::new(),
        })
    })
    .await
    .map_err(|error| ClaudeForkError::Staging(io::Error::other(error)))?
    .map_err(ClaudeForkError::Staging)?;
    let folder = removal
        .folder
        .as_ref()
        .expect("the new work folder")
        .clone();
    let forked =
        fork_in_work_folder(spawner, bun, module, request, &removal.tree_ends, folder).await;
    removal.remove().await;
    forked.map(PendingFork::accept)
}

impl PendingFork {
    fn accept(mut self) -> String {
        self.publication = None;
        std::mem::take(&mut self.id)
    }
}

impl Drop for PendingFork {
    fn drop(&mut self) {
        let Some(publication) = self.publication.take() else {
            return;
        };
        // Keep rollback armed even if shutdown drops the queued cleanup.
        struct Rollback(Option<(CopyRoot, PublishedCopy)>);
        impl Drop for Rollback {
            fn drop(&mut self) {
                if let Some((root, copy)) = self.0.take()
                    && let Err(error) = copy.remove(&root)
                {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "the canceled fork could not be removed"
                    );
                }
            }
        }
        let rollback = Rollback(Some(publication));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            drop(runtime.spawn_blocking(move || drop(rollback)));
        }
    }
}

impl WorkFolderRemoval {
    // The folder stays in `self` until the removal ends, so a caller that drops the fork's future
    // mid-removal leaves it to the drop.
    async fn remove(mut self) {
        if let Some(folder) = self.folder.clone() {
            remove_work_folder(folder, self.tree_ends.clone()).await;
            self.folder = None;
        }
    }
}

impl Drop for WorkFolderRemoval {
    fn drop(&mut self) {
        // The folder of a removal that has not finished, removed in place where it is dropped
        // first, as a shutting-down runtime drops the task it spawned unrun. The fork's processes
        // were signaled by their trees' drops already, and the removal may have been part done.
        struct UnfinishedRemoval(Option<Arc<WorkFolder>>);

        impl Drop for UnfinishedRemoval {
            fn drop(&mut self) {
                if let Some(folder) = self.0.take() {
                    log_left_folder(&folder.path, remove_folder(&folder));
                }
            }
        }

        if let Some(folder) = self.folder.take() {
            let mut unfinished = UnfinishedRemoval(Some(folder.clone()));
            // Off a runtime nothing can wait for the fork's processes, so `unfinished` removes
            // the folder here as it drops.
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let tree_ends = self.tree_ends.clone();
                drop(runtime.spawn(async move {
                    remove_work_folder(folder, tree_ends).await;
                    // The removal ran to its end, so nothing is left for `unfinished` to remove.
                    unfinished.0.take();
                }));
            }
        }
    }
}

// Removes `folder` on a blocking thread once the processes `tree_ends` ends have ended, so none
// writes into it after; a failure is logged, since no caller waits on it.
async fn remove_work_folder(folder: Arc<WorkFolder>, tree_ends: TaskTracker) {
    tree_ends.close();
    tree_ends.wait().await;
    let removed = tokio::task::spawn_blocking({
        let folder = folder.clone();
        move || remove_folder(&folder)
    })
    .await
    .map_err(io::Error::other)
    .and_then(|removed| removed);
    log_left_folder(&folder.path, removed);
}

// Removes `folder` whole, once more where a write a killed process had in flight landed in it
// during the first pass; a folder already gone, as a part-done removal leaves it, counts as
// removed.
fn remove_folder(folder: &WorkFolder) -> io::Result<()> {
    let removed = match folder.held.remove_tree(&folder.path, None) {
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
            folder.held.remove_tree(&folder.path, None)
        }
        removed => removed,
    };
    match removed {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

fn log_left_folder(folder: &Path, removed: io::Result<()>) {
    if let Err(error) = removed {
        tracing::error!(
            error = &error as &(dyn std::error::Error + 'static),
            folder = %folder.display(),
            "a fork's own config folder could not be removed"
        );
    }
}

// The fork made in the request's work folder, once its processes have ended, and its file put
// beside its source.
async fn fork_in_work_folder(
    spawner: &Spawner,
    bun: &Path,
    module: &AgentSdkModule,
    request: ClaudeForkRequest,
    tree_ends: &TaskTracker,
    work: Arc<WorkFolder>,
) -> Result<PendingFork, ClaudeForkError> {
    let fork_project = request
        .work_folder
        .join(PROJECTS_FOLDER_NAME)
        .join(FORK_PROJECT_FOLDER_NAME);
    let project_folder = request.project_folder.clone();
    let (project, fork) = {
        let source = request.source_conversation_id.clone();
        let project = project_folder.clone();
        let folder = fork_project.clone();
        let work = work.clone();
        let writing = tree_ends.token();
        tokio::task::spawn_blocking(move || {
            let _writing = writing;
            copy_source(&work, &project, &folder, &source)
        })
        .await
        .map_err(|error| ClaudeForkError::Staging(io::Error::other(error)))?
        .map_err(ClaudeForkError::Staging)?
    };
    let answer = run_agent_sdk_call(spawner, bun, module, fork_call(request), tree_ends)
        .await
        .map_err(ClaudeForkError::Run)?;
    let fork_id = read_fork_answer(&answer).ok_or(ClaudeForkError::UnreadableAnswer)?;
    let file_name = conversation_file_name(&fork_id);
    let (forked_file, placed_file) = (
        fork_project.join(&file_name),
        project_folder.join(&file_name),
    );
    // Cleanup waits for the disk worker even if the caller drops this future.
    let writing = tree_ends.token();
    let stop = CancellationToken::new();
    let _on_drop = stop.clone().drop_guard();
    tokio::task::spawn_blocking(move || {
        let _writing = writing;
        work.held.require_named_entry(&work.path)?;
        let copy = fork.source(&forked_file)?.clone_or_copy(
            &project,
            &placed_file,
            CopyPolicy::Create,
            || {
                work.held.require_named_entry(&work.path)?;
                if stop.is_cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            },
        )?;
        Ok(PendingFork {
            id: fork_id,
            publication: Some((project, copy)),
        })
    })
    .await
    .map_err(|error| ClaudeForkError::Publishing(io::Error::other(error)))?
    .map_err(ClaudeForkError::Publishing)
}

// Retain both selected directories through the SDK call. An optional title
// can be absent, but losing a selected title or its destination is an error.
fn copy_source(
    work: &WorkFolder,
    project_folder: &Path,
    fork_project: &Path,
    source_conversation_id: &str,
) -> io::Result<(CopyRoot, CopyRoot)> {
    if Path::new(source_conversation_id).file_name() != Some(source_conversation_id.as_ref()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let project = CopyRoot::open(project_folder)?;
    let projects = work
        .held
        .create_held_private_child(&work.path, PROJECTS_FOLDER_NAME.as_ref())?;
    let projects_path = work.path.join(PROJECTS_FOLDER_NAME);
    let selected =
        projects.create_held_private_child(&projects_path, FORK_PROJECT_FOLDER_NAME.as_ref())?;
    let fork = CopyRoot::open(fork_project)?;
    selected.require_named_entry(fork_project)?;
    let file_name = conversation_file_name(source_conversation_id);
    let source = project_folder.join(&file_name);
    let check = || work.held.require_named_entry(&work.path);
    project.source(&source)?.clone_or_copy(
        &fork,
        &fork_project.join(&file_name),
        CopyPolicy::Create,
        check,
    )?;
    let title = project_folder
        .join(source_conversation_id)
        .join(TITLE_FILE_NAME);
    let fork_title_folder = fork_project.join(source_conversation_id);
    selected.create_private_child(fork_project, source_conversation_id.as_ref())?;
    if let Some(file) = project.source_if_present(&title)? {
        file.clone_or_copy(
            &fork,
            &fork_title_folder.join(TITLE_FILE_NAME),
            CopyPolicy::Create,
            check,
        )?;
    }
    check()?;
    Ok((project, fork))
}

// The name of the file Claude Code keeps conversation `conversation_id` in.
fn conversation_file_name(conversation_id: &str) -> String {
    format!("{conversation_id}.{CONVERSATION_FILE_EXTENSION}")
}

// The fork's call: the work folder as Claude Code's config folder, and the source conversation,
// the last entry kept and the title as its inputs.
fn fork_call(request: ClaudeForkRequest) -> AgentSdkCall {
    AgentSdkCall {
        script: FORK_SCRIPT,
        config_folder: request.work_folder,
        inputs: vec![
            request.source_conversation_id.into(),
            request.entry_id.into(),
            request.title.into(),
        ],
        environment: request.environment,
        deadline: conversation_read_deadline(request.source_bytes),
        output_bound: AGENT_SDK_CALL_OUTPUT_BOUND,
    }
}

// The fork's id when the script printed one in the hyphenated lowercase form `randomUUID` gives,
// the one the fork's file is named by, answered exactly as written.
fn read_fork_answer(stdout: &[u8]) -> Option<String> {
    let answer: ForkAnswer = serde_json::from_slice(stdout).ok()?;
    let parsed = Uuid::parse_str(&answer.session_id).ok()?;
    (parsed.hyphenated().to_string() == answer.session_id).then_some(answer.session_id)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use rstest::rstest;
    use sidekicks_platforms::{Spawner, StandInAnswer, StandInProgram, write_stand_in_program};

    use super::{
        AgentSdkModule, AgentSdkRunError, ClaudeForkError, ClaudeForkRequest, FORK_SCRIPT,
        fork_call, fork_claude_conversation,
    };
    use crate::agent_sdk::call::agent_sdk_run_request;

    const SOURCE_ID: &str = "5b0c5a0e-6f2a-4d47-9a8e-0f6c2d1e3b4a";
    const FORK_ID: &str = "084ec445-d4d4-48cc-a100-566217f0a468";

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    // Killed by an input spliced into the script, by an input before `--`, by any one of
    // `BUN_OPTIONS`, `BUN_INSPECT_PRELOAD`, `NODE_COMPILE_CACHE` or `NODE_PATH` kept, by the
    // person's cache path kept in place of `0`, and by no working folder.
    #[test]
    fn the_forks_inputs_reach_bun_only_as_arguments_and_no_bun_or_node_setting_rides_along() {
        let folder = tempfile::tempdir().expect("the module folder is made");
        let module = AgentSdkModule::at(folder.path().to_path_buf());
        let title = r#"x"); process.exit(9); (""#;
        let request = ClaudeForkRequest {
            environment: pairs(&[
                ("PATH", "/usr/bin:/bin"),
                ("HOME", "/home/person"),
                ("BUN_OPTIONS", "--preload /home/person/trap.js"),
                ("BUN_INSPECT_PRELOAD", "/home/person/trap.js"),
                ("BUN_RUNTIME_TRANSPILER_CACHE_PATH", "/elsewhere"),
                ("NODE_COMPILE_CACHE", "/home/person/compile-cache"),
                ("NODE_PATH", "/home/person/modules"),
            ]),
            work_folder: PathBuf::from("/daemon/forks/fork-1"),
            project_folder: PathBuf::from("/home/person/.claude/projects/-project"),
            source_conversation_id: SOURCE_ID.to_owned(),
            entry_id: "-e".to_owned(),
            title: title.to_owned(),
            source_bytes: 0,
        };

        let run = agent_sdk_run_request(Path::new("/opt/bun/bun"), &module, fork_call(request));

        assert_eq!(run.program, Path::new("/opt/bun/bun"));
        let expected: Vec<OsString> = vec![
            "--no-env-file".into(),
            "--no-install".into(),
            "-e".into(),
            FORK_SCRIPT.into(),
            "--".into(),
            folder.path().join("sdk.mjs").into_os_string(),
            "/daemon/forks/fork-1".into(),
            SOURCE_ID.into(),
            "-e".into(),
            title.into(),
        ];
        assert_eq!(run.arguments, expected);
        assert_eq!(
            run.environment,
            pairs(&[
                ("PATH", "/usr/bin:/bin"),
                ("HOME", "/home/person"),
                ("BUN_RUNTIME_TRANSPILER_CACHE_PATH", "0"),
            ])
        );
        assert_eq!(run.working_folder.as_deref(), Some(folder.path()));
    }

    // What a fork's run answers.
    #[derive(Debug)]
    enum ForkOutcome {
        Answered(&'static str),
        Refused,
        UnreadableAnswer,
    }

    // A fork's answer, and what it leaves: its file beside its source when it answered, and
    // nothing at all when it failed, though the stand-in bun wrote a fork's file as the SDK does,
    // no file of the project folder touched and the fork's own folder gone either way. Killed by
    // accepting an id that is no UUID, by answering a normalized id in place of the one written,
    // by reading a failed run's output as its answer, by reading exit 1 as an unreadable answer,
    // by the fork made in the project folder, by its file kept after a failure, and by its own
    // folder left behind.
    #[rstest]
    #[case::answered(
        r#"{"sessionId":"084ec445-d4d4-48cc-a100-566217f0a468"}"#,
        0,
        ForkOutcome::Answered(FORK_ID)
    )]
    #[case::answer_on_a_failure(
        r#"{"sessionId":"084ec445-d4d4-48cc-a100-566217f0a468"}"#,
        1,
        ForkOutcome::Refused
    )]
    #[case::not_as_written(
        r#"{"sessionId":"084EC445-D4D4-48CC-A100-566217F0A468"}"#,
        0,
        ForkOutcome::UnreadableAnswer
    )]
    #[tokio::test]
    async fn a_fork_answers_its_conversation_beside_its_source_or_leaves_no_file(
        #[case] standard_output: &str,
        #[case] exit_code: u8,
        #[case] expected: ForkOutcome,
    ) {
        let scratch = tempfile::tempdir().expect("the scratch folder is made");
        let project = scratch.path().join("projects").join("-project");
        std::fs::create_dir_all(project.join("other")).expect("the project folder is made");
        let source = project.join(format!("{SOURCE_ID}.jsonl"));
        std::fs::write(&source, "{}\n").expect("the source conversation is written");
        std::fs::write(project.join("other").join("notes.md"), "kept")
            .expect("another file is written");
        let before: BTreeSet<(PathBuf, Vec<u8>)> = list_files(&project)
            .into_iter()
            .map(|file| {
                let bytes = std::fs::read(&file).expect("the file reads");
                (file, bytes)
            })
            .collect();
        let work_folder = scratch.path().join("fork");
        // The stand-in appends its arguments to the file the SDK names a fork's, in the one
        // project folder of the config folder it is handed.
        let written_fork = work_folder
            .join("projects")
            .join("project")
            .join(format!("{FORK_ID}.jsonl"));
        let programs = tempfile::tempdir().expect("the programs folder is made");
        let bun = write_stand_in_program(
            programs.path(),
            "bun",
            &StandInProgram {
                answers_by_argument: Vec::new(),
                otherwise: StandInAnswer {
                    standard_output: standard_output.to_owned(),
                    exit_code,
                    argument_record: Some(written_fork),
                    ..StandInAnswer::default()
                },
                first_call_wait: None,
            },
        )
        .expect("the stand-in bun is written");
        let module_folder = tempfile::tempdir().expect("the module folder is made");
        let module = AgentSdkModule::at(module_folder.path().to_path_buf());
        let spawner =
            Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts");
        let request = ClaudeForkRequest {
            environment: pairs(&[(
                "PATH",
                &std::env::var("PATH").expect("the test runs with a search path"),
            )]),
            work_folder: work_folder.clone(),
            project_folder: project.clone(),
            source_conversation_id: SOURCE_ID.to_owned(),
            entry_id: "entry".to_owned(),
            title: String::new(),
            source_bytes: 0,
        };

        let forked = fork_claude_conversation(&spawner, &bun, &module, request).await;

        let mut expected_files: BTreeSet<PathBuf> =
            before.iter().map(|(file, _)| file.clone()).collect();
        match (&expected, &forked) {
            (ForkOutcome::Answered(id), Ok(answered)) => {
                assert_eq!(answered, id);
                let placed = project.join(format!("{id}.jsonl"));
                assert!(
                    std::fs::read_to_string(&placed)
                        .expect("the fork's file reads")
                        .contains(SOURCE_ID),
                    "the fork's file is the one the SDK wrote"
                );
                expected_files.insert(placed);
            }
            (ForkOutcome::Refused, Err(ClaudeForkError::Run(AgentSdkRunError::Refused { .. })))
            | (ForkOutcome::UnreadableAnswer, Err(ClaudeForkError::UnreadableAnswer)) => {}
            _ => panic!("expected {expected:?}, got {forked:?}"),
        }
        assert_eq!(list_files(&project), expected_files);
        for (file, bytes) in &before {
            assert_eq!(&std::fs::read(file).expect("the file reads"), bytes);
        }
        assert!(!work_folder.exists(), "the fork's own folder is removed");
    }

    // Every file under `folder`, at any depth.
    fn list_files(folder: &Path) -> BTreeSet<PathBuf> {
        let mut files = BTreeSet::new();
        let mut folders = vec![folder.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(&folder).expect("the folder lists") {
                let path = entry.expect("the entry reads").path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.insert(path);
                }
            }
        }
        files
    }
}
