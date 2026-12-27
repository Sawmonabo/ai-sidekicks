//! Only previously synchronized cookies can propagate a deletion across the two saved profiles.
//! Persist only fingerprints. Pending writes need a match in the destination inventory.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sidekicks_contracts::preview::page_host::PreviewCookie;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};

use super::secondary::Baseline;
use super::{Profile, domain};
use crate::cdp::{Connection, Page, Result};
use crate::pages::Store;

pub(super) const BATCH_SIZE: usize = 256;
pub(super) const DESKTOP_WRITE: &str = "Network.setCookies";

pub(super) type Fingerprint = [u8; 32];
pub(super) type Changes = HashMap<CookieKey, Option<Fingerprint>>;

/// A cleared site can have seeds even after its last live cookie was deleted.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub(super) struct CookieKey {
    pub(super) site: Fingerprint,
    digest: Fingerprint,
}

impl CookieKey {
    fn encoded(&self) -> String {
        base16ct::lower::encode_string(&self.digest)
    }
}

pub(super) enum Destination<'a> {
    Background(&'a Connection),
    Desktop(&'a Page),
}

pub(super) enum Receipts<'a> {
    Saved(&'a Copies<'a>),
    Secondary {
        baseline: &'a Mutex<Baseline>,
        returning: bool,
    },
    Clear,
}

pub(super) fn site_digest(site: &str) -> Fingerprint {
    Sha256::digest(site.as_bytes()).into()
}

/// Chrome distinguishes cookies by name, domain, path and the complete partition key.
pub(super) fn identity(cookie: &Value) -> CookieKey {
    let key = json!([
        cookie["domain"],
        cookie["path"],
        cookie["name"],
        cookie["partitionKey"]["topLevelSite"],
        cookie["partitionKey"]["hasCrossSiteAncestor"],
    ]);
    let host = cookie["domain"].as_str().expect("validated cookie domain");
    CookieKey {
        site: site_digest(domain(host)),
        digest: fingerprint(&key),
    }
}

/// The sandbox baseline and the two saved inventories use the same digest.
pub(super) fn fingerprint(value: &Value) -> Fingerprint {
    Sha256::digest(value.to_string().as_bytes()).into()
}

/// Use the same writable fields for desktop preflight, dispatch and comparison.
pub(super) fn parameters(cookies: &[Value]) -> Value {
    let mut cookies = cookies.to_vec();
    for cookie in &mut cookies {
        if let Some(fields) = cookie.as_object_mut() {
            fields.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "name"
                        | "value"
                        | "domain"
                        | "path"
                        | "expires"
                        | "httpOnly"
                        | "secure"
                        | "sameSite"
                        | "priority"
                        | "sameParty"
                        | "sourceScheme"
                        | "sourcePort"
                        | "partitionKey"
                )
            });
            if fields
                .get("expires")
                .and_then(Value::as_f64)
                .is_some_and(|expires| expires < 0.0)
            {
                fields.remove("expires");
            }
        }
    }
    let mut params = json!({});
    params["cookies"] = Value::Array(cookies);
    params
}

/// Electron can set only these common attributes. A session cookie has expires = -1.
fn attributes(cookie: &Value) -> Value {
    json!([
        cookie["value"],
        cookie["httpOnly"],
        cookie["secure"],
        cookie["expires"].as_f64(),
        cookie["sameSite"],
    ])
}

/// Include the remaining writable debugger fields, omitting response-only metadata.
pub(super) fn version(cookie: &Value) -> Fingerprint {
    fingerprint(&json!([
        attributes(cookie),
        cookie["priority"],
        cookie["sourceScheme"],
        cookie["sourcePort"],
        cookie["sameParty"],
    ]))
}

pub(super) fn verify(changes: &mut Changes, inventory: &[Value]) -> bool {
    let observed: HashMap<_, _> = inventory
        .iter()
        .map(|cookie| (identity(cookie), version(cookie)))
        .collect();
    let attempted = changes.len();
    changes.retain(|id, expected| observed.get(id) == expected.as_ref());
    attempted == changes.len()
}

impl Destination<'_> {
    pub(super) async fn read(&self) -> Result<Vec<Value>> {
        // Electron's cookie projection drops the partition key.
        let reply = match self {
            Self::Background(connection) => {
                connection
                    .call(None, "Storage.getCookies", json!({}))
                    .await?
            }
            Self::Desktop(page) => page.send("Network.getAllCookies", json!({})).await?,
        };
        super::inventory(reply)
    }

    /// Chromium's bulk callbacks ignore individual access results. Inspect the destination
    /// once even if a later batch failed, and advance only the proven subset.
    pub(super) async fn write(&self, cookies: &[Value], receipts: Receipts<'_>) -> Result<()> {
        let mut attempted = Changes::new();
        let sent: Result<()> = async {
            for batch in cookies.chunks(BATCH_SIZE) {
                let changes: Changes = batch
                    .iter()
                    .map(|cookie| {
                        (
                            identity(cookie),
                            (cookie["expires"] != 0).then(|| version(cookie)),
                        )
                    })
                    .collect();
                match &receipts {
                    Receipts::Saved(copies) => copies.stage(&changes).await?,
                    Receipts::Secondary {
                        baseline,
                        returning,
                    } => {
                        lock(baseline).stage(*returning, &changes);
                    }
                    Receipts::Clear => {}
                }
                attempted.extend(changes);
                let params = parameters(batch);
                match self {
                    Self::Background(connection) => {
                        connection.call(None, "Storage.setCookies", params).await?
                    }
                    Self::Desktop(page) => page.send(DESKTOP_WRITE, params).await?,
                };
            }
            Ok(())
        }
        .await;
        if attempted.is_empty() {
            return sent;
        }
        let complete = verify(&mut attempted, &self.read().await?);
        match receipts {
            Receipts::Saved(copies) => copies.confirm(&attempted).await?,
            Receipts::Secondary { baseline, .. } => lock(baseline).confirm(attempted),
            Receipts::Clear => {}
        }
        sent?;
        if !complete {
            return Err("The browser did not apply every cookie change.".into());
        }
        Ok(())
    }
}

pub(super) fn electron_cookie(cookie: &Value) -> bool {
    cookie["partitionKey"].is_null() && cookie["expires"] != 0
}

// A lost reply can only be resolved in the destination that received this exact cookie.
// Ordinary Electron writes expose fewer attributes than Chromium's debugger.
fn evidence(id: &str, cookie: &Value, desktop: bool) -> String {
    let digest = if desktop && electron_cookie(cookie) {
        fingerprint(&attributes(cookie))
    } else {
        version(cookie)
    };
    base16ct::lower::encode_string(&fingerprint(&json!([desktop, id, digest])))
}

impl Store {
    pub(super) async fn forget_cookie_copies(&self, site: Option<&str>) -> Result<()> {
        let digest = site.map(|site| base16ct::lower::encode_string(&site_digest(site)));
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "DELETE FROM preview_cookie_copies WHERE @site IS NULL OR site=@site",
                ),
                bindings: StatementBindings::Named(vec![nullable_text_binding(
                    "@site",
                    digest.as_deref(),
                )]),
                expected_row_count: None,
            }])
            .await?;
        Ok(())
    }
}

fn inventory_change(
    sql: &'static str,
    batch: &impl Serialize,
    expected_row_count: Option<usize>,
) -> Result<WriteStatement> {
    Ok(WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![text_binding(
            "@batch",
            &serde_json::to_string(batch)?,
        )]),
        expected_row_count,
    })
}

// A completed handoff owns the identity. Until then, distinguish an unanswered
// request from an observed write followed by an independent edit.
struct Previous {
    expected: Option<String>,
    verified: Option<String>,
}

impl Previous {
    fn complete(&self) -> bool {
        self.expected.is_none() && self.verified.is_none()
    }

    fn owns(&self, current: &str) -> bool {
        self.complete()
            || self.expected.as_deref() == Some(current)
            || self.verified.as_deref() == Some(current)
    }
}

pub(super) struct Copies<'a> {
    store: &'a Store,
    persistent: bool,
    sites: HashMap<String, (String, String)>,
    pending: HashSet<String>,
}

impl<'a> Copies<'a> {
    /// A retry skips already verified values and never expires an unrelated target cookie.
    pub(super) async fn reconcile(
        store: &'a Store,
        source: &Profile,
        target: &Profile,
        incoming: &mut Vec<Value>,
        existing: Vec<Value>,
    ) -> Result<Self> {
        let mut copies = Self {
            store,
            persistent: matches!(source, Profile::Shared) || matches!(target, Profile::Shared),
            sites: HashMap::new(),
            pending: HashSet::new(),
        };
        if !copies.persistent {
            return Ok(copies);
        }
        let desktop = matches!(target, Profile::Desktop);
        // A sequence of interrupted transfers can leave older receipts. Bound recovery to
        // identities present on either side of this handoff.
        let ids = incoming
            .iter()
            .chain(&existing)
            .map(|cookie| identity(cookie).encoded())
            .collect::<HashSet<_>>();
        let requested = serde_json::to_string(&ids)?;
        let previous = store
            .pool
            .read(ReadLength::Short, move |db| -> Result<_> {
                let mut query = db.prepare(
                    "SELECT identity,expected,verified FROM preview_cookie_copies
                     WHERE identity IN (SELECT value FROM json_each(?1))",
                )?;
                let mut rows = query.query([requested])?;
                let mut previous = HashMap::<String, Previous>::new();
                while let Some(row) = rows.next()? {
                    previous.insert(
                        row.get(0)?,
                        Previous {
                            expected: row.get(1)?,
                            verified: row.get(2)?,
                        },
                    );
                }
                Ok(previous)
            })
            .await?;
        let mut existing: HashMap<_, _> = existing
            .into_iter()
            .map(|cookie| (identity(&cookie).encoded(), cookie))
            .collect();
        let mut writes = Vec::new();
        for cookie in incoming.drain(..) {
            let key = identity(&cookie);
            let id = key.encoded();
            let prior = previous.get(&id);
            let current = existing
                .remove(&id)
                .map(|cookie| evidence(&id, &cookie, desktop));
            let expected = evidence(&id, &cookie, desktop);
            let identical = current.as_ref() == Some(&expected);
            let verified = prior.is_some_and(|record| record.verified.as_ref() == Some(&expected));
            if identical
                && !(desktop && electron_cookie(&cookie))
                && !prior.is_some_and(|record| record.owns(&expected))
            {
                // Readback alone cannot prove replacement of an identical unmanaged cookie.
                continue;
            }
            let site = base16ct::lower::encode_string(&key.site);
            copies.sites.insert(id.clone(), (site, expected));
            // A proven write needs no replay. Keep any later target edit or deletion
            // and let that host carry it back after a successful handoff.
            if verified {
                continue;
            }
            if !identical && !prior.is_some_and(Previous::complete) {
                copies.pending.insert(id);
            }
            writes.push(cookie);
        }
        for (id, mut cookie) in existing {
            if previous
                .get(&id)
                .is_some_and(|record| record.owns(&evidence(&id, &cookie, desktop)))
            {
                cookie["expires"] = 0.into();
                writes.push(cookie);
            }
        }
        *incoming = writes;
        Ok(copies)
    }

    /// Electron acknowledges every individual set before returning the checked count.
    pub(super) async fn electron(
        &self,
        cookies: &[PreviewCookie],
        send: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let mut changes = Changes::new();
        for cookie in cookies {
            let cookie = serde_json::to_value(cookie)?;
            changes.insert(identity(&cookie), Some(version(&cookie)));
        }
        self.stage(&changes).await?;
        send.await?;
        self.confirm(&changes).await
    }

    async fn stage(&self, changes: &Changes) -> Result<()> {
        let mut staged = HashMap::new();
        for key in changes.keys() {
            let id = key.encoded();
            if self.pending.contains(&id) {
                staged.insert(id.clone(), &self.sites[&id]);
            }
        }
        if !staged.is_empty() {
            self.store
                .writer
                .write(vec![inventory_change(
                    "INSERT INTO preview_cookie_copies(identity,site,expected)
                     SELECT key,value->>0,value->>1 FROM json_each(@batch) WHERE true
                     ON CONFLICT(identity) DO UPDATE SET expected=excluded.expected",
                    &staged,
                    Some(staged.len()),
                )?])
                .await?;
        }
        Ok(())
    }

    async fn confirm(&self, changes: &Changes) -> Result<()> {
        if !self.persistent {
            return Ok(());
        }
        let mut confirmed = HashMap::new();
        let mut removed = Vec::new();
        for (key, next) in changes {
            let id = key.encoded();
            if next.is_none() {
                removed.push(id);
            } else {
                confirmed.insert(id.clone(), &self.sites[&id]);
            }
        }
        let mut settled = Vec::new();
        if !confirmed.is_empty() {
            settled.push(inventory_change(
                "INSERT OR REPLACE INTO preview_cookie_copies(identity,site,verified)
                 SELECT key,value->>0,value->>1 FROM json_each(@batch)",
                &confirmed,
                Some(confirmed.len()),
            )?);
        }
        if !removed.is_empty() {
            settled.push(inventory_change(
                "DELETE FROM preview_cookie_copies
                 WHERE identity IN (SELECT value FROM json_each(@batch))",
                &removed,
                None,
            )?);
        }
        if !settled.is_empty() {
            self.store.writer.write(settled).await?;
        }
        Ok(())
    }

    /// Only the completed handoff gives the active host authority over future changes.
    pub(super) async fn commit(self) -> Result<()> {
        if self.persistent {
            let ids = self.sites.keys().collect::<Vec<_>>();
            self.store
                .writer
                .write(vec![
                    inventory_change(
                        "DELETE FROM preview_cookie_copies
                         WHERE identity NOT IN (SELECT value FROM json_each(@batch))",
                        &ids,
                        None,
                    )?,
                    super::statement(
                        "UPDATE preview_cookie_copies SET expected=NULL,verified=NULL
                         WHERE expected IS NOT NULL OR verified IS NOT NULL",
                    ),
                ])
                .await?;
        }
        Ok(())
    }
}
