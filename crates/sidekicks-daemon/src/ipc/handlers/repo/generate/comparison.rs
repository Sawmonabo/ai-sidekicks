//! Keep the branch, history and patches on the same checkout and revision. Only a path
//! whose contents could not be read is omitted from the model input.

use std::error::Error;
use std::fmt::{Display, Write as _};

use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_workspace::git::diff::FilePatch;
use sidekicks_workspace::git::diff::working::read_changes;
use sidekicks_workspace::git::process::hosting::GitHosting;
use sidekicks_workspace::git::process::{GitCall, background_read};
use sidekicks_workspace::working_folder::SessionWorkingFolder;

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
        folder: SessionWorkingFolder,
        base: Option<&GitRefName>,
    ) -> Result<Comparison, HandlerError> {
        let repository = folder
            .repository
            .filter(|repo| repo.is_project && repo.vcs_type == VcsType::Git)
            .ok_or_else(|| failed("The session’s Git working folder is unavailable."))?;
        let root = repository
            .checkout_root
            .as_deref()
            .unwrap_or(&repository.repository_root);
        let place = folder.place.as_ref();
        let changes = read_changes(&self.git, place, root, None)
            .await
            .map_err(comparison_error)?;
        let mut context = format!("Branch: {}\n", changes.base);
        let (form, committed) = if let Some(base) = base {
            let head = changes
                .head
                .as_ref()
                .ok_or_else(|| failed("The branch has no commits."))?;
            let host = GitHosting::open(&self.git, place, root, &self.sources.pool)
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
            let log = self
                .git
                .run(place, GitCall::read(background_read(root, &arguments)))
                .await
                .map_err(comparison_error)?;
            context.push_str("Recent commit subjects, newest first:\n");
            context.push_str(&String::from_utf8_lossy(&log.stdout));
        }
        Ok(Comparison {
            form,
            context,
            committed,
            working: changes.files,
        })
    }
}

fn comparison_error(error: impl Display + Into<Box<dyn Error + Send + Sync>>) -> HandlerError {
    failed(&error.to_string()).with_source(error).into()
}
