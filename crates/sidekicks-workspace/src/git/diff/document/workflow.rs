//! Workflow Review reads history from snapshots. An editor action additionally
//! needs the original live checkout, even if the session has since moved.

use std::io;

use serde::Serialize;
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{ReviewCheckout, ReviewFileOrigin};
use sidekicks_contracts::repo::mount::{RepoMountId, WorkspaceId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;

use super::{ReviewTarget, check_paths, checkout_version, stale_target};
use crate::git::process::GitRunner;
use crate::git::turn_snapshot::source::CheckoutSource;

/// A workflow execution context whose original mount is still attached.
#[derive(PartialEq, Eq, Serialize)]
pub struct WorkflowFolder {
    /// The execution that supplied the two snapshots.
    pub run: WorkflowRunId,
    /// The workspace recorded at admission, possibly archived.
    pub workspace_id: WorkspaceId,
    /// A move can change the workspace without changing its id.
    pub updated_at: WireInstant,
    /// The run's mount.
    pub mount: RepoMountId,
    /// The original mount lineage.
    pub lineage: RepoMountId,
    /// The filesystem that owns the execution context.
    pub place: Option<Place>,
    /// The recorded roots and their registration.
    pub source: CheckoutSource,
}

impl WorkflowFolder {
    fn revision(&self, session: SessionId) -> io::Result<Sha256Hex> {
        // Preserve disk identities wider than JSON's safe integers.
        let registration = serde_json::to_string(self).map_err(io::Error::other)?;
        digest_canonical_json(&serde_json::json!([session, registration])).map_err(io::Error::other)
    }

    /// Bind offers to the execution's live directories. Missing directories
    /// yield no action. An invalid checkout or a failed disk check propagates.
    pub async fn checkout(
        &self,
        git: &GitRunner,
        session: SessionId,
    ) -> io::Result<Option<ReviewCheckout>> {
        let place = self.place.as_ref();
        self.source.verify_bound(git, place).await?;
        let Some((disk, _)) = check_paths(
            git,
            place,
            &self.source.checkout_root,
            self.source.execution_root.clone(),
            false,
            None,
        )
        .await?
        else {
            return Ok(None);
        };
        Ok(Some(ReviewCheckout {
            workspace_id: self.workspace_id,
            version: checkout_version(&self.revision(session)?, &disk)?,
            workflow_run_id: Some(self.run),
        }))
    }

    /// The snapshot's blobs remain historical. Open the surviving working
    /// file only after rechecking its checkout on the recorded disk.
    pub(crate) async fn target(
        &self,
        git: &GitRunner,
        session: SessionId,
        expected: ReviewFileOrigin,
    ) -> io::Result<ReviewTarget> {
        if expected.checkout.workflow_run_id != Some(self.run)
            || expected.checkout.workspace_id != self.workspace_id
            || expected.version.commit.is_some()
        {
            return Err(stale_target());
        }
        self.source.verify_bound(git, self.place.as_ref()).await?;
        Ok(ReviewTarget {
            root: self.source.checkout_root.clone(),
            folder: self.source.execution_root.clone(),
            is_managed: false,
            revision: self.revision(session)?,
            expected,
        })
    }
}
