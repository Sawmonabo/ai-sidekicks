//! Only previously synchronized cookies can propagate a deletion across the two saved profiles.
//! Persist opaque identity and site digests, never cookie names, values or partition keys.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde_json::Value;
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
    let key = serde_json::json!([
        cookie["domain"],
        cookie["path"],
        cookie["name"],
        cookie["partitionKey"]["topLevelSite"],
        cookie["partitionKey"]["hasCrossSiteAncestor"],
    ]);
    Sha256::digest(key.to_string().as_bytes()).into()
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

pub(super) struct Copies(HashMap<String, String>);

impl Copies {
    /// Read each inventory once. An unrelated destination cookie is never a deletion candidate.
    pub(super) async fn reconcile(
        store: &Store,
        profile: &Profile,
        incoming: &mut Vec<Value>,
        existing: Vec<Value>,
    ) -> Result<Self> {
        let mut copies = HashMap::new();
        if !matches!(profile, Profile::Shared) {
            return Ok(Self(copies));
        }
        for cookie in incoming.iter() {
            copies.insert(
                base16ct::lower::encode_string(&identity(cookie)),
                site_digest(domain(field(cookie, "domain")?)),
            );
        }
        let previous = store
            .pool
            .read(ReadLength::Short, |db| -> Result<_> {
                let mut query = db.prepare("SELECT identity FROM preview_cookie_copies")?;
                let mut rows = query.query([])?;
                let mut previous = HashSet::<String>::new();
                while let Some(row) = rows.next()? {
                    previous.insert(row.get(0)?);
                }
                Ok(previous)
            })
            .await?;
        for mut cookie in existing {
            let key = base16ct::lower::encode_string(&identity(&cookie));
            if previous.contains(&key) && !copies.contains_key(&key) {
                cookie["expires"] = 0.into();
                incoming.push(cookie);
            }
        }
        Ok(Self(copies))
    }

    pub(super) async fn commit(self, store: &Store) -> Result<()> {
        store
            .writer
            .write(vec![
                super::statement("DELETE FROM preview_cookie_copies"),
                WriteStatement {
                    sql: Cow::Borrowed(
                        "INSERT INTO preview_cookie_copies(identity,site)
                     SELECT key,value FROM json_each(@copies)",
                    ),
                    bindings: StatementBindings::Named(vec![text_binding(
                        "@copies",
                        &serde_json::to_string(&self.0)?,
                    )]),
                    expected_row_count: Some(self.0.len()),
                },
            ])
            .await?;
        Ok(())
    }
}
