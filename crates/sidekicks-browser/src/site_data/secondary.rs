//! Changes in a temporary sandbox are relative to the last verified copy. A page refresh
//! (including its favicon) is evidence of a visit, not of a write.

use std::collections::HashMap;

use serde_json::Value;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_std::mutex_lock::lock;

use super::cookies::{
    Changes, Destination, Fingerprint, Receipts, fingerprint, identity, verify, version,
};
use super::{Profile, domain};
use crate::cdp::{Connection, Result, field};

/// In-memory fingerprints live only as long as the temporary browser connection.
#[derive(Default)]
pub(crate) struct Baseline {
    /// A desktop handoff has settled the writes. Refresh before giving this copy to a page.
    pub(crate) stale: bool,
    origins: HashMap<SiteOrigin, Fingerprint>,
    cookies: HashMap<Fingerprint, Fingerprint>,
    // If the readback is interrupted, the next transfer may be in the other direction.
    pending: Option<(bool, Changes)>,
}

impl Baseline {
    pub(super) fn changed(&self, origin: &SiteOrigin, saved: &Value) -> bool {
        self.origins.get(origin).map_or_else(
            || {
                saved["localStorage"] != serde_json::json!([])
                    || saved["indexedDB"] != serde_json::json!([])
            },
            |previous| *previous != fingerprint(saved),
        )
    }

    pub(super) fn remember(&mut self, origin: SiteOrigin, digest: Fingerprint) {
        self.origins.insert(origin, digest);
    }

    pub(super) fn stage(&mut self, returning: bool, changes: &Changes) {
        let (_, pending) = self
            .pending
            .get_or_insert_with(|| (returning, Changes::new()));
        pending.extend(changes);
    }

    pub(super) fn confirm(&mut self, verified: Changes) {
        self.pending = None;
        for (id, next) in verified {
            if let Some(next) = next {
                self.cookies.insert(id, next);
            } else {
                self.cookies.remove(&id);
            }
        }
    }

    fn recover(&mut self, returning: bool, incoming: &[Value], existing: &[Value]) {
        if let Some((previous, mut pending)) = self.pending.take() {
            let destination = if returning == previous {
                existing
            } else {
                incoming
            };
            verify(&mut pending, destination);
            self.confirm(pending);
        }
    }

    pub(super) fn cleared(&mut self, origins: &[String], site: Option<&str>, cookies: &[Value]) {
        self.origins
            .retain(|origin, _| !origins.iter().any(|item| item == origin.as_str()));
        if site.is_none() {
            self.cookies.clear();
            self.pending = None;
        } else {
            for cookie in cookies {
                let key = identity(cookie);
                self.cookies.remove(&key);
                if let Some((_, pending)) = &mut self.pending {
                    pending.remove(&key);
                }
            }
        }
    }
}

fn selected(cookie: &Value, site: Option<&str>) -> Result<bool> {
    let host = field(cookie, "domain")?;
    Ok(site.is_none_or(|site| domain(host) == site))
}

/// Compare cookie identities (including partition keys) at handoff, never on a page event.
pub(super) async fn cookies(
    source: &Profile,
    target: &Connection,
    site: Option<&str>,
    inventory: Vec<Value>,
    existing: Vec<Value>,
) -> Result<()> {
    let (secondary, returning) = match (source, &target.profile) {
        (Profile::Secondary(_, baseline), _) => (baseline, true),
        (_, Profile::Secondary(_, baseline)) => (baseline, false),
        _ => return Err("Missing temporary browser profile.".into()),
    };
    lock(secondary).recover(returning, &inventory, &existing);
    let mut incoming = HashMap::new();
    for cookie in inventory {
        if selected(&cookie, site)? {
            incoming.insert(identity(&cookie), cookie);
        }
    }
    let mut changes = Vec::new();
    {
        let mut baseline = lock(secondary);
        for mut cookie in existing {
            if !selected(&cookie, site)? {
                continue;
            }
            let key = identity(&cookie);
            let seed = baseline.cookies.get(&key);
            let current = version(&cookie);
            let next = incoming.remove(&key);
            if returning {
                // Unchanged copies never replace independent writes in the primary.
                if next.as_ref().map(version).as_ref() == seed {
                    continue;
                }
            } else if !baseline.stale && seed != Some(&current) {
                // The secondary modified this cookie since it was seeded.
                continue;
            }
            if let Some(next) = next {
                if current == version(&next) {
                    baseline.cookies.insert(key, current);
                } else {
                    changes.push(next);
                }
            } else if seed == Some(&current) || baseline.stale {
                cookie["expires"] = 0.into();
                changes.push(cookie);
            }
        }
        for (key, cookie) in incoming {
            let seed = baseline.cookies.get(&key);
            let next = version(&cookie);
            if !baseline.stale && (returning && seed == Some(&next) || !returning && seed.is_some())
            {
                continue;
            }
            changes.push(cookie);
        }
    }
    Destination::Background(target)
        .write(
            &changes,
            Receipts::Secondary {
                baseline: secondary,
                returning,
            },
        )
        .await
}
