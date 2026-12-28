//! The hand-over brief's export and composition. The export takes the old provider's own summary
//! through its driver on a throwaway copy of the session and writes the session's transcript as
//! one plain file beside the brief in the session's own storage folder, for the new provider to
//! open with its own file tools; each export writes a file of its own, so a brief never points at
//! an older one. The composition frames that summary with the working folder's branch and changes
//! read from disk and the session's steps and newest exchanges read from its log, at that moment.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::named_params;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::{
    DriverHandoverBriefResult, ExportHandoverBriefParams,
};
use sidekicks_provider::hand_over::brief::frame::{
    BriefCoverage, BriefFrame, BriefFrameParts, BriefHistory, ComposedBrief, WorkingDiff,
};
use sidekicks_provider::hand_over::canonical_transcript::CanonicalTranscriptFoldError;
use sidekicks_provider::hand_over::session_transcript::SessionTranscriptError;
use sidekicks_provider::hand_over::transcript_path;
use sidekicks_session::checkpoints::copies::COPIES_LOCK;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::random_hex::random_hex;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::events::session::read::{readable_event_sql, session_read_bound};
use sidekicks_workspace::git::diff::working::PlainCapture;
use sidekicks_workspace::git::process::{GitCall, GitError, GitOutput, GitRunner, background_read};
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};

use crate::hand_over::{
    TranscriptFileError, TranscriptFileWriter, TranscriptPathError, stream_conversation,
};

mod plain;

/// How a hand-over transcript's file name starts, before the export's own part.
pub(crate) const HAND_OVER_TRANSCRIPT_FILE_STEM: &str = "hand-over-transcript";

// How many random bytes name one export's transcript file.
const EXPORT_NAME_BYTES: usize = 8;

/// What a hand-over brief is composed from: the old provider's summary and the transcript file
/// beside it.
#[derive(Debug)]
struct HandOverBriefExport {
    /// The summary, which of the provider's own or the template's it is, and what it lost.
    summary: DriverHandoverBriefResult,
    /// The session's whole transcript, as one plain file in its storage folder.
    transcript_file: PathBuf,
}

/// Why a hand-over brief could not be exported.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HandOverBriefExportError {
    /// The old provider's driver could not take the summary.
    #[error(transparent)]
    Summary(#[from] DriverError),
    /// The system gave no random bytes to name the transcript file.
    #[error("the hand-over transcript's name could not be made")]
    FileName(#[source] getrandom::Error),
    /// The working folder, destination or session history was unavailable.
    #[error(transparent)]
    Compose(#[from] HandOverBriefComposeError),
    /// The transcript file could not be written.
    #[error(transparent)]
    Transcript(#[from] TranscriptFileError),
}

/// Why a hand-over brief could not be composed; the move it was for then fails.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HandOverBriefComposeError {
    /// The read pool is closed, a connection did not open, or a read did not finish.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The session's working folder could not be read.
    #[error(transparent)]
    WorkingFolder(#[from] WorkingFolderReadError),
    /// The session has no working folder in place, so there is no branch or change to read.
    #[error("the session has no attached working folder")]
    NoWorkingFolder,
    /// The folder changed or its checkout could not be verified.
    #[error("the session's working folder could not be verified")]
    Checkout(#[from] std::io::Error),
    /// The destination cannot resolve its transcript pointer.
    #[error(transparent)]
    TranscriptPath(#[from] TranscriptPathError),
    /// git could not read the working folder's branch, status or diff.
    #[error("the working folder's branch or changes could not be read")]
    Git(#[source] GitError),
    /// The last move away from the target conversation could not be read.
    #[error("the previous hand-over could not be read")]
    PreviousMove(#[from] rusqlite::Error),
    /// The session's log could not be read, or a row did not read as its type's.
    #[error(transparent)]
    Transcript(#[from] CanonicalTranscriptFoldError),
}

impl TranscriptFileWriter {
    /// Returns the exclusive start of the work done away from this provider. A switch before
    /// the first conversation has no history to resume and needs the whole transcript.
    pub(crate) async fn last_move_from(
        &self,
        session_id: SessionId,
        agent_id: AgentId,
        provider: ProviderId,
    ) -> Result<Option<i64>, HandOverBriefComposeError> {
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        self.reads
            .read(ReadLength::Short, move |connection| {
                // The switch commits after the new provider takes its first turn. Include
                // that run, even when a helper also started before the settlement landed.
                let query = format!(
                    "SELECT MAX(queued.sequence) - 1 FROM session_events AS queued
                      WHERE queued.session_id = @session_id AND queued.type = @queued
                        AND json_extract(queued.payload, '$.agentId') = @agent_id
                        AND {readable_run}
                        AND queued.sequence < (
                           SELECT MAX(changed.sequence) FROM session_events AS changed
                            WHERE changed.session_id = @session_id AND changed.type = @changed
                              AND json_extract(changed.payload, '$.agentId') = @agent_id
                              AND json_extract(changed.payload, '$.from.providerName') = @provider
                              AND json_extract(changed.payload, '$.to.providerName') <> @provider
                              AND json_extract(changed.payload, '$.continuity') = 'brief'
                              AND {readable_change})",
                    readable_run = readable_event_sql("queued"),
                    readable_change = readable_event_sql("changed"),
                );
                Ok(connection.query_row(
                    &query,
                    named_params! {
                        "@session_id": session_id.text().as_str(),
                        "@agent_id": agent_id.text().as_str(),
                        "@provider": provider.as_str(),
                        "@changed": SessionEventType::AgentProviderBindingChanged.as_str(),
                        "@queued": SessionEventType::AgentRunQueued.as_str(),
                        "@read_bound": bound,
                    },
                    |row| row.get(0),
                )?)
            })
            .await
    }
}

/// Publish a new transcript only after all the brief's inputs and its destination
/// have been verified. A published snapshot belongs to the session until purge,
/// including when the recipient's first turn has an uncertain outcome.
pub(crate) async fn export_hand_over_brief(
    driver: &dyn ProviderDriver,
    writer: &TranscriptFileWriter,
    params: ExportHandoverBriefParams,
    after_sequence: Option<i64>,
    git: &GitRunner,
    target: &ProviderDescriptor,
    window: u64,
) -> Result<ComposedBrief, HandOverBriefExportError> {
    let session_id = params.session_id;
    let summary = driver.export_handover_brief(params).await?;
    let export_name = random_hex(EXPORT_NAME_BYTES).map_err(HandOverBriefExportError::FileName)?;
    let name = format!("{HAND_OVER_TRANSCRIPT_FILE_STEM}-{export_name}.txt");
    let export = HandOverBriefExport {
        summary,
        transcript_file: writer.file_path(&session_id, &name),
    };
    let (brief, copies) = compose_hand_over_brief(
        writer,
        git,
        session_id,
        &export,
        target,
        window,
        after_sequence,
    )
    .await?;
    writer
        .write_file(session_id, session_id, &name, after_sequence, copies)
        .await?;
    Ok(brief)
}

// The prepared path is resolved on the receiving disk. No file is written on this path.
async fn compose_hand_over_brief(
    writer: &TranscriptFileWriter,
    git: &GitRunner,
    session_id: SessionId,
    export: &HandOverBriefExport,
    target: &ProviderDescriptor,
    target_context_window_tokens: u64,
    after_sequence: Option<i64>,
) -> Result<(ComposedBrief, KeyReadHold<'static, SessionId>), HandOverBriefComposeError> {
    let working = writer
        .reads
        .read(ReadLength::Short, move |connection| {
            Ok::<_, HandOverBriefComposeError>(read_working_folder(connection, &session_id)?)
        })
        .await?;
    let folder = working
        .working_folder
        .as_deref()
        .ok_or(HandOverBriefComposeError::NoWorkingFolder)?;
    let repository = working
        .repository
        .as_ref()
        .ok_or(HandOverBriefComposeError::NoWorkingFolder)?;
    let place = working.place.as_ref();
    let source = if repository.is_project() {
        Some(
            CheckoutSource::project(git, &writer.reads, &working)
                .await?
                .ok_or(HandOverBriefComposeError::NoWorkingFolder)?,
        )
    } else {
        None
    };
    let transcript_file = transcript_path(
        &writer.data_folder,
        &export.transcript_file,
        git.spawner(),
        target,
        place,
    )
    .await
    .map_err(TranscriptPathError)?;
    let git_changes;
    let plain_changes;
    let (branch, status, diff) = match repository.vcs_type {
        VcsType::Git => {
            git_changes = read_git_changes(git, place, folder).await?;
            let (branch, status, diff) = &git_changes;
            let diff = match diff {
                Some(output) => {
                    let (stat, patch) = split_stat_and_patch(output);
                    WorkingDiff::AgainstHead { stat, patch }
                }
                None => WorkingDiff::NoCommitYet,
            };
            (branch.as_str(), status.as_str(), diff)
        }
        VcsType::None => {
            let capture = PlainCapture {
                session_id,
                lineage_id: repository.lineage_id,
            };
            plain_changes = plain::read(
                git,
                place,
                repository.checkout(),
                &writer.data_folder,
                capture,
            )
            .await;
            let diff = match &plain_changes {
                Ok(changes) => WorkingDiff::SinceStart {
                    stat: &changes.stat,
                    patch: changes.patch.as_deref(),
                },
                Err(error) => {
                    tracing::warn!(
                        %session_id,
                        error = error as &(dyn std::error::Error + 'static),
                        "the session-start comparison was unavailable for hand-over"
                    );
                    WorkingDiff::ComparisonUnavailable
                }
            };
            ("", "", diff)
        }
    };
    if let Some(source) = source {
        source
            .require_selection(git, &writer.reads, &working)
            .await?;
    }
    // Purge shares this order. Finish all provider and checkout calls first, then
    // recheck the session's folder and keep the hold through local publication.
    let copies = COPIES_LOCK.read(session_id).await;
    let summary = export.summary.summary.clone();
    let read_damaged_from_sequence = Arc::clone(&writer.read_damaged_from_sequence);
    let history = writer
        .reads
        .read(ReadLength::Long, move |connection| {
            if read_working_folder(connection, &session_id)? != working {
                return Err(HandOverBriefComposeError::NoWorkingFolder);
            }
            let mut history = BriefHistory::new(summary);
            stream_conversation(
                connection,
                &*read_damaged_from_sequence,
                &session_id,
                after_sequence,
                &mut history,
            )
            .map_err(|failure| match failure {
                SessionTranscriptError::Fold(failure) => {
                    HandOverBriefComposeError::Transcript(failure)
                }
                SessionTranscriptError::Sink(never) => match never {},
            })?;
            Ok::<_, HandOverBriefComposeError>(history)
        })
        .await?;
    let parts = BriefFrameParts {
        coverage: match after_sequence {
            None => BriefCoverage::WholeConversation,
            Some(_) => BriefCoverage::SinceLastTurn,
        },
        summary: &export.summary.summary,
        summary_losses: &export.summary.declared_losses,
        branch,
        status,
        diff,
        transcript_file: &transcript_file,
    };
    Ok((
        BriefFrame::for_context_window(target_context_window_tokens).render(&parts, history),
        copies,
    ))
}

async fn read_git_changes(
    git: &GitRunner,
    place: Option<&Place>,
    folder: &Path,
) -> Result<(String, String, Option<String>), HandOverBriefComposeError> {
    let (branch, status, diff) = tokio::join!(
        git.run(
            place,
            GitCall::read(background_read(folder, &["branch", "--show-current"]))
        ),
        git.run(
            place,
            GitCall::live_index_read(folder, &["status", "--short"])
        ),
        // The counts and the patch in one read, so a diff past the budget costs no second one.
        git.run(
            place,
            GitCall::live_index_read(folder, &["diff", "HEAD", "--stat", "--patch"])
        ),
    );
    let branch = output_text(&branch.map_err(HandOverBriefComposeError::Git)?);
    let status = output_text(&status.map_err(HandOverBriefComposeError::Git)?);
    let diff = match diff {
        Ok(output) => Some(output_text(&output)),
        // A repository with no commit has no HEAD to diff against; any other failure stands.
        Err(failure @ GitError::Exited { .. }) => {
            let head = GitCall::read(background_read(
                folder,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
            ));
            match git.run(place, head).await {
                Err(GitError::Exited { .. }) => None,
                Ok(_) => return Err(HandOverBriefComposeError::Git(failure)),
                Err(other) => return Err(HandOverBriefComposeError::Git(other)),
            }
        }
        Err(failure) => return Err(HandOverBriefComposeError::Git(failure)),
    };

    Ok((branch, status, diff))
}

// What git printed, as text.
fn output_text(output: &GitOutput) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

// `git diff --stat --patch`'s output cut into its per-file counts and its patch, which starts at
// its first `diff --git` line; a count line starts with a space, so it never reads as one.
fn split_stat_and_patch(output: &str) -> (&str, &str) {
    match output.find("\ndiff --git ") {
        Some(end) => (&output[..end], &output[end + 1..]),
        None => (output, ""),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use futures::FutureExt as _;
    use rusqlite::{Connection, params};
    use serde_json::{Map, json};
    use sidekicks_artifact::schema::ARTIFACT_STATEMENT_CAPACITY;
    use sidekicks_contracts::agent::definition::AgentId;
    use sidekicks_contracts::agent::definition::binding::ProviderToken;
    use sidekicks_contracts::provider::driver::declared_loss::DeclaredLossKind;
    use sidekicks_contracts::repo::mount::{ExecutionMode, WorkspaceState};
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::controls::methods::SessionMode;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::record::Record;
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::session_control::{
        DriverHandoverBriefResult, ExportHandoverBriefParams, HandoverSummaryKind,
        ResumeSessionParams,
    };
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_provider::driver::test_registry::{first_provider, new_run_id, second_provider};
    use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
    use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
    use sidekicks_session::agents::projection::test_fixture::binding;
    use sidekicks_session::checkpoints::copies::COPIES_LOCK;
    use sidekicks_store::data_folder::session_storage_folder;
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::events::test_log::{AT, SessionTestLog};
    use sidekicks_workspace::git::process::test_git_runner;
    use sidekicks_workspace::git::process::test_repository::{
        commit_empty, git_in, make_test_repository,
    };
    use sidekicks_workspace::test_rows::{PARENT_ROWS_AT, project_and_mount_rows};

    use super::{
        HAND_OVER_TRANSCRIPT_FILE_STEM, HandOverBriefExport, compose_hand_over_brief,
        export_hand_over_brief,
    };
    use crate::hand_over::TranscriptFileWriter;

    fn export_params(session_id: SessionId) -> ExportHandoverBriefParams {
        ExportHandoverBriefParams {
            session_id,
            binding_id: mint_runtime_binding_id(),
            resume: ResumeSessionParams {
                planning_transcript: None,
                admission: None,
                session_id,
                binding_id: mint_runtime_binding_id(),
                agent_id: AgentId::new(&mint_uuid_v7().to_string())
                    .expect("a minted UUID is an agent id"),
                resume_handle: "conversation".to_owned(),
                model: ProviderToken::new("opus".to_owned()).expect("the model fits"),
                larger_window: None,
                runtime_metadata: Map::new(),
                mode: SessionMode::Build,
                execution_posture: None,
                output_speed: None,
                effort: None,
                options: Vec::new(),
                row_values: Record::default(),
                callback_tools: None,
                subagent_policy: None,
                auto_compact_percent: None,
                tool_servers: None,
                agent_pack: Vec::new(),
                agent_settings: None,
                output_schema: None,
                provider_account_id: test_provider_account_id(),
                on_mcp_server_status: None,
                kept_schedules: Vec::new(),
                live_runs: Vec::new(),
                held_run_continue: None,
            },
        }
    }

    // Killed by the file written inside the brief's projection, or anywhere but the session's own
    // storage folder, and by a second export that points at the first's file.
    #[tokio::test]
    async fn the_transcript_file_lands_beside_the_brief_in_the_sessions_storage() {
        let log = SessionTestLog::new(crate::daemon::schema::schema_parts());
        insert_session_row(&log.writer, log.session_id.text().as_str(), None, None);
        let git = test_git_runner();
        let scratch = tempfile::tempdir().expect("the scratch folder is made");
        let repository = make_test_repository(&git, scratch.path(), "app").await;
        store_repository(&log.writer, log.session_id, &repository);
        log.run_queued(log.run_id, None);
        log.reply("m1", None, "Here is the plan.");
        let data_folder = tempfile::tempdir().expect("the data folder is made");
        let writer = TranscriptFileWriter::new(
            Arc::new(DatabaseReadPool::new(
                log.database.path(),
                ARTIFACT_STATEMENT_CAPACITY,
            )),
            Arc::new(|_: &SessionId| None),
            data_folder.path().to_path_buf(),
        );
        let summary = DriverHandoverBriefResult {
            summary: "1. The goal of this work.".to_owned(),
            kind: HandoverSummaryKind::Template,
            declared_losses: vec![DeclaredLossKind::ConversationHistorySummarized],
        };
        let mut driver = MockProviderDriver::new();
        let session_id = log.session_id;
        let answered = summary.clone();
        driver
            .expect_export_handover_brief()
            .withf(move |params| params.session_id == session_id)
            .times(2)
            .returning(move |_params| futures::future::ready(Ok(answered.clone())).boxed());

        let first = export_hand_over_brief(
            &driver,
            &writer,
            export_params(session_id),
            None,
            &git,
            STAND_IN_PROVIDERS[0],
            200_000,
        )
        .await
        .expect("the brief exports");
        let second = export_hand_over_brief(
            &driver,
            &writer,
            export_params(session_id),
            None,
            &git,
            STAND_IN_PROVIDERS[0],
            200_000,
        )
        .await
        .expect("a second brief exports");

        assert!(first.text.contains(&summary.summary));
        assert!(second.text.contains(&summary.summary));
        let storage = session_storage_folder(data_folder.path(), &session_id);
        let files: Vec<_> = fs::read_dir(storage).expect("the storage reads").collect();
        assert_eq!(files.len(), 2);
        for entry in files {
            let file = entry.expect("the file reads");
            let path = file.path();
            let pointer = path.to_string_lossy();
            assert_ne!(
                first.text.contains(pointer.as_ref()),
                second.text.contains(pointer.as_ref())
            );
            assert!(
                file.file_name()
                    .to_string_lossy()
                    .starts_with(HAND_OVER_TRANSCRIPT_FILE_STEM)
            );
            assert_eq!(
                fs::read_to_string(path).expect("the file reads"),
                "[agent \u{b7} run 1]\nHere is the plan.\n"
            );
        }
    }

    fn queue_run(log: &SessionTestLog, agent_id: AgentId, run_id: RunId) {
        log.write(
            json!({ "type": "agent.run.queued", "payload": {
                "sessionId": log.session_id,
                "runId": run_id,
                "runVersion": 0,
                "newState": "queued",
                "agentId": agent_id,
                "admittedProviderAccountId": "account-1",
            }}),
            None,
        );
    }

    fn read_call(log: &SessionTestLog, run_id: RunId, tool_call_id: &str) {
        for (event_type, body) in [
            ("agent.toolCall.invoked", "{\"path\":\"a.txt\"}"),
            ("agent.toolCall.completed", "file text"),
        ] {
            log.write(
                json!({ "type": event_type, "payload": {
                    "sessionId": log.session_id,
                    "runId": run_id,
                    "toolName": "read",
                    "toolCallId": tool_call_id,
                }}),
                Some(body),
            );
        }
    }

    fn message(
        log: &SessionTestLog,
        sent_to: RunId,
        target: RunId,
        state: &str,
        words: &str,
    ) -> String {
        let id = mint_uuid_v7().to_string();
        log.writer
            .execute(
                "INSERT INTO queue_items (id, session_id, state, target_run_id, payload,
                                          position, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?6)",
                params![
                    id,
                    log.session_id.text().as_str(),
                    state,
                    target.text().as_str(),
                    json!({ "kind": "message", "content": words }).to_string(),
                    AT,
                ],
            )
            .expect("the queue holds the message");
        let (sequence, _) = log.write(
            json!({ "type": "user.message.sent", "payload": {
                "sessionId": log.session_id,
                "queueItemId": id,
                "runId": sent_to,
                "actor": "person",
                "message": words,
                "firstWords": words,
            }}),
            None,
        );
        log.writer
            .execute(
                "UPDATE session_events SET correlation_id = ?1 WHERE sequence = ?2",
                params![id, sequence],
            )
            .expect("the send carries the queue item id");
        id
    }

    /// Binds a session to a local repository so the composer reads the branch and changes.
    pub(crate) fn store_repository(
        connection: &Connection,
        session_id: SessionId,
        repository: &Path,
    ) {
        let mount_id = mint_uuid_v7().to_string();
        for row in project_and_mount_rows(&mount_id, None) {
            connection
                .execute_batch(&row)
                .expect("the project and its mount are stored");
        }
        let repository =
            sidekicks_platforms::real_path(repository).expect("the repository resolves");
        connection
            .execute(
                "UPDATE repo_mounts SET local_path = ?1, canonical_root = ?1,
             metadata = json_object('commonDir', ?2) WHERE id = ?3",
                params![
                    repository.to_string_lossy(),
                    repository.join(".git").to_string_lossy(),
                    mount_id
                ],
            )
            .expect("the mount points at the repository");
        connection
            .execute(
                "INSERT INTO workspaces (id, session_id, repo_mount_id, execution_mode, fs_root, \
                 state, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
                params![
                    mint_uuid_v7().to_string(),
                    session_id.text().as_str(),
                    mount_id,
                    <&'static str>::from(ExecutionMode::BoundRoot),
                    repository.to_str().expect("the repository's path is text"),
                    <&'static str>::from(WorkspaceState::Ready),
                    PARENT_ROWS_AT,
                ],
            )
            .expect("the workspace is stored");
    }

    // The return brief carries the new provider's only turn, even when the person's message
    // moved from the previous run. The next opening goes under the brief, outside history.
    #[tokio::test]
    async fn the_return_brief_carries_the_folders_changes_and_the_first_turn_away() {
        let log = SessionTestLog::new(crate::daemon::schema::schema_parts());
        insert_session_row(&log.writer, log.session_id.text().as_str(), None, None);
        let git = test_git_runner();
        let scratch = tempfile::tempdir().expect("the scratch folder is made");
        let repository = make_test_repository(&git, scratch.path(), "app").await;
        fs::write(repository.join("a.txt"), "one\n").expect("the file is written");
        git_in(&git, &repository, &["add", "a.txt"]).await;
        commit_empty(&git, &repository, "add a.txt").await;
        fs::write(repository.join("a.txt"), "two\n").expect("the file is changed");
        store_repository(&log.writer, log.session_id, &repository);
        let lead = AgentId::new(&mint_uuid_v7().to_string()).expect("an agent id");
        let away = new_run_id();
        let returning = new_run_id();
        queue_run(&log, lead, log.run_id);
        read_call(&log, log.run_id, "call-before");
        log.reply("m1", None, "Done before the move.");
        let opening = message(&log, log.run_id, away, "admitted", "Keep the old key.");
        queue_run(&log, lead, away);
        log.write(
            json!({ "type": "user.message.moved", "payload": {
                "sessionId": log.session_id,
                "queueItemId": opening,
                "runId": away,
            }}),
            None,
        );
        log.run_queued(new_run_id(), Some(away));
        log.write(
            json!({ "type": "agent.providerBinding.changed", "payload": {
                "sessionId": log.session_id,
                "agentId": lead,
                "actor": "device-1",
                "switchId": mint_uuid_v7().to_string(),
                "from": binding(first_provider().as_str(), "first"),
                "to": binding(second_provider().as_str(), "second"),
                "source": "selection",
                "continuity": "brief",
                "declaredLosses": ["conversationHistorySummarized", "providerPrivateReasoning"],
                "landedProviderAccountId": "account-1",
            }}),
            None,
        );
        read_call(&log, away, "call-after");
        log.piece(
            "agent.message.sent",
            away,
            "m2",
            None,
            "I kept strictKeys.",
            AT,
        );
        queue_run(&log, lead, returning);
        message(&log, returning, returning, "canceled", "Withdrawn opening.");
        message(&log, returning, returning, "queued", "Check the result.");
        let data_folder = tempfile::tempdir().expect("the data folder is made");
        let writer = TranscriptFileWriter::new(
            Arc::new(DatabaseReadPool::new(
                log.database.path(),
                ARTIFACT_STATEMENT_CAPACITY,
            )),
            Arc::new(|_: &SessionId| None),
            data_folder.path().to_path_buf(),
        );
        let export = HandOverBriefExport {
            summary: DriverHandoverBriefResult {
                summary: "1. The goal of this work.".to_owned(),
                kind: HandoverSummaryKind::Template,
                declared_losses: vec![DeclaredLossKind::ConversationHistorySummarized],
            },
            transcript_file: PathBuf::from("/data/sessions/s/hand-over-transcript-1.txt"),
        };

        let target = STAND_IN_PROVIDERS[0];
        let (whole, _) = compose_hand_over_brief(
            &writer,
            &git,
            log.session_id,
            &export,
            target,
            200_000,
            None,
        )
        .await
        .expect("the brief composes");
        let start = writer
            .last_move_from(log.session_id, lead, first_provider())
            .await
            .expect("the move reads");
        let path = writer
            .write_file(
                log.session_id,
                log.session_id,
                "return.txt",
                start,
                COPIES_LOCK.read(log.session_id).await,
            )
            .await
            .expect("the return transcript exports");
        let transcript = fs::read_to_string(&path).expect("the transcript reads");
        let (since, _) = compose_hand_over_brief(
            &writer,
            &git,
            log.session_id,
            &export,
            target,
            200_000,
            start,
        )
        .await
        .expect("the brief composes");

        for text in [&whole.text, &since.text, &transcript] {
            assert_eq!(text.matches("Keep the old key.").count(), 1, "{text}");
            assert_eq!(text.matches("I kept strictKeys.").count(), 1, "{text}");
            assert!(!text.contains("Withdrawn opening."), "{text}");
            assert!(!text.contains("Check the result."), "{text}");
        }
        assert!(!since.text.contains("Done before the move."));
        assert!(!transcript.contains("Done before the move."));
        assert!(whole.text.contains("Branch: `main`"), "{}", whole.text);
        assert!(
            whole.text.contains("`git status --short`:\n\n M a.txt"),
            "{}",
            whole.text
        );
        assert!(whole.text.contains("-one\n+two"), "{}", whole.text);
        assert!(
            whole
                .text
                .contains("one plain file at `/data/sessions/s/hand-over-transcript-1.txt`")
        );
        assert!(
            since
                .text
                .starts_with("This conversation went on elsewhere since your last turn")
        );
        assert_eq!(
            steps_of(&whole.text),
            "- read: {\"path\":\"a.txt\"} \u{2192} succeeded\n\
             - read: {\"path\":\"a.txt\"} \u{2192} succeeded"
        );
        assert_eq!(
            steps_of(&since.text),
            "- read: {\"path\":\"a.txt\"} \u{2192} succeeded"
        );
    }

    // A brief's section 3, its step lines.
    fn steps_of(text: &str) -> &str {
        text.split("## 3. Every earlier step, one line each, with its output left out")
            .nth(1)
            .and_then(|rest| rest.split("## 4.").next())
            .expect("the steps section is there")
            .trim()
    }
}
