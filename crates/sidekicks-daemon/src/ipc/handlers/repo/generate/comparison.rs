//! Keep the branch, history and patches on the same checkout and revision. Only a path
//! whose contents could not be read is omitted from the model input.

use std::error::Error;
use std::fmt::{Display, Write as _};

use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_workspace::git::diff::FilePatch;
use sidekicks_workspace::git::diff::working::read_changes;
use sidekicks_workspace::git::process::hosting::GitHosting;
use sidekicks_workspace::git::process::{GitCall, background_read};
use sidekicks_workspace::working_folder::SessionWorkingFolder;

use super::super::diff::ProjectOwner;
use super::{Form, Generate, failed};

/// The exact input of the generation passes. Unread paths stay out of the prompt.
pub(super) struct Comparison {
    pub(super) form: Form,
    pub(super) context: String,
    pub(super) committed: Vec<FilePatch>,
    pub(super) working: Vec<FilePatch>,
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
        let changes = read_changes(project.git, place, root, None)
            .await
            .map_err(comparison_error)?;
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
            writeln!(context, "Target branch: {}", base.as_str()).expect("writing to a string");
            (Form::ChangeRequest(host.kind()), committed)
        } else {
            (Form::Commit, Vec::new())
        };
        // A generation pass can send an earlier batch before reaching the next file.
        // Check both selections before handing any contents to the provider.
        for file in committed.iter().chain(&changes.files) {
            file.patch.require_buffered().map_err(comparison_error)?;
        }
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
                working: changes.files,
            },
            owner,
        ))
    }
}

pub(super) fn comparison_error(
    error: impl Display + Into<Box<dyn Error + Send + Sync>>,
) -> HandlerError {
    failed(&error.to_string()).with_source(error).into()
}
