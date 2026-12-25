//! The purge of Claude Code's own copy of a session's conversations, from the home each one is
//! kept in: the conversations of one home are deleted together, every home is tried, and the homes
//! that failed are returned together after. Claude Code's own delete removes each conversation's
//! file; the daemon removes what Claude Code keeps beside it and what that delete leaves.

use std::collections::HashSet;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::PurgeSessionParams;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::settle_all::{SettleFailures, settle_all};

use crate::agent_sdk::call::{AgentSdkReady, AgentSdkReadyError, AgentSdkRunError};
use crate::agent_sdk::delete::{ClaudeConversationDelete, delete_claude_conversations};
use crate::lifecycle::internal;
use crate::session::conversation_file::plans::{
    ClaudeConversationPlans, read_claude_conversation_plans,
};
use crate::session::conversation_file::{
    ClaudeConversationFolders, delete_claude_side_files, list_claude_conversation_files,
};
use crate::session::conversation_home::{
    check_local_home, claude_conversation_home_metadata, read_claude_conversation_home,
};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;

/// What every home's purge runs with.
pub(crate) struct ClaudePurgePlace<'a> {
    /// Private storage on the disk holding the conversations.
    pub(crate) data_folder: &'a Path,
    /// The providers' scratch folder, which holds each home's scratch folder.
    pub(crate) provider_scratch_folder: &'a Path,
    /// The thread Claude Code's delete is started from.
    pub(crate) spawner: &'a Spawner,
    /// The environment Claude Code's delete runs in.
    pub(crate) environment: &'a [(String, String)],
}

/// Why the conversations of one home were not deleted, named by the account a conversation in it
/// ran on.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudePurgeError {
    /// The configuration home of the account could not be resolved.
    #[error(
        "resolving the Claude Code home of account {} failed",
        .provider_account_id.as_str()
    )]
    HomeUnresolved {
        /// The account.
        provider_account_id: ProviderAccountId,
        /// Why.
        #[source]
        source: io::Error,
    },
    /// Claude Code's files of the home's conversations could not all be read or removed.
    #[error(
        "deleting the Claude Code conversations of account {} failed",
        .provider_account_id.as_str()
    )]
    Delete {
        /// The account.
        provider_account_id: ProviderAccountId,
        /// The first read or removal that failed.
        #[source]
        source: io::Error,
    },
    /// Claude Code's own delete could not be run.
    #[error(
        "Claude Code's delete of the conversations of account {} could not run",
        .provider_account_id.as_str()
    )]
    DeleteUnready {
        /// The account.
        provider_account_id: ProviderAccountId,
        /// Why bun or the Agent SDK was not ready.
        #[source]
        source: AgentSdkReadyError,
    },
    /// Claude Code's own delete did not finish: its run never started or passed its deadline, or
    /// the SDK refused, in its words.
    #[error(
        "Claude Code's delete of the conversations of account {} failed",
        .provider_account_id.as_str()
    )]
    DeleteFailed {
        /// The account.
        provider_account_id: ProviderAccountId,
        /// The run's failure or the SDK's refusal.
        #[source]
        source: AgentSdkRunError,
    },
}

// The conversations kept in one home: the account the first of them ran on, which names the home
// in a failure, and Claude Code's ids for them.
struct ClaudeHomeConversations<'a> {
    home: PathBuf,
    provider_account_id: ProviderAccountId,
    handles: Vec<&'a str>,
}

impl ClaudeSpawnSources {
    /// Authorize each home on the host before dispatching a purge, even when the conversation
    /// lives on another disk. A bad entry cannot prevent cleanup of the remaining homes.
    pub(crate) async fn purge_homes(
        &self,
        mut params: PurgeSessionParams,
    ) -> Result<(), DriverError> {
        let guest = match sidekicks_workspace::wsl::distribution_place(params.place.as_ref()) {
            Some(place) => Some(
                sidekicks_provider::wsl::account_guest(
                    &self.spawner,
                    &self.command_search,
                    &crate::DESCRIPTOR,
                    place,
                    None,
                )
                .await?,
            ),
            None => None,
        };
        let mut outcomes = Vec::new();
        let mut checked = HashSet::new();
        for mut conversation in std::mem::take(&mut params.conversations) {
            let account = &conversation.provider_account_id;
            let result = async {
                let recorded = read_claude_conversation_home(&conversation.runtime_metadata)
                    .map_err(internal)?;
                let home = match recorded {
                    Some(home) => home,
                    None => self.bound_home(account, guest.as_deref())?,
                };
                if !checked.contains(home.as_os_str()) {
                    self.check_conversation_home(&home, guest.as_deref())
                        .await?;
                    checked.insert(home.as_os_str().to_owned());
                }
                // Bind even an implicit home to the exact disk checked above.
                conversation
                    .runtime_metadata
                    .extend(claude_conversation_home_metadata(&home));
                Ok::<_, DriverError>(())
            }
            .await;
            match result {
                Ok(()) => params.conversations.push(conversation),
                Err(error) => outcomes.push(Err(error)),
            }
        }
        if !params.conversations.is_empty() {
            outcomes.push(self.delete_checked_homes(params, guest.as_deref()).await);
        }
        settle_all(outcomes, "deleting the session's Claude Code conversations")
            .map(drop)
            .map_err(internal)
    }

    async fn delete_checked_homes(
        &self,
        params: PurgeSessionParams,
        guest: Option<&GuestHome>,
    ) -> Result<(), DriverError> {
        if let Some(guest) = guest {
            return crate::session::distribution::Request::Purge(params)
                .send(&self.spawner, guest)
                .await;
        }
        let environment = self.environment_without_home(&[], &[])?;
        let place = ClaudePurgePlace {
            data_folder: &self.data_folder,
            provider_scratch_folder: &self.provider_scratch_folder,
            spawner: &self.spawner,
            environment: &environment,
        };
        purge_claude_conversations(&params, &place, || self.agent_sdk.ready_for_delete())
            .await
            .map_err(internal)
    }
}

/// Deletes every file Claude Code keeps for each of the session's conversations from the home that
/// holds it, as authorized by the daemon. The service on this disk checks the folder again
/// before deletion. Every home is tried and every failure returned.
pub(crate) async fn purge_claude_conversations<ReadySdk, SdkReadiness>(
    params: &PurgeSessionParams,
    place: &ClaudePurgePlace<'_>,
    ready_sdk: ReadySdk,
) -> Result<(), SettleFailures<ClaudePurgeError>>
where
    ReadySdk: Fn() -> SdkReadiness,
    SdkReadiness: Future<Output = Result<AgentSdkReady, AgentSdkReadyError>>,
{
    // Each home's conversations in the order the params list them, the homes in the order first
    // met, so a fork still goes before the conversation it was forked from.
    let mut homes: Vec<ClaudeHomeConversations<'_>> = Vec::new();
    let mut outcomes = Vec::new();
    for conversation in &params.conversations {
        let account = &conversation.provider_account_id;
        let home = match read_claude_conversation_home(&conversation.runtime_metadata)
            .and_then(|home| home.ok_or_else(|| io::ErrorKind::InvalidData.into()))
        {
            Ok(home) => home,
            Err(source) => {
                outcomes.push(Err(ClaudePurgeError::HomeUnresolved {
                    provider_account_id: account.clone(),
                    source,
                }));
                continue;
            }
        };
        let handle = conversation.resume_handle.as_str();
        // Compare the exact stored spelling. Path equality folds dots and separators, which
        // cannot be allowed to inherit a different entry's successful location check.
        if let Some(kept) = homes
            .iter_mut()
            .find(|kept| kept.home.as_os_str() == home.as_os_str())
        {
            kept.handles.push(handle);
            continue;
        }
        // A missing home can still have a recorded plan or a scratch directory to clear.
        if let Err(source) = check_local_home(place.data_folder, &home).await {
            outcomes.push(Err(ClaudePurgeError::HomeUnresolved {
                provider_account_id: account.clone(),
                source,
            }));
            continue;
        }
        homes.push(ClaudeHomeConversations {
            home,
            provider_account_id: account.clone(),
            handles: vec![handle],
        });
    }
    let mut ready = None;
    for home in homes {
        let deleted = delete_home_conversations(params, place, &home, &ready_sdk, &mut ready).await;
        outcomes.push(deleted);
    }
    settle_all(outcomes, "deleting the session's Claude Code conversations")?;
    Ok(())
}

// Deletes one home's conversations: every id is checked and the project folders listed first, the
// plans read from the conversations' files, which name them for a purge that fails and runs
// again; then what Claude Code keeps beside those files goes, then the files by Claude Code's own
// delete, each id asked once for each of its non-empty files, then what that delete leaves.
async fn delete_home_conversations<ReadySdk, SdkReadiness>(
    params: &PurgeSessionParams,
    place: &ClaudePurgePlace<'_>,
    home: &ClaudeHomeConversations<'_>,
    ready_sdk: &ReadySdk,
    ready: &mut Option<AgentSdkReady>,
) -> Result<(), ClaudePurgeError>
where
    ReadySdk: Fn() -> SdkReadiness,
    SdkReadiness: Future<Output = Result<AgentSdkReady, AgentSdkReadyError>>,
{
    let provider_account_id = || home.provider_account_id.clone();
    let delete_failed = |source| ClaudePurgeError::Delete {
        provider_account_id: provider_account_id(),
        source,
    };
    let files = list_claude_conversation_files(&home.home, &home.handles)
        .await
        .map_err(delete_failed)?;
    let mut plans = ClaudeConversationPlans::default();
    for plan_file_path in &params.plan_file_paths {
        plans.add_recorded_plan_file_path(plan_file_path);
    }
    for (_, transcript) in &files.transcripts {
        read_claude_conversation_plans(transcript, &mut plans)
            .await
            .map_err(delete_failed)?;
    }
    let has_transcripts = !files.transcripts.is_empty();
    if has_transcripts && ready.is_none() {
        let readied = ready_sdk()
            .await
            .map_err(|source| ClaudePurgeError::DeleteUnready {
                provider_account_id: provider_account_id(),
                source,
            })?;
        *ready = Some(readied);
    }
    let folders = ClaudeConversationFolders {
        config_folder: &home.home,
        provider_scratch_folder: place.provider_scratch_folder,
    };
    delete_claude_side_files(&folders, &home.handles, &plans)
        .await
        .map_err(delete_failed)?;
    if has_transcripts && let Some(ready) = ready.as_ref() {
        let delete = ClaudeConversationDelete {
            config_folder: home.home.clone(),
            environment: place.environment.to_vec(),
            conversation_ids: files.transcripts.into_iter().map(|(id, _)| id).collect(),
        };
        delete_claude_conversations(place.spawner, ready, delete)
            .await
            .map_err(|source| ClaudePurgeError::DeleteFailed {
                provider_account_id: provider_account_id(),
                source,
            })?;
    }
    for left_behind in &files.left_behind {
        sidekicks_std::file::remove_tree_awaited(left_behind)
            .await
            .map_err(delete_failed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_platforms::{
        Spawner, StandInAnswer, StandInProgram, read_recorded_arguments, write_stand_in_program,
    };
    use sidekicks_provider::account::credential_home::home_path;
    use sidekicks_provider::driver::session_control::{PurgeSessionParams, SessionConversation};
    use sidekicks_std::settle_all::SettleFailures;

    use super::{ClaudePurgeError, ClaudePurgePlace, purge_claude_conversations};
    use crate::agent_sdk::AgentSdkModule;
    use crate::agent_sdk::call::AgentSdkReady;
    use crate::session::conversation_home::claude_conversation_home_metadata;
    use crate::spawn::environment::compose_claude_scratch_folder;

    const CONVERSATION: &str = "3f1c0d4e-0000-4000-8000-000000000001";
    // A conversation whose file Claude Code left empty, which its own delete refuses.
    const EMPTY_CONVERSATION: &str = "3f1c0d4e-0000-4000-8000-000000000002";

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("the path has a folder")).expect("the folder");
        fs::write(path, text).expect("the file is written");
    }

    // Every path under `folder`, folders included, at any depth.
    fn list_paths(folder: &Path) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let mut folders = vec![folder.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).expect("the folder lists") {
                let path = entry.expect("the entry reads").path();
                if path.is_dir() {
                    folders.push(path.clone());
                }
                paths.push(path);
            }
        }
        paths
    }

    // Conversations a switch left in account A's home, which their binding names, purged three
    // times: once with an id that is no plain name, once with a file held, then whole. The
    // stand-in bun records its arguments and deletes nothing, so the non-empty transcripts it was
    // asked to delete stay. Killed by resolving the account's home in place of the binding's, by
    // a bad id or a failed removal reaching Claude Code's delete, by asking it for an empty file
    // or once per conversation rather than once per file, by a plan removed by a reported path's
    // own name, by a recorded plan or its helper's kept because no transcript names it, by an
    // empty slug naming every helper's plan, and by anything the delete leaves kept, a set-aside
    // copy among them.
    #[tokio::test]
    async fn a_purge_asks_claude_codes_delete_once_per_transcript_and_removes_the_rest_itself() {
        let folder = tempfile::tempdir().expect("a scratch folder");
        let account = ProviderAccountId::new("account-a".to_owned()).expect("an account id");
        let home = home_path(folder.path(), &account);
        let work = folder.path().join("work");
        let elsewhere = folder.path().join("elsewhere");
        let scratch = folder.path().join("scratch");
        let projects = home.join("projects");
        // A plan the daemon recorded under a name no transcript gives.
        let recorded_plan = work.join("plans").join("calm-heron.md");
        let rows = [
            json!({ "slug": "" }),
            json!({ "slug": "brave-otter" }),
            json!({ "type": "attachment", "attachment": {
                "type": "plan_file_reference",
                "planFilePath": elsewhere.join("notes.md"),
            }}),
        ]
        .map(|row| format!("{row}\n"))
        .concat();
        let transcripts = [
            projects.join("-work").join(format!("{CONVERSATION}.jsonl")),
            projects
                .join("-elsewhere")
                .join(format!("{CONVERSATION}.jsonl")),
        ];
        for transcript in &transcripts {
            write(transcript, &rows);
        }
        let held_file_history = home.join("file-history").join(CONVERSATION);
        let deleted = [
            recorded_plan.clone(),
            work.join("plans").join("calm-heron-agent-b2.md"),
            work.join("plans").join("brave-otter-agent-a1.md"),
            home.join("plans").join("brave-otter.md"),
            projects
                .join("-work")
                .join(format!("{CONVERSATION}.jsonl.superseded-1")),
            projects
                .join("-elsewhere")
                .join(format!("{CONVERSATION}.orphaned-1-x.jsonl")),
            projects
                .join("-work")
                .join(CONVERSATION)
                .join("subagents")
                .join("a.jsonl"),
            held_file_history.join("v1"),
            home.join("session-env").join(CONVERSATION).join("e"),
            home.join("debug").join(format!("{CONVERSATION}.txt")),
            home.join("uploads").join(CONVERSATION).join("a.png"),
            home.join("dev-mods").join(CONVERSATION).join("m"),
            home.join("image-cache").join(CONVERSATION).join("i"),
            compose_claude_scratch_folder(&scratch, &home)
                .join("claude-501")
                .join("-work")
                .join(CONVERSATION)
                .join("a.png"),
            home.join("tasks").join(EMPTY_CONVERSATION).join("t"),
        ];
        let kept = [
            home.join("plans").join("-agent-a1.md"),
            elsewhere.join("notes.md"),
            work.join("plans").join("other.md"),
            projects.join("-work").join("other.jsonl"),
            home.join("uploads").join("other").join("a.png"),
        ];
        for path in deleted.iter().chain(&kept) {
            write(path, "x");
        }
        let empty_transcript = projects
            .join("-work")
            .join(format!("{EMPTY_CONVERSATION}.jsonl"));
        write(&empty_transcript, "");
        let programs = tempfile::tempdir().expect("the programs folder is made");
        let record = programs.path().join("arguments");
        let bun = write_stand_in_program(
            programs.path(),
            "bun",
            &StandInProgram {
                answers_by_argument: Vec::new(),
                otherwise: StandInAnswer {
                    argument_record: Some(record.clone()),
                    ..StandInAnswer::default()
                },
                first_call_wait: None,
            },
        )
        .expect("the stand-in bun is written");
        // bun runs in the SDK's folder.
        let module = programs.path().join("sdk");
        fs::create_dir(&module).expect("the module folder is made");
        let spawner =
            Spawner::new(tokio::runtime::Handle::current()).expect("the spawner thread starts");
        let environment = [(
            "PATH".to_owned(),
            std::env::var("PATH").expect("the test runs with a search path"),
        )];
        let place = ClaudePurgePlace {
            data_folder: folder.path(),
            provider_scratch_folder: &scratch,
            spawner: &spawner,
            environment: &environment,
        };
        let params = |handles: &[&str]| PurgeSessionParams {
            place: None,
            session_id: SessionId::try_from(sidekicks_contracts::wire::id::mint_uuid_v7())
                .expect("a minted UUID is a session id"),
            conversations: handles
                .iter()
                .map(|handle| SessionConversation {
                    resume_handle: (*handle).to_owned(),
                    provider_account_id: ProviderAccountId::new("account-b".to_owned())
                        .expect("an account id fits"),
                    runtime_metadata: claude_conversation_home_metadata(&home),
                })
                .collect(),
            plan_file_paths: vec![recorded_plan.clone()],
        };
        let purge = |params: PurgeSessionParams| {
            let place = &place;
            let (bun, module) = (bun.clone(), module.clone());
            async move {
                purge_claude_conversations(&params, place, || {
                    let ready = AgentSdkReady {
                        bun: bun.clone(),
                        module: AgentSdkModule::at(module.clone()),
                    };
                    async move { Ok(ready) }
                })
                .await
            }
        };

        let refused = purge(params(&[CONVERSATION, ".."])).await;
        assert!(
            matches!(&refused, Err(SettleFailures::One(ClaudePurgeError::Delete { source, .. }))
                if source.kind() == ErrorKind::InvalidInput),
            "{refused:?}"
        );
        for path in deleted.iter().chain(&transcripts) {
            assert!(path.exists(), "{} is kept on a refused id", path.display());
        }
        // Root removes a held file, so that purge would succeed and prove nothing.
        if !sidekicks_platforms::is_superuser() {
            let held = sidekicks_platforms::UnremovableFile::create_in(&held_file_history, "held")
                .expect("a held file is made");
            let failed = purge(params(&[CONVERSATION, EMPTY_CONVERSATION])).await;
            drop(held);
            assert!(failed.is_err());
            for transcript in &transcripts {
                assert!(transcript.exists(), "a failed purge keeps the transcript");
            }
        }
        assert!(
            !record.exists(),
            "a failed purge never asks Claude Code to delete"
        );

        purge(params(&[CONVERSATION, EMPTY_CONVERSATION]))
            .await
            .expect("the purge deletes the conversations");

        for path in deleted.iter().chain([&empty_transcript]) {
            assert!(!path.exists(), "{} is left", path.display());
        }
        for path in &kept {
            assert!(path.exists(), "{} is kept", path.display());
        }
        let mut naming_the_ids: Vec<PathBuf> = list_paths(folder.path())
            .into_iter()
            .filter(|path| {
                let path = path.to_string_lossy();
                path.contains(CONVERSATION) || path.contains(EMPTY_CONVERSATION)
            })
            .collect();
        naming_the_ids.sort();
        let mut asked = transcripts.to_vec();
        asked.sort();
        assert_eq!(naming_the_ids, asked);
        let arguments = read_recorded_arguments(&record).expect("the stand-in recorded");
        let count = |wanted: &str| {
            arguments
                .iter()
                .filter(|argument| *argument == wanted)
                .count()
        };
        assert_eq!(count("--no-env-file"), 1, "one run for the home");
        assert_eq!(count(home.to_str().expect("the folder is UTF-8")), 1);
        assert_eq!(
            count(CONVERSATION),
            2,
            "the id once per non-empty transcript"
        );
        assert_eq!(count(EMPTY_CONVERSATION), 0);
    }
}
