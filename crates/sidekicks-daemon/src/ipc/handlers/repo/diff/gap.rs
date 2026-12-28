//! Authenticate context reads and review notes against the same checked comparison.

use std::io;
use std::sync::Arc;

use sidekicks_artifact::picture_size::inspect_picture;
use sidekicks_contracts::canonical_json::{CanonicalBytes, canonicalize_json};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::git::local::GitDiffReadRequest;
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::repo::git_reads::{
    GitObjectId, ProjectFileGap, ProjectFileGapReadRequest, ProjectFileGapTag,
    ProjectFileReadRequest, ProjectFileReadResponse, ProjectFileSide, ProjectFileWindow,
    ProjectWorkingFileReadRequest, ReviewCheckout, ReviewComparisonTag,
};
use sidekicks_contracts::review_note::{ReviewBranch, ReviewNoteComparison, ReviewNoteScope};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::path::TranscriptPathResolveRequest;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_session::run::checkout::RunCheckout;
use sidekicks_store::credential_store::seed_item::{Seed, random_seed};
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_workspace::git::diff::DiffError;
use sidekicks_workspace::git::diff::document::read_document;

use super::{ProjectOwner, Review, ReviewError};

pub(super) enum GapOrigin<'a> {
    Project(&'a ProjectOwner),
    Workflow(&'a WorkflowDefinitionId, &'a RunCheckout),
}

// A comparison grants access to its own post-images. Keep just the key for the
// lifetime of this service, so a restart or a different checkout requires a reload.
pub(super) struct GapAuthority {
    key: Arc<Seed>,
    owner: CanonicalBytes,
    pub(super) linked: Option<HostingAddress>,
}

impl GapAuthority {
    pub(super) async fn require_selection(
        &self,
        original: &tokio::sync::OnceCell<CanonicalBytes>,
    ) -> Result<(), ReviewError> {
        if original.get_or_init(|| async { self.owner.clone() }).await != &self.owner {
            return Err(ReviewError::Unavailable);
        }
        Ok(())
    }

    fn tag(&self, value: &serde_json::Value) -> Result<blake3::Hash, DiffError> {
        let source = canonicalize_json(value).map_err(io::Error::other)?;
        Ok(blake3::Hasher::new_keyed(&self.key)
            .update(self.owner.as_bytes())
            .update(b"\0")
            .update(source.as_bytes())
            .finalize())
    }

    fn comparison(
        &self,
        scope: ReviewNoteScope,
        base: &GitObjectId,
        head: Option<&GitObjectId>,
        url: Option<&HostingAddress>,
        branch: Option<&ReviewBranch>,
        number: Option<u64>,
    ) -> Result<blake3::Hash, DiffError> {
        self.tag(&serde_json::json!([
            "comparison",
            scope,
            base,
            head,
            url,
            branch,
            number
        ]))
    }

    pub(super) fn comparison_tag(
        &self,
        request: &GitDiffReadRequest,
        base: &GitObjectId,
        head: Option<&GitObjectId>,
        url: Option<&HostingAddress>,
        branch: Option<&ReviewBranch>,
    ) -> Result<ReviewComparisonTag, ReviewError> {
        let (scope, number) = match request {
            GitDiffReadRequest::Changes { .. } => (ReviewNoteScope::Changes, None),
            GitDiffReadRequest::Branch { .. } => (ReviewNoteScope::Branch, None),
            GitDiffReadRequest::ChangeRequest {
                change_request_number,
                ..
            } => (
                ReviewNoteScope::ChangeRequest,
                Some(change_request_number.get()),
            ),
            GitDiffReadRequest::WorkflowRun { .. } => return Err(ReviewError::Unavailable),
        };
        let tag = self.comparison(scope, base, head, url, branch, number)?;
        Ok(ReviewComparisonTag::new(tag.to_hex().to_string())
            .expect("a BLAKE3 tag has 64 lowercase hex digits"))
    }

    fn file_tag(
        &self,
        path: &FilesystemPath,
        blob: &GitObjectId,
        side: &ProjectFileSide,
    ) -> Result<blake3::Hash, DiffError> {
        self.tag(&serde_json::json!(["file", path, blob, side]))
    }

    pub(super) fn offer(
        &self,
        path: &FilesystemPath,
        blob: &GitObjectId,
        side: ProjectFileSide,
    ) -> Result<ProjectFileGap, DiffError> {
        let tag = self.file_tag(path, blob, &side)?;
        Ok(ProjectFileGap {
            request_url: self.linked.clone(),
            blob_id: blob.clone(),
            side,
            tag: ProjectFileGapTag::new(tag.to_hex().to_string())
                .expect("a BLAKE3 tag has 64 lowercase hex digits"),
        })
    }

    fn verify(&self, file: &ProjectFileGapReadRequest) -> Result<(), ReviewError> {
        if file.gap.request_url != self.linked {
            return Err(ReviewError::Unavailable);
        }
        let expected = self.file_tag(&file.path, &file.gap.blob_id, &file.gap.side)?;
        if blake3::Hash::from_hex(file.gap.tag.as_str()).ok() != Some(expected) {
            return Err(ReviewError::Unavailable);
        }
        Ok(())
    }
}

impl Review {
    /// Verify the exact comparison offered for this note on the current checkout.
    /// Refuse expired or substituted comparisons before looking up their object ids.
    pub(crate) async fn verify_comparison(
        &self,
        session_id: SessionId,
        checkout: &ReviewCheckout,
        comparison: &ReviewNoteComparison,
        tag: &ReviewComparisonTag,
    ) -> Result<(), DomainError> {
        let result = async {
            let url = match comparison {
                ReviewNoteComparison::Committed(pair) => pair.request_url.as_ref(),
                ReviewNoteComparison::WorkingTree(_) => None,
            };
            let (_, owner) = self
                .comparison_project(session_id, Some(checkout), url)
                .await?;
            let authority = self
                .gap_authority(session_id, GapOrigin::Project(&owner))
                .await?;
            let expected = match comparison {
                ReviewNoteComparison::Committed(note) => authority.comparison(
                    note.scope,
                    &note.base,
                    Some(&note.head_commit_id),
                    note.request_url.as_ref(),
                    note.branch.as_ref(),
                    note.request_number.map(SafeInt::get),
                )?,
                ReviewNoteComparison::WorkingTree(note) => authority.comparison(
                    note.scope,
                    &note.base,
                    None,
                    None,
                    None,
                    note.request_number.map(SafeInt::get),
                )?,
            };
            if blake3::Hash::from_hex(tag.as_str()).ok() != Some(expected) {
                return Err(ReviewError::Unavailable);
            }
            Ok(())
        }
        .await;
        result.map_err(|error| {
            DomainError::new(
                "Reload the changes before adding a note.",
                RefusalCode::GitActionUnavailable,
            )
            .with_source(error)
        })
    }

    pub(super) async fn gap_authority(
        &self,
        session_id: SessionId,
        origin: GapOrigin<'_>,
    ) -> Result<GapAuthority, ReviewError> {
        let mut linked = None;
        let owner = match origin {
            GapOrigin::Project(owner) => {
                let other = owner.linked.as_ref().map(|source| {
                    linked = Some(source.url.clone());
                    (&source.url, source.mount, source.identity.text())
                });
                serde_json::json!([session_id, owner.checkout, owner.registration, other])
            }
            GapOrigin::Workflow(definition, checkout) => {
                // Preserve disk identities wider than JSON's safe integers.
                let registration = serde_json::to_string(checkout)
                    .map_err(io::Error::other)
                    .map_err(DiffError::Read)?;
                serde_json::json!([session_id, definition, registration])
            }
        };
        let key = self
            .gap_key
            .get_or_try_init(|| async { random_seed().map(Arc::new) })
            .await
            .map_err(ReviewError::GapKey)?;
        Ok(GapAuthority {
            linked,
            key: Arc::clone(key),
            owner: canonicalize_json(&owner)
                .map_err(io::Error::other)
                .map_err(DiffError::Read)?,
        })
    }

    pub(super) async fn document(
        &self,
        request: &ProjectFileReadRequest,
        selected: &tokio::sync::OnceCell<ProjectOwner>,
    ) -> Result<ProjectFileReadResponse, ReviewError> {
        let (session_id, checkout) = match request {
            ProjectFileReadRequest::WorkingFile(file) if file.picture.is_some() => {
                return self.inline_picture(file).await;
            }
            ProjectFileReadRequest::WorkingFile(file) => (file.session_id, file.checkout.as_ref()),
            ProjectFileReadRequest::Gap(file) => match &file.gap.side {
                ProjectFileSide::WorkflowRun {
                    workflow_run_id, ..
                } => {
                    if file.checkout.is_some() {
                        return Err(ReviewError::Unavailable);
                    }
                    let run = *workflow_run_id;
                    let (definition, checkout) = self.workflow_source(file.session_id, run).await?;
                    self.gap_authority(
                        file.session_id,
                        GapOrigin::Workflow(&definition, &checkout),
                    )
                    .await?
                    .verify(file)?;
                    let owner = workflow_run_folder(&self.data_folder, &definition, &run);
                    let result = self
                        .snapshots
                        .read_workflow_gap(checkout.place.as_ref(), &owner, file.clone())
                        .await?;
                    if self.workflow_source(file.session_id, run).await? != (definition, checkout) {
                        return Err(ReviewError::Unavailable);
                    }
                    return Ok(result);
                }
                ProjectFileSide::WorkingTree { .. } | ProjectFileSide::Committed { .. } => {
                    let origin = file.checkout.as_ref().ok_or(ReviewError::Unavailable)?;
                    (file.session_id, Some(origin))
                }
            },
        };
        let url = match request {
            ProjectFileReadRequest::Gap(file) => file.gap.request_url.as_ref(),
            ProjectFileReadRequest::WorkingFile(_) => None,
        };
        let (project, origin) = self.comparison_project(session_id, checkout, url).await?;
        if selected.get_or_init(|| async { origin.clone() }).await != &origin {
            return Err(ReviewError::Unavailable);
        }
        if let ProjectFileReadRequest::Gap(file) = request {
            self.gap_authority(session_id, GapOrigin::Project(&origin))
                .await?
                .verify(file)?;
        }
        let document = read_document(
            &self.git,
            project.place.as_ref(),
            &project.root,
            origin.checkout.clone(),
            request.clone(),
            |file| inspect_picture(file),
        )
        .await?;
        self.require_checkout(session_id, &origin).await?;
        if let ProjectFileReadResponse::Window { checkout, .. } = &document
            && *checkout != origin.checkout
        {
            return Err(ReviewError::Unavailable);
        }
        Ok(document)
    }

    // A picture can be rendered without a press. The normal project opening may start
    // a distribution, so require the passive transcript selection on both sides of the read.
    async fn inline_picture(
        &self,
        file: &ProjectWorkingFileReadRequest,
    ) -> Result<ProjectFileReadResponse, ReviewError> {
        let session = file.session_id;
        let checkout = file.checkout.as_ref().ok_or(ReviewError::Unavailable)?;
        let folder = self.folder(session).await?;
        let project = self.project_in(session, &folder)?;
        let selection = TranscriptPathResolveRequest::Paths {
            session_id: session,
            paths: BoundedVec::new(vec![file.path.clone()]).expect("one picture fits a path batch"),
            literal: None,
        };
        let selected = self
            .resolve(session, &folder, Some(selection.clone()))
            .await?;
        if &selected.checkout != checkout {
            return Ok(ProjectFileReadResponse::Stale {});
        }
        let Some(target) = selected.paths.first().and_then(|entry| entry.file.as_ref()) else {
            return Ok(ProjectFileReadResponse::Stale {});
        };
        let mut checked = file.clone();
        checked.path = target.path.clone();
        let reply = read_document(
            &self.git,
            project.place.as_ref(),
            &project.root,
            checkout.clone(),
            ProjectFileReadRequest::WorkingFile(checked),
            |file| inspect_picture(file),
        )
        .await?;
        if self.resolve(session, &folder, Some(selection)).await? != selected {
            return Ok(ProjectFileReadResponse::Stale {});
        }
        // A guest reply must also stay within the passive request. In particular,
        // no editor action may escape through a picture range.
        match (&file.window, &reply) {
            (
                None,
                ProjectFileReadResponse::Picture {
                    checkout: actual, ..
                },
            )
            | (
                Some(ProjectFileWindow::Read { .. }),
                ProjectFileReadResponse::Window {
                    checkout: actual,
                    open_file: None,
                    ..
                },
            ) if actual == checkout => Ok(reply),
            (Some(ProjectFileWindow::Verify { .. }), ProjectFileReadResponse::Verified {})
            | (_, ProjectFileReadResponse::Stale {} | ProjectFileReadResponse::Unreadable { .. }) => {
                Ok(reply)
            }
            _ => Err(ReviewError::Unavailable),
        }
    }
}
