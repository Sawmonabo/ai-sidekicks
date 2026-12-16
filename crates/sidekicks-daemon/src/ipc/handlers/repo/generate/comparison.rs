//! Keep the branch, history and patches on the same checkout and revision. Only a path
//! whose contents could not be read is omitted from the model input.

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_workspace::git::diff::working::read_changes;
use sidekicks_workspace::git::process::{GitCall, background_read};
use sidekicks_workspace::working_folder::SessionWorkingFolder;

use super::{Generate, failed};

/// The exact input of the generation passes. Unread paths stay out of the prompt.
pub(super) struct Comparison {
    pub(super) context: String,
    pub(super) patches: Vec<(String, String)>,
    pub(super) unread_paths: Vec<FilesystemPath>,
}

impl Generate {
    /// Read even newly added files against the private index used for Review.
    pub(super) async fn comparison(
        &self,
        folder: SessionWorkingFolder,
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
            .map_err(|error| failed(&error.to_string()))?;
        let mut context = format!("Branch: {}\n", changes.base);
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
                .map_err(|error| failed(&error.to_string()))?;
            context.push_str("Recent commit subjects, newest first:\n");
            context.push_str(&String::from_utf8_lossy(&log.stdout));
        }
        let mut patches = Vec::with_capacity(changes.files.len());
        let mut unread_paths = Vec::new();
        for file in changes.files {
            if file.is_unreadable() {
                unread_paths.push(
                    FilesystemPath::new(file.path)
                        .map_err(|error| HandlerError::Internal(Box::new(error)))?,
                );
            } else {
                // Binary patches already use Git's text encoding. For a text patch with
                // non-UTF-8 bytes keep those bytes as escapes, never replacement characters.
                let patch = String::from_utf8(file.patch)
                    .unwrap_or_else(|error| error.as_bytes().escape_ascii().to_string());
                patches.push((file.path, patch));
            }
        }
        Ok(Comparison {
            context,
            patches,
            unread_paths,
        })
    }
}
