//! Changes in a temporary sandbox are relative to the last verified copy. A page refresh
//! (including its favicon) is evidence of a visit, not of a write.

use std::collections::HashMap;

use serde_json::Value;
use sha2::{Digest, Sha256};
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_std::mutex_lock::lock;

use super::{Profile, domain};
use crate::cdp::{Connection, Result, field};

type Fingerprint = [u8; 32];

/// In-memory fingerprints live only as long as the temporary browser connection.
#[derive(Default)]
pub(crate) struct Baseline {
    /// A desktop handoff has settled the writes. Refresh before giving this copy to a page.
    pub(crate) stale: bool,
    origins: HashMap<SiteOrigin, Fingerprint>,
    cookies: HashMap<Fingerprint, Fingerprint>,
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

    pub(super) fn remember(&mut self, origin: SiteOrigin, saved: &[u8]) {
        self.origins.insert(origin, Sha256::digest(saved).into());
    }

    pub(super) fn cleared(&mut self, origins: &[String], site: Option<&str>, cookies: &[Value]) {
        self.origins
            .retain(|origin, _| !origins.iter().any(|item| item == origin.as_str()));
        if site.is_none() {
            self.cookies.clear();
        } else {
            for cookie in cookies {
                self.cookies.remove(&identity(cookie));
            }
        }
    }
}

fn fingerprint(value: &Value) -> Fingerprint {
    Sha256::digest(value.to_string().as_bytes()).into()
}

fn identity(cookie: &Value) -> Fingerprint {
    fingerprint(&serde_json::json!([
        cookie["domain"],
        cookie["path"],
        cookie["name"],
        cookie["partitionKey"]
    ]))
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
    let mut incoming = HashMap::new();
    for cookie in inventory {
        if selected(&cookie, site)? {
            incoming.insert(identity(&cookie), cookie);
        }
    }
    let mut changes = Vec::new();
    let mut synchronized = Vec::new();
    {
        let baseline = lock(secondary);
        for mut cookie in existing {
            if !selected(&cookie, site)? {
                continue;
            }
            let key = identity(&cookie);
            let seed = baseline.cookies.get(&key);
            let current = fingerprint(&cookie);
            let next = incoming.remove(&key);
            if returning {
                // Unchanged copies never replace independent writes in the primary.
                if next.as_ref().map(fingerprint).as_ref() == seed {
                    continue;
                }
            } else if !baseline.stale && seed != Some(&current) {
                // The secondary modified this cookie since it was seeded.
                continue;
            }
            if let Some(next) = next {
                synchronized.push((key, Some(fingerprint(&next))));
                if cookie != next {
                    changes.push(next);
                }
            } else if seed == Some(&current) || baseline.stale {
                cookie["expires"] = 0.into();
                changes.push(cookie);
                synchronized.push((key, None));
            }
        }
        for (key, cookie) in incoming {
            let seed = baseline.cookies.get(&key);
            let next = fingerprint(&cookie);
            if !baseline.stale && (returning && seed == Some(&next) || !returning && seed.is_some())
            {
                continue;
            }
            changes.push(cookie);
            synchronized.push((key, Some(next)));
        }
    }
    super::write(target, changes).await?;
    let mut baseline = lock(secondary);
    for (key, next) in synchronized {
        if let Some(next) = next {
            baseline.cookies.insert(key, next);
        } else {
            baseline.cookies.remove(&key);
        }
    }
    Ok(())
}
