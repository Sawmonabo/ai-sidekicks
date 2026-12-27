//! Retain enough information to clear a frame even if it detaches before the key lookup.
//! Only Chromium's exact storage key can authorize a child to export origin data.

use serde_json::{Value, json};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_std::mutex_lock::lock;

use super::{FrameTree, Snapshots};
use crate::cdp::Connection;
use crate::site_data::{Visit, domain};

fn schemeful_site(origin: &SiteOrigin) -> Option<String> {
    let url = url::Url::parse(origin.as_str()).ok()?;
    Some(format!("{}://{}", url.scheme(), domain(url.host_str()?)))
}

impl FrameTree {
    fn owns_storage(&self) -> bool {
        self.owner
            .as_ref()
            .is_some_and(|owner| !owner.is_cancelled())
    }

    pub(super) fn principal(&mut self, frame: &Value, session: &str) -> Option<Visit> {
        let main = self.root.as_deref()? == session && frame["parentId"].is_null();
        let origin = frame["securityOrigin"]
            .as_str()
            .filter(|_| frame.get("unreachableUrl").is_none())
            .and_then(|origin| SiteOrigin::new(origin.to_owned()));
        if main {
            self.top_site = origin.as_ref().and_then(schemeful_site);
        }
        let origin = origin?;
        // Blink serializes a persistent third-party key with its schemeful top site (^0),
        // or just the cross-site ancestor bit (^31) when nested back on the top site.
        // Clearing also covers the first-party key. Neither candidate grants write access.
        let partition = self.top_site.as_ref().filter(|_| !main).map(|site| {
            if schemeful_site(&origin).as_ref() == Some(site) {
                format!("{}/^31", origin.as_str())
            } else {
                format!("{}/^0{site}", origin.as_str())
            }
        });
        let visit = Visit {
            origin,
            first_party: main && self.owns_storage(),
            partition,
        };
        self.committed.insert(visit.clone());
        Some(visit)
    }
}

impl Visit {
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
    pub(crate) async fn resolve_origins(
        &self,
        connection: &Connection,
        session: &str,
        reconcile: bool,
    ) {
        let pending = {
            let mut tree = lock(&self.frames);
            let mut pending = Vec::new();
            for (id, frame) in &mut tree.frames {
                if std::mem::take(&mut frame.storage_pending) || (reconcile && frame.storage_retry)
                {
                    frame.storage_retry = frame.storage.is_some();
                    pending.push(id.clone());
                }
            }
            pending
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
                    let Some(mut visit) = reply["storageKey"].as_str().and_then(Visit::from_key)
                    else {
                        continue;
                    };
                    let mut tree = lock(&self.frames);
                    visit.first_party &= tree.owns_storage();
                    if let Some(current) = tree.frames.get_mut(&frame)
                        && !current.storage_pending
                        && current
                            .storage
                            .as_ref()
                            .is_none_or(|v| v.origin == visit.origin)
                    {
                        current.storage = Some(visit.clone());
                        current.storage_retry = false;
                    } else {
                        visit.first_party = false;
                    }
                    tree.committed.insert(visit);
                }
                Err(error) => {
                    // Opaque frames have no serializable key. A live web frame may instead
                    // have raced a target swap. Retry on the next synchronization.
                    tracing::debug!(error = error.as_ref(), "No storage key for this frame");
                }
            }
        }
    }

    /// Keep the journal intact through a failed or canceled database write.
    pub(crate) fn commits(&self) -> (Vec<Visit>, bool) {
        let tree = lock(&self.frames);
        (
            tree.committed.iter().cloned().collect(),
            tree.owns_storage(),
        )
    }

    /// Acknowledge only the batch just persisted. New documents may have arrived since.
    pub(crate) fn persisted(&self, batch: &[Visit]) {
        let mut tree = lock(&self.frames);
        for visit in batch {
            tree.committed.remove(visit);
        }
    }

    /// A live frame can write again without navigating after a clear.
    pub(crate) fn retain_open(&self, cleared: &std::collections::HashSet<&str>) {
        let mut tree = lock(&self.frames);
        let owns_storage = tree.owns_storage();
        let FrameTree {
            frames, committed, ..
        } = &mut *tree;
        committed.extend(
            frames
                .values()
                .filter_map(|frame| frame.storage.clone())
                .filter(|visit| cleared.contains(visit.origin.as_str()))
                .map(|mut visit| {
                    visit.first_party &= owns_storage;
                    visit
                }),
        );
    }
}
