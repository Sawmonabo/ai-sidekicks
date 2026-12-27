//! The purge of Claude Code's own copy of a session's conversations, from the home each one is
//! kept in: the conversations of one home are deleted together, every home is tried, and the homes
//! that failed are returned together. Held transcripts are removed last.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{
    FileFacts, HeldFolder, RegularFileChange, ReplacementMode, file_facts_of,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::PurgeSessionParams;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::settle_all::{SettleFailures, settle_all};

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
}

// The conversations kept in one home: the account the first of them ran on, which names the home
// in a failure, and Claude Code's ids for them.
struct ClaudeHomeConversations<'a> {
    home: PathBuf,
    provider_account_id: ProviderAccountId,
    handles: Vec<&'a str>,
    recorded: HashMap<&'a str, &'a [PathBuf]>,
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
                    sidekicks_provider::wsl::GuestTarget::Running(place),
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
                let native = &conversation.resume_handle;
                if self
                    .retains_native(&home, native, guest.as_deref(), Some(params.session_id))
                    .await?
                {
                    return Err(internal(io::Error::other(
                        "Another session still uses this Claude Code conversation.",
                    )));
                }
                self.require_unused(&home, native, guest.clone()).await?;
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
        let place = ClaudePurgePlace {
            data_folder: &self.data_folder,
            provider_scratch_folder: &self.provider_scratch_folder,
        };
        purge_claude_conversations(&params, &place)
            .await
            .map_err(internal)
    }
}

/// Deletes every file Claude Code keeps for each of the session's conversations from the home that
/// holds it, as authorized by the daemon. The service on this disk checks the folder again
/// before deletion. Every home is tried and every failure returned.
pub(crate) async fn purge_claude_conversations(
    params: &PurgeSessionParams,
    place: &ClaudePurgePlace<'_>,
) -> Result<(), SettleFailures<ClaudePurgeError>> {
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
            if !kept.handles.contains(&handle) {
                kept.handles.push(handle);
                kept.recorded.insert(handle, &conversation.plan_file_paths);
            }
            continue;
        }
        // Even a missing home can leave a scratch directory.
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
            recorded: HashMap::from([(handle, conversation.plan_file_paths.as_slice())]),
        });
    }
    for home in homes {
        let deleted = delete_home_conversations(place, &home).await;
        outcomes.push(deleted);
    }
    settle_all(outcomes, "deleting the session's Claude Code conversations")?;
    Ok(())
}

// Read through the exact selected files before removing any side files.
async fn delete_home_conversations(
    place: &ClaudePurgePlace<'_>,
    home: &ClaudeHomeConversations<'_>,
) -> Result<(), ClaudePurgeError> {
    let provider_account_id = || home.provider_account_id.clone();
    let delete_failed = |source| ClaudePurgeError::Delete {
        provider_account_id: provider_account_id(),
        source,
    };
    let files = list_claude_conversation_files(&home.home, &home.handles)
        .await
        .map_err(delete_failed)?;
    let mut transcripts = HashMap::<String, ClaudeConversationPlans>::new();
    let mut originals = Vec::new();
    for (native, transcript) in files.transcripts {
        let selected = Transcript::open(home.home.clone(), transcript)
            .await
            .map_err(delete_failed)?;
        read_claude_conversation_plans(
            selected.reader().map_err(delete_failed)?,
            &selected.path,
            &native,
            transcripts.entry(native.clone()).or_default(),
        )
        .await
        .map_err(delete_failed)?;
        originals.push(selected);
    }
    // Finish side files before any transcript goes away. On a retry, an already
    // removed transcript cannot disprove that a recorded path came from a fork.
    let mut plans = BTreeMap::new();
    for (native, transcript) in transcripts {
        transcript.collect(&home.home, home.recorded[native.as_str()], &mut plans);
    }
    for native in &home.handles {
        crate::session::conversation_file::copy::require_idle(&home.home, native)
            .await
            .map_err(delete_failed)?;
    }
    let folders = ClaudeConversationFolders {
        config_folder: &home.home,
        provider_scratch_folder: place.provider_scratch_folder,
    };
    delete_claude_side_files(&folders, &home.handles, &plans)
        .await
        .map_err(delete_failed)?;
    for left_behind in files.left_behind {
        remove_side_file(&home.home, left_behind, true)
            .await
            .map_err(delete_failed)?;
    }
    for transcript in originals {
        let native = transcript
            .path
            .file_stem()
            .and_then(|id| id.to_str())
            .ok_or_else(|| delete_failed(io::ErrorKind::InvalidData.into()))?;
        crate::session::conversation_file::copy::require_idle(&home.home, native)
            .await
            .map_err(delete_failed)?;
        run_on_blocking_thread(move || transcript.remove())
            .await
            .map_err(|error| delete_failed(error.into()))?;
    }
    Ok(())
}

struct Transcript {
    home: PathBuf,
    root: HeldFolder,
    path: PathBuf,
    parent: HeldFolder,
    file: std::fs::File,
    facts: FileFacts,
}
impl Transcript {
    async fn open(home: PathBuf, path: PathBuf) -> io::Result<Self> {
        run_on_blocking_thread(move || {
            let root = HeldFolder::open(&home)?;
            let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let parent = HeldFolder::open_stored(&home, directory)?;
            let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            let (file, facts) = parent
                .open_isolated_file(directory, Path::new(name))?
                .ok_or(io::ErrorKind::NotFound)?;
            root.require_named_entry(&home)?;
            Ok(Self {
                home,
                root,
                path,
                parent,
                file,
                facts,
            })
        })
        .await
        .map_err(io::Error::from)
    }
    fn reader(&self) -> io::Result<tokio::fs::File> {
        self.file.try_clone().map(tokio::fs::File::from_std)
    }
    fn remove(self) -> io::Result<()> {
        let directory = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        if !self
            .parent
            .remove_regular_file_while(directory, Path::new(name), &self.file, || {
                self.root.require_named_entry(&self.home)?;
                if file_facts_of(&self.file)? != self.facts {
                    return Ok(false);
                }
                if self.facts.size > 0 {
                    self.tombstones()?;
                }
                Ok(file_facts_of(&self.file)? == self.facts)
            })?
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.parent.flush(directory)
    }

    // Claude checks a mark for the file name and another for project/file.
    // Never replace the contents of a pre-existing entry under either name.
    fn tombstones(&self) -> io::Result<()> {
        let mut path = self.home.clone();
        let mut parent = HeldFolder::open(&self.home)?;
        for component in ["state", "deleted-transcripts"] {
            let next = path.join(component);
            parent = match HeldFolder::open_stored(&self.home, &next) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    parent.create_held_private_child(&path, component.as_ref())?
                }
                result => result?,
            };
            path = next;
        }
        let id = self
            .path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or(io::ErrorKind::InvalidData)?;
        let folder = self
            .path
            .parent()
            .and_then(Path::file_name)
            .and_then(|v| v.to_str())
            .ok_or(io::ErrorKind::InvalidData)?;
        for key in [id.to_owned(), format!("{folder}/{id}")] {
            let name =
                base16ct::lower::encode_string(&Sha256::digest(key.to_lowercase().as_bytes()));
            let created = parent.write_regular_file_while(
                &path,
                Path::new(&name),
                ReplacementMode::Exact(0o600),
                |_| Ok(()),
                || {
                    self.root.require_named_entry(&self.home)?;
                    Ok(RegularFileChange::Create)
                },
            )?;
            if !created
                && !parent
                    .open_isolated_file(&path, Path::new(&name))?
                    .is_some_and(|(_, facts)| facts.size == 0)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        parent.flush(&path)
    }
}

pub(super) async fn remove_side_file(
    root: &Path,
    path: PathBuf,
    folder_allowed: bool,
) -> io::Result<()> {
    let root = root.to_owned();
    run_on_blocking_thread(move || {
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = match HeldFolder::open_stored(&root, directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        let entry = match sidekicks_platforms::entry_identity(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        if folder_allowed && entry.is_folder {
            let selected = HeldFolder::open_stored(&root, &path)?;
            if selected.identity()? != entry.identity {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return selected.remove_tree(&path, None);
        }
        let name = Path::new(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        let Some((file, facts)) = parent.open_isolated_file(directory, name)? else {
            return Ok(());
        };
        if !parent.remove_regular_file_while(directory, name, &file, || {
            Ok(entry.identity == facts.identity && file_facts_of(&file)? == facts)
        })? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    })
    .await
    .map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};

    use serde_json::json;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_provider::account::credential_home::home_path;
    use sidekicks_provider::driver::session_control::{PurgeSessionParams, SessionConversation};
    use sidekicks_std::settle_all::SettleFailures;

    use super::{ClaudePurgeError, ClaudePurgePlace, purge_claude_conversations};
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

    // Delete each copy only in the recorded home. Refusal or a failed
    // side-file removal must leave every original transcript intact.
    #[tokio::test]
    async fn a_purge_removes_both_transcripts_and_their_files_in_the_original_home() {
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
            work.join("plans").join("brave-otter-agent-a1.md"),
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
        let place = ClaudePurgePlace {
            data_folder: folder.path(),
            provider_scratch_folder: &scratch,
        };
        let params = |handles: &[&str]| PurgeSessionParams {
            place: None,
            session_id: SessionId::try_from(sidekicks_contracts::wire::id::mint_uuid_v7())
                .expect("a minted UUID is a session id"),
            conversations: handles
                .iter()
                .map(|handle| SessionConversation {
                    resume_handle: (*handle).to_owned(),
                    plan_file_paths: (*handle == CONVERSATION)
                        .then(|| recorded_plan.clone())
                        .into_iter()
                        .collect(),
                    provider_account_id: ProviderAccountId::new("account-b".to_owned())
                        .expect("an account id fits"),
                    runtime_metadata: claude_conversation_home_metadata(&home),
                })
                .collect(),
        };
        let purge = |params: PurgeSessionParams| {
            let place = &place;
            async move { purge_claude_conversations(&params, place).await }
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
        purge(params(&[CONVERSATION, EMPTY_CONVERSATION]))
            .await
            .expect("the purge deletes the conversations");

        for path in deleted.iter().chain([&empty_transcript]) {
            assert!(!path.exists(), "{} is left", path.display());
        }
        for path in &kept {
            assert!(path.exists(), "{} is kept", path.display());
        }
        let naming_the_ids: Vec<PathBuf> = list_paths(folder.path())
            .into_iter()
            .filter(|path| {
                let path = path.to_string_lossy();
                path.contains(CONVERSATION) || path.contains(EMPTY_CONVERSATION)
            })
            .collect();
        assert!(naming_the_ids.is_empty(), "{naming_the_ids:?}");
    }
}
