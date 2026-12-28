//! A project grant and its rollback target one held directory and one
//! isolated entry. Never resolve a link to find where to put a grant.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_platforms::{ConditionalWrite, HeldFolder};
use sidekicks_std::file::atomic_write::write_and_flush_while;
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry;
use tokio_util::sync::CancellationToken;

use super::check::{RuleChecker, Verdict};
use super::file_holds::CodexRuleFileHold;
use super::{
    CODEX_RULE_FILE_MODE, CodexProjectRuleWrite, CodexRulesError, take_back_codex_project_rule,
};
use crate::plugins::accounts::files::CONTENT_LIMIT;

/// The folder Codex reads, rooted above both .codex and rules in a project.
pub(super) struct Directory {
    root: HeldFolder,
    base: PathBuf,
    pub(super) parent: HeldFolder,
}

impl Directory {
    /// Select a layer without walking a link or another mount beneath its root.
    pub(super) fn open(folder: &Path, project: bool) -> io::Result<Self> {
        let layer = folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let base = if project {
            layer.parent().ok_or(io::ErrorKind::InvalidInput)?
        } else {
            layer
        };
        let root = HeldFolder::open(base)?;
        let parent = HeldFolder::open_stored(base, folder)?;
        let selected = Self {
            root,
            base: base.to_owned(),
            parent,
        };
        selected.verify(folder)?;
        Ok(selected)
    }

    fn create(folder: &Path) -> io::Result<Self> {
        let layer = folder.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let base = layer.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let root = HeldFolder::open(base)?;
        root.require_named_entry(base)?;
        let child = |parent: &HeldFolder, path: &Path| {
            if let Some(existing) = HeldFolder::open_stored(base, path).none_if_missing()? {
                return Ok::<_, io::Error>(existing);
            }
            parent.create_held_child(
                path.parent().ok_or(io::ErrorKind::InvalidInput)?,
                path.file_name().ok_or(io::ErrorKind::InvalidInput)?,
            )
        };
        let settings = child(&root, layer)?;
        let parent = child(&settings, folder)?;
        let selected = Self {
            root,
            base: base.to_owned(),
            parent,
        };
        selected.verify(folder)?;
        Ok(selected)
    }

    pub(super) fn verify(&self, folder: &Path) -> io::Result<()> {
        self.root.require_named_entry(&self.base)?;
        if HeldFolder::open_stored(&self.base, folder)?.identity()? != self.parent.identity()? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.parent.require_named_entry(folder)
    }
}

pub(super) struct Destination {
    directory: Directory,
    path: PathBuf,
    previous: Option<FileSnapshot>,
}

fn changed(path: &Path, failure: Option<std::str::Utf8Error>) -> CodexRulesError {
    CodexRulesError::RevokeRefused {
        path: path.to_owned(),
        reason: "The project rule file changed.".to_owned(),
        failure,
    }
}

impl Destination {
    pub(super) async fn select(hold: &CodexRuleFileHold) -> Result<Self, CodexRulesError> {
        let path = hold.file();
        let login = hold.login.clone();
        read_within_ceiling(path, move |path| {
            if let Some(login) = login {
                login.verify()?;
            }
            let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let directory = Directory::create(folder)?;
            let previous = FileSnapshot::read_isolated(&directory.parent, path, CONTENT_LIMIT)?;
            Ok(Self {
                directory,
                path: path.to_owned(),
                previous,
            })
        })
        .await
        .map_err(|failure| CodexRulesError::CreateFolder {
            path: path.to_owned(),
            failure,
        })
    }

    pub(super) fn text(&self) -> Result<Option<&str>, CodexRulesError> {
        self.previous
            .as_ref()
            .map(|file| std::str::from_utf8(&file.bytes))
            .transpose()
            .map_err(|error| changed(&self.path, Some(error)))
    }

    pub(super) async fn write(
        self,
        hold: &CodexRuleFileHold,
        text: String,
        checker: &RuleChecker,
        home: &Path,
    ) -> Result<CodexProjectRuleWrite, CodexRulesError> {
        // Dropping the caller still cancels a queued write. Once it lands,
        // the original hold stays with the check through any rollback.
        let cancelled = CancellationToken::new();
        let _withdraw = cancelled.clone().drop_guard();
        let checker = checker.clone();
        let home = home.to_owned();
        let hold = hold.clone();
        let writing = tokio::task::spawn_blocking(move || {
            let path = hold.file();
            let folder = path.parent().ok_or_else(|| changed(path, None))?;
            let current = self.previous.as_ref();
            let parent = &self.directory.parent;
            let target = current.map_or(ConditionalWrite::Create(CODEX_RULE_FILE_MODE), |file| {
                ConditionalWrite::ReplacePreservingAccess(file.file())
            });
            let written = write_and_flush_while(
                path,
                text.as_bytes(),
                parent,
                target,
                || current.map_or(Ok(true), |file| file.matches_isolated(parent, path)),
                || {
                    self.directory.verify(folder).is_ok()
                        && hold
                            .login
                            .as_ref()
                            .is_none_or(|login| login.verify().is_ok())
                        && !cancelled.is_cancelled()
                },
            )
            .map_err(CodexRulesError::Write)?
            .ok_or_else(|| changed(path, None))?;
            Ok::<_, CodexRulesError>((
                hold,
                Grant {
                    destination: self,
                    written,
                },
            ))
        });
        tokio::spawn(async move {
            let (hold, grant) = writing.await.map_err(CodexRulesError::WorkerStopped)??;
            let verdict = checker.check(&home, hold.file(), grant.text()).await;
            let change = CodexProjectRuleWrite::Written(Arc::new(grant));
            if let Verdict::Refused(reason) = verdict {
                let rollback = take_back_codex_project_rule(&change, &hold)
                    .await
                    .err()
                    .map(Box::new);
                return Err(CodexRulesError::Unloadable {
                    path: hold.file().to_owned(),
                    reason,
                    rollback,
                });
            }
            Ok(change)
        })
        .await
        .map_err(CodexRulesError::WorkerStopped)?
    }
}

/// The original project and the actual output of this grant. A rollback
/// restores that entry only while it still contains this grant.
pub(crate) struct Grant {
    destination: Destination,
    written: FileSnapshot,
}

impl Grant {
    /// Original UTF-8 output retained by the publishing operation.
    fn text(&self) -> &str {
        std::str::from_utf8(&self.written.bytes).expect("a grant writes a string")
    }

    pub(super) async fn restore(
        self: &Arc<Self>,
        hold: &CodexRuleFileHold,
    ) -> Result<(), CodexRulesError> {
        let grant = Arc::clone(self);
        let hold = hold.clone();
        tokio::task::spawn_blocking(move || {
            let path = hold.file();
            let directory = &grant.destination.directory;
            let parent = &directory.parent;
            let folder = path.parent().ok_or_else(|| changed(path, None))?;
            let current = || grant.written.matches_isolated(parent, path);
            let ready = || path == grant.destination.path && directory.verify(folder).is_ok();
            if let Some(file) = &grant.destination.previous {
                write_and_flush_while(
                    path,
                    &file.bytes,
                    parent,
                    ConditionalWrite::ReplacePreservingAccess(grant.written.file()),
                    current,
                    ready,
                )
                .map_err(CodexRulesError::Write)?
                .ok_or_else(|| changed(path, None))?;
            } else {
                let name = path.file_name().ok_or_else(|| changed(path, None))?;
                let error = |failure| CodexRulesError::Delete {
                    path: path.to_owned(),
                    failure,
                };
                if !parent
                    .remove_regular_file_while(folder, name.as_ref(), grant.written.file(), || {
                        Ok(current()? && ready())
                    })
                    .map_err(error)?
                {
                    return Err(changed(path, None));
                }
                parent.flush(folder).map_err(error)?;
            }
            Ok(())
        })
        .await
        .map_err(CodexRulesError::WorkerStopped)?
    }
}
