//! A committed security principal survives frame removal. Only Chromium's exact storage key
//! can identify the partition or authorize a child to export unpartitioned origin data.

use std::collections::HashSet;

use serde_json::{Value, json};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_std::mutex_lock::lock;

use super::Snapshots;
use crate::cdp::{Connection, Result, field};
use crate::site_data::Visit;

impl Visit {
    pub(super) fn committed(frame: &Value, first_party: bool) -> Option<Self> {
        if frame.get("unreachableUrl").is_some() {
            return None;
        }
        let origin = SiteOrigin::new(frame["securityOrigin"].as_str()?.to_owned())?;
        Some(Self {
            origin,
            first_party,
            partition: None,
        })
    }

    fn from_key(key: &str) -> Option<Self> {
        let (origin, partition) = if let Some((origin, _)) = key.split_once("/^") {
            (origin, Some(key.to_owned()))
        } else {
            (key.strip_suffix('/')?, None)
        };
        Some(Self {
            origin: SiteOrigin::new(origin.to_owned())?,
            first_party: partition.is_none(),
            partition,
        })
    }
}

impl Snapshots {
    /// Ignore notifications that only update the title, icon or a tool registration.
    pub(crate) fn has_commits(&self) -> bool {
        let tree = lock(&self.frames);
        !tree.committed.is_empty() || tree.frames.values().any(|frame| frame.storage_pending)
    }

    /// Recheck outstanding frames at the next navigation or synchronization boundary.
    /// Detached documents retain only the trusted security origin captured on commit.
    pub(crate) async fn origins(
        &self,
        connection: &Connection,
        session: &str,
        reconcile: bool,
    ) -> Result<Vec<Visit>> {
        let (mut visits, pending) = {
            let mut tree = lock(&self.frames);
            let visits = std::mem::take(&mut tree.committed);
            let mut pending = Vec::new();
            for (id, frame) in &mut tree.frames {
                if std::mem::take(&mut frame.storage_pending) || (reconcile && frame.storage_retry)
                {
                    frame.storage_retry = false;
                    pending.push(id.clone());
                }
            }
            (visits, pending)
        };
        for frame in pending {
            let params = json!({"frameId":frame});
            let mut response = connection
                .call(
                    Some(session),
                    "Storage.getStorageKeyForFrame",
                    params.clone(),
                )
                .await;
            if response.is_err()
                && lock(&self.frames)
                    .frames
                    .get(&frame)
                    .is_some_and(|current| current.storage.is_some())
            {
                // A process swap can race the first lookup. The current protocol also
                // exposes this operation under its replacement name.
                response = connection
                    .call(Some(session), "Storage.getStorageKey", params)
                    .await;
            }
            match response {
                Ok(reply) => {
                    let Some(visit) = Visit::from_key(field(&reply, "storageKey")?) else {
                        continue;
                    };
                    let mut tree = lock(&self.frames);
                    if let Some(current) = tree.frames.get_mut(&frame)
                        && !current.storage_pending
                        && current
                            .storage
                            .as_ref()
                            .is_none_or(|v| v.origin == visit.origin)
                    {
                        current.storage = Some(visit.clone());
                    }
                    visits.insert(visit);
                }
                Err(error) => {
                    // Opaque frames have no serializable key. A live web frame may instead
                    // have raced a target swap. Retry on the next synchronization.
                    if let Some(current) = lock(&self.frames).frames.get_mut(&frame)
                        && current.storage.is_some()
                    {
                        current.storage_retry = true;
                    }
                    tracing::debug!(error = error.as_ref(), "No storage key for this frame");
                }
            }
        }
        Ok(visits.into_iter().collect())
    }

    /// Keys still in use after a clear remain eligible for another clear or save.
    pub(crate) fn live_origins(&self) -> HashSet<Visit> {
        lock(&self.frames)
            .frames
            .values()
            .filter_map(|frame| frame.storage.clone())
            .collect()
    }
}
