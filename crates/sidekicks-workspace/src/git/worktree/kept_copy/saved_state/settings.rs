//! Git reads format extensions from the common config alone. Ordinary
//! settings such as LFS storage follow includes and per-worktree settings.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_platforms::path_from_program_output;
use sidekicks_std::settle_all::settle_all;

use super::SavedStateError;
use crate::git::process::{CONFIG_UNSET_EXIT_CODE, GitCall, GitError, GitRunner};
use crate::git::worktree::reads::LINKED_RECORDS_FOLDER_NAME;
use crate::git::worktree::tree_records::ownership::REPOSITORY_CONFIG;

/// The LFS store and the repository's chosen ref backend.
pub(in crate::git::worktree) struct RepositoryStoreSettings {
    pub(in crate::git::worktree) lfs: PathBuf,
    pub(in crate::git::worktree) refs: RefStore,
}

/// The shared store and the location of its per-worktree refs.
pub(in crate::git::worktree) struct RefStore {
    pub(in crate::git::worktree) reftable: bool,
    pub(in crate::git::worktree) payload: Option<RefStorePayload>,
}

/// The extension's literal payload and the directory it names.
pub(in crate::git::worktree) struct RefStorePayload {
    text: String,
    pub(in crate::git::worktree) folder: PathBuf,
}

/// Direct Git to this repository even when its main checkout has moved.
pub(in crate::git::worktree) fn in_repository(common: &Path, args: &[&str]) -> Vec<OsString> {
    let mut command = vec![OsString::from("--git-dir"), common.into()];
    command.extend(args.iter().map(OsString::from));
    command
}

/// Which file set Git reads for this setting.
pub(in crate::git::worktree) enum Config<'a> {
    /// Only the repository format file, without includes.
    Format(&'a Path),
    /// The merged settings for this checkout.
    Effective { tree: &'a Path, record: &'a Path },
}

impl Config<'_> {
    /// Pin the repository independently of any pointer in the checkout.
    pub(in crate::git::worktree) fn arguments(self) -> Vec<OsString> {
        match self {
            Self::Format(common) => {
                let mut args = in_repository(common, &["config", "--no-includes", "--file"]);
                args.push(common.join(REPOSITORY_CONFIG).into());
                args
            }
            Self::Effective { tree, record } => {
                let mut args = in_repository(record, &["--no-optional-locks", "--work-tree"]);
                args.push(tree.into());
                args.extend(["config", "--includes"].map(OsString::from));
                args
            }
        }
    }

    /// Read one setting using Git's last-value and optional boolean conversion.
    /// Preserve embedded line breaks. Propagate malformed values and read errors.
    pub(in crate::git::worktree) async fn read(
        self,
        git: &GitRunner,
        place: Option<&Place>,
        key: &str,
        boolean: bool,
    ) -> Result<Option<Vec<u8>>, GitError> {
        let mut args = self.arguments();
        if boolean {
            args.push("--type=bool".into());
        }
        args.extend(["-z", "--get", key].map(OsString::from));
        match git.run(place, GitCall::read(args)).await {
            Ok(output) => {
                let mut value = output.stdout;
                if value.pop() != Some(0) {
                    return Err(GitError::Read(std::io::ErrorKind::InvalidData.into()));
                }
                Ok(Some(value))
            }
            Err(error) if error.exit_code() == Some(CONFIG_UNSET_EXIT_CODE) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl RepositoryStoreSettings {
    /// Resolve both stores for the selected repository. Fail on an invalid
    /// configured location, an unexpected backend or a Git read error.
    pub(in crate::git::worktree) async fn read(
        git: &GitRunner,
        place: Option<&Place>,
        tree: &Path,
        common: &Path,
        record: &Path,
    ) -> Result<Self, SavedStateError> {
        let (lfs, storage) = settle_all(
            tokio::join!(
                Config::Effective { tree, record }.read(git, place, "lfs.storage", false),
                Config::Format(common).read(git, place, "extensions.refStorage", false)
            ),
            "reading the repository stores",
        )?;
        let lfs = match lfs {
            Some(path) => {
                common.join(path_from_program_output(path).map_err(SavedStateError::PathText)?)
            }
            None => common.join("lfs"),
        };
        Ok(Self {
            lfs,
            refs: RefStore::parse(common, storage)?,
        })
    }
}

impl RefStore {
    /// Resolve the store again for interrupted cleanup. No checkout is needed.
    pub(in crate::git::worktree) async fn read(
        git: &GitRunner,
        place: Option<&Place>,
        common: &Path,
    ) -> Result<Self, SavedStateError> {
        let storage = Config::Format(common)
            .read(git, place, "extensions.refStorage", false)
            .await?;
        Self::parse(common, storage)
    }

    fn parse(common: &Path, storage: Option<Vec<u8>>) -> Result<Self, SavedStateError> {
        let storage = storage
            .map(String::from_utf8)
            .transpose()
            .map_err(SavedStateError::RefStorageText)?;
        let text = storage.as_deref().unwrap_or("files");
        let (format, payload) = text.split_once("://").unwrap_or((text, ""));
        let reftable = match format {
            "files" => false,
            "reftable" => true,
            _ => {
                return Err(SavedStateError::Unexpected(
                    "Git names an unknown ref storage format",
                ));
            }
        };
        Ok(Self {
            reftable,
            payload: (!payload.is_empty()).then(|| RefStorePayload::resolve(payload, common)),
        })
    }
}

impl RefStorePayload {
    /// The payload `text` as a config writes it, a relative one resolved against the git common
    /// folder `common_folder`, as git resolves it.
    pub(in crate::git::worktree) fn resolve(text: &str, common_folder: &Path) -> Self {
        Self {
            text: text.to_owned(),
            folder: common_folder.join(text),
        }
    }

    /// The folder holding the refs of the tree whose record is named `record_name`.
    pub(in crate::git::worktree) fn tree_refs_folder(&self, record_name: &str) -> PathBuf {
        self.folder
            .join(LINKED_RECORDS_FOLDER_NAME)
            .join(record_name)
    }

    // The `refs/heads` stub's line in the record named `record_name`, as git writes it, with the
    // payload as the config writes it.
    pub(super) fn heads_stub(&self, record_name: &str) -> String {
        format!(
            "this worktree stores references in {}/{LINKED_RECORDS_FOLDER_NAME}/{record_name}\n",
            self.text
        )
    }
}
