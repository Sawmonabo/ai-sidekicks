//! Only previously synchronized cookies can propagate a deletion across the two saved profiles.
//! Persist only fingerprints. Pending writes need a match in the destination inventory.

use std::borrow::Cow;
use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};

use super::{Profile, domain};
use crate::cdp::{Result, field};
use crate::pages::Store;

fn site_digest(site: &str) -> String {
    base16ct::lower::encode_string(&Sha256::digest(site.as_bytes()))
}

/// Chrome distinguishes cookies by name, domain, path and the complete partition key.
pub(super) fn identity(cookie: &Value) -> [u8; 32] {
    let key = json!([
        cookie["domain"],
        cookie["path"],
        cookie["name"],
        cookie["partitionKey"]["topLevelSite"],
        cookie["partitionKey"]["hasCrossSiteAncestor"],
    ]);
    fingerprint(&key)
}

/// The sandbox baseline and the two saved inventories use the same digest.
pub(super) fn fingerprint(value: &Value) -> [u8; 32] {
    Sha256::digest(value.to_string().as_bytes()).into()
}

fn key(cookie: &Value) -> String {
    base16ct::lower::encode_string(&identity(cookie))
}

// A lost reply can only be resolved in the destination that received this exact cookie.
// Include the fields common to the debugger and the desktop cookie API.
fn evidence(id: &str, cookie: &Value, desktop: bool) -> String {
    base16ct::lower::encode_string(&fingerprint(&json!([
        desktop,
        id,
        cookie["value"],
        cookie["secure"],
        cookie["httpOnly"],
        cookie["sameSite"],
        cookie["expires"].as_f64(),
    ])))
}

impl Store {
    pub(super) async fn forget_cookie_copies(&self, site: Option<&str>) -> Result<()> {
        let digest = site.map(site_digest);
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

pub(super) struct Copies<'a> {
    store: &'a Store,
    sites: HashMap<String, String>,
    // Unmanaged identities only. An identical destination needs a positive acknowledgment.
    pending: HashMap<String, Option<String>>,
}

impl<'a> Copies<'a> {
    /// Read each inventory once. An unrelated destination cookie is never a deletion candidate.
    pub(super) async fn reconcile(
        store: &'a Store,
        source: &Profile,
        target: &Profile,
        incoming: &mut Vec<Value>,
        existing: Vec<Value>,
    ) -> Result<Self> {
        let mut copies = Self {
            store,
            sites: HashMap::new(),
            pending: HashMap::new(),
        };
        if !matches!(source, Profile::Shared) && !matches!(target, Profile::Shared) {
            return Ok(copies);
        }
        let desktop = matches!(target, Profile::Desktop);
        let previous = store
            .pool
            .read(ReadLength::Short, |db| -> Result<_> {
                let mut query =
                    db.prepare("SELECT identity,expected FROM preview_cookie_copies")?;
                let mut rows = query.query([])?;
                let mut previous = HashMap::<String, Option<String>>::new();
                while let Some(row) = rows.next()? {
                    previous.insert(row.get(0)?, row.get(1)?);
                }
                Ok(previous)
            })
            .await?;
        for cookie in incoming.iter() {
            let id = key(cookie);
            if !matches!(previous.get(&id), Some(None)) {
                copies
                    .pending
                    .insert(id.clone(), Some(evidence(&id, cookie, desktop)));
            }
            copies
                .sites
                .insert(id, site_digest(domain(field(cookie, "domain")?)));
        }
        let mut recovered = Vec::new();
        for mut cookie in existing {
            let id = key(&cookie);
            let current = evidence(&id, &cookie, desktop);
            // Identical pre-existing state proves nothing about an unanswered request.
            if let Some(expected) = copies.pending.get_mut(&id)
                && expected.as_ref() == Some(&current)
            {
                *expected = None;
            }
            match previous.get(&id) {
                Some(None) => {}
                Some(Some(expected)) if expected == &current => {
                    recovered.push(id.clone());
                    copies.pending.remove(&id);
                }
                _ => continue,
            }
            if !copies.sites.contains_key(&id) {
                cookie["expires"] = 0.into();
                incoming.push(cookie);
            }
        }
        if !recovered.is_empty() {
            store
                .writer
                .write(vec![inventory_change(
                    "UPDATE preview_cookie_copies SET expected=NULL
                 WHERE identity IN (SELECT value FROM json_each(@batch))",
                    &recovered,
                    Some(recovered.len()),
                )?])
                .await?;
        }
        Ok(copies)
    }

    /// Stage only this request's new or changed identities before its first possible write.
    /// A later batch can fail independently, even if this response was acknowledged.
    pub(super) async fn batch<C: Serialize, T>(
        &self,
        cookies: &[C],
        send: impl Future<Output = Result<T>>,
    ) -> Result<()> {
        let mut staged = HashMap::new();
        let mut confirmed = HashMap::new();
        let mut removed = Vec::new();
        for cookie in cookies {
            let cookie = serde_json::to_value(cookie)?;
            let id = key(&cookie);
            if let Some(expected) = self.pending.get(&id) {
                let site = &self.sites[&id];
                if let Some(expected) = expected {
                    staged.insert(id.clone(), (site, expected));
                }
                confirmed.insert(id, site);
            } else if cookie["expires"] == 0 {
                removed.push(id);
            }
        }
        if !staged.is_empty() {
            self.store
                .writer
                .write(vec![inventory_change(
                    "INSERT OR REPLACE INTO preview_cookie_copies(identity,site,expected)
                 SELECT key,value->>0,value->>1 FROM json_each(@batch)",
                    &staged,
                    Some(staged.len()),
                )?])
                .await?;
        }
        send.await?;
        let mut settled = Vec::new();
        if !confirmed.is_empty() {
            settled.push(inventory_change(
                "INSERT OR REPLACE INTO preview_cookie_copies(identity,site)
                 SELECT key,value FROM json_each(@batch)",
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

    /// Drop obsolete evidence only once every request has settled.
    pub(super) async fn commit(self) -> Result<()> {
        self.store
            .writer
            .write(vec![inventory_change(
                "DELETE FROM preview_cookie_copies
             WHERE identity NOT IN (SELECT key FROM json_each(@batch))",
                &self.sites,
                None,
            )?])
            .await?;
        Ok(())
    }
}
