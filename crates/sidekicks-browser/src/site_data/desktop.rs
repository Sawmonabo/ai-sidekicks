//! A transport can disappear during a canceled save. The running desktop's partition survives.

use std::borrow::Cow;
use std::collections::HashSet;

use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::{Visit, statement, storage};
use crate::cdp::Result;
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Refusal;

#[derive(Default)]
pub(super) struct Host {
    pub(super) active: Option<u64>,
    /// Unacknowledged accounting survives the last reference to a departing target.
    pub(super) pending: HashSet<Visit>,
    registration: Option<Registration>,
}

struct Registration {
    transport: u64,
    partition: ClientUuid,
    resume: bool,
}

impl<L: PageLink + 'static> Browser<L> {
    /// Bind the launch-specific partition id only after authenticating the page-host transport.
    /// A new desktop still acquires the background profile lazily on first use.
    pub async fn bind_partition(&self, owner: u64, partition: ClientUuid) -> Result<()> {
        let mut host = self.inner.data.owner.lock().await;
        self.inner.relay.link.page_lifetime(Some(owner))?;
        if let Some(current) = &host.registration
            && current.transport == owner
            && current.partition != partition
        {
            return Err(Refusal::NoPage.into());
        }
        let id = partition.clone();
        let resume = self
            .inner
            .pages
            .pool
            .read(ReadLength::Short, move |db| -> Result<bool> {
                Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM preview_desktop WHERE partition_id=?1)",
                    [id.as_str()],
                    |row| row.get(0),
                )?)
            })
            .await?;
        self.inner.relay.link.page_lifetime(Some(owner))?;
        host.registration = Some(Registration {
            transport: owner,
            partition,
            resume,
        });
        drop(host);
        if resume {
            self.desktop(owner).await?;
        }
        Ok(())
    }

    /// Replays clears before giving a new desktop access to the shared profile.
    pub(crate) async fn desktop(&self, owner: u64) -> Result<()> {
        let mut previous = self.inner.data.owner.lock().await;
        if previous.active == Some(owner) {
            return Ok(());
        }
        self.inner.relay.link.page_lifetime(Some(owner))?;
        self.reconcile_frames(&mut previous).await?;
        let registration = previous
            .registration
            .as_ref()
            .filter(|registration| registration.transport == owner)
            .ok_or(Refusal::NoPage)?;
        let pending = self.inner.pages.pending().await?;
        for clear in &pending {
            self.clear_desktop(clear).await?;
        }
        // Finish any outstanding sign-in before settling the old host. Its
        // cancellation task may be waiting on this same handoff.
        let retiring = self
            .inner
            .data
            .sign_ins
            .lock()
            .await
            .iter()
            .filter(|(_, entry)| entry.owner != Some(owner))
            .map(|(id, entry)| (id.clone(), entry.viewer.clone()))
            .collect::<Vec<_>>();
        for (id, viewer) in retiring {
            self.finish_sign_in(viewer.as_ref(), &id).await?;
        }
        self.inner
            .browsers
            .with_primary(false, true, async |connection| {
                // A canceled quit published a snapshot. The still-open partition can
                // have newer data even when all its documents have since closed.
                if registration.resume {
                    return Ok(());
                }
                storage::enter(self, owner, &connection).await
            })
            .await?;
        self.inner.relay.link.page_lifetime(Some(owner))?;
        let mut commit = vec![statement("DELETE FROM preview_pending_clears")];
        if !registration.resume {
            commit.push(statement(
                "UPDATE preview_origins SET desktop_copy=0 WHERE desktop_copy",
            ));
            commit.push(WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT OR REPLACE INTO preview_desktop(singleton,partition_id) VALUES(1,@id)",
                ),
                bindings: StatementBindings::Named(vec![text_binding(
                    "@id",
                    registration.partition.as_str(),
                )]),
                expected_row_count: None,
            });
        }
        self.inner.pages.writer.write(commit).await?;
        previous.active = Some(owner);
        Ok(())
    }
}
