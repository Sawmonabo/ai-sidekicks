//! Keep the branch, history and patches on the same checkout and revision. Only a path
//! whose contents could not be read is omitted from the model input.

use std::error::Error;
use std::fmt::{Display, Write as _};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_workspace::git::diff::catalog::{Catalog, CatalogLink, CatalogWriter, FileStream};
use sidekicks_workspace::git::diff::working::stream_changes;
use sidekicks_workspace::git::process::hosting::GitHosting;
use sidekicks_workspace::git::process::{GitCall, GitRunner, background_read};
use sidekicks_workspace::working_folder::SessionWorkingFolder;

use super::super::diff::ProjectOwner;
use super::{Form, Generate, UNREAD_TOO_LARGE, failed};

/// The exact input of the generation passes. Unread paths stay out of the prompt.
pub(super) struct Comparison {
    pub(super) form: Form,
    pub(super) context: String,
    pub(super) committed: Option<Catalog<String>>,
    pub(super) working: Catalog<String>,
    pub(super) unread: Unread,
}

/// Growth of the reply's empty array, including JSON escaping and separators
/// across both selections. Only these paths travel with the generated text.
#[derive(Default)]
pub(super) struct Unread {
    pub(super) paths: Vec<FilesystemPath>,
    pub(super) growth: usize,
}

impl Generate {
    /// Read even newly added files against the private index used for Review.
    pub(super) async fn comparison(
        &self,
        session_id: SessionId,
        folder: SessionWorkingFolder,
        base: Option<&GitRefName>,
    ) -> Result<(Comparison, ProjectOwner), HandlerError> {
        if !folder
            .repository
            .as_ref()
            .is_some_and(|repo| repo.is_project() && repo.vcs_type == VcsType::Git)
        {
            return Err(failed("The session’s Git working folder is unavailable.").into());
        }
        let (project, owner) = self
            .review
            .project_from(session_id, folder, None)
            .await
            .map_err(comparison_error)?;
        let root = project.root.as_path();
        let place = project.place.as_ref();
        let changes = stream_changes(project.git, place, root, None)
            .await
            .map_err(comparison_error)?;
        let mut unread = Unread::default();
        let working = select(project.git, changes.files, &mut unread).await?;
        let mut context = format!("Branch: {}\n", changes.base);
        let (form, committed) = if let Some(base) = base {
            let head = changes
                .head
                .as_ref()
                .ok_or_else(|| failed("The branch has no commits."))?;
            let host = GitHosting::open(project.git, place, root, &self.sources.pool)
                .await
                .map_err(comparison_error)?;
            let committed = host
                .proposed_changes(base, head)
                .await
                .map_err(comparison_error)?;
            let files = select(project.git, committed, &mut unread).await?;
            writeln!(context, "Target branch: {}", base.as_str()).expect("writing to a string");
            (Form::ChangeRequest(host.kind()), Some(files))
        } else {
            (Form::Commit, None)
        };
        if let Some(head) = changes.head {
            let arguments = [
                "log",
                "-10",
                "--format=%s",
                "--no-show-signature",
                "--no-notes",
                "--no-color",
                head.as_str(),
                "--",
            ];
            let log = project
                .git
                .run(place, GitCall::read(background_read(root, &arguments)))
                .await
                .map_err(comparison_error)?;
            context.push_str("Recent commit subjects, newest first:\n");
            context.push_str(&String::from_utf8_lossy(&log.stdout));
        }
        self.review
            .require_checkout(session_id, &owner)
            .await
            .map_err(comparison_error)?;
        Ok((
            Comparison {
                form,
                context,
                committed,
                working,
                unread,
            },
            owner,
        ))
    }
}

// A late mismatch invalidates even the first batch. Seal both selections before
// model use, retaining only names and links to the original bytes, including binaries.
async fn select(
    git: &GitRunner,
    mut files: FileStream,
    unread: &mut Unread,
) -> Result<Catalog<String>, HandlerError> {
    let mut rows = CatalogWriter::new(git).await.map_err(comparison_error)?;
    loop {
        let batch = files.next_batch().await.map_err(comparison_error)?;
        if batch.is_empty() {
            files.finish().await.map_err(comparison_error)?;
            return rows.finish().await.map_err(comparison_error);
        }
        for file in batch {
            if file.is_unreadable() {
                // Keep accumulation bounded. The handler checks the exact reply
                // and its envelope before asking the provider for anything.
                let path = FilesystemPath::new(file.path).map_err(comparison_error)?;
                unread.growth += usize::from(!unread.paths.is_empty())
                    + json_utf8_byte_length(&path).map_err(comparison_error)?;
                if unread.growth > MAX_MESSAGE_BYTES {
                    return Err(failed(UNREAD_TOO_LARGE).into());
                }
                unread.paths.push(path);
            } else {
                rows.push(&file.path, CatalogLink::Patch(&file.patch))
                    .await
                    .map_err(comparison_error)?;
            }
        }
    }
}

pub(super) fn comparison_error(
    error: impl Display + Into<Box<dyn Error + Send + Sync>>,
) -> HandlerError {
    failed(&error.to_string()).with_source(error).into()
}
