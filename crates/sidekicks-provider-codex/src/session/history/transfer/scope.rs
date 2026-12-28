//! Preserve exactly the creator restrictions applied by Codex's local history reader.
//! A physical prefix can impose an additional restriction on the relocated history.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::auth_status::AccountScope;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Restrictions {
    scoped: bool,
    user: Option<String>,
    account: Option<String>,
}

impl Restrictions {
    pub(super) fn include(&mut self, meta: &Value, scope: &AccountScope) -> io::Result<()> {
        for field in ["creator_user_id", "creator_account_id"] {
            if !meta[field].is_null() && meta[field].as_str().is_none_or(str::is_empty) {
                return Err(denied());
            }
        }
        if meta["account_scoped"].is_null() || meta["account_scoped"] == false {
            return Ok(());
        }
        if meta["account_scoped"] != true {
            return Err(denied());
        }
        self.scoped = true;
        for (field, current, saved) in [
            ("creator_user_id", &scope.user, &mut self.user),
            ("creator_account_id", &scope.account, &mut self.account),
        ] {
            if !meta[field].is_null() {
                let value = meta[field]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .ok_or_else(denied)?;
                if current.as_deref() != Some(value) {
                    return Err(denied());
                }
                *saved = Some(digest(value));
            }
        }
        Ok(())
    }

    pub(super) fn restore(&self, meta: &mut Value, scope: &AccountScope) -> io::Result<()> {
        if self.scoped {
            meta["account_scoped"] = json!(true);
        }
        for (field, current, saved) in [
            ("creator_user_id", &scope.user, &self.user),
            ("creator_account_id", &scope.account, &self.account),
        ] {
            if let Some(saved) = saved {
                let value = current.as_deref().ok_or_else(denied)?;
                if !self.scoped
                    || digest(value) != *saved
                    || !meta[field].is_null() && meta[field] != value
                {
                    return Err(denied());
                }
                meta[field] = json!(value);
            }
        }
        Restrictions::default().include(meta, scope)?;
        Ok(())
    }
}

fn digest(value: &str) -> String {
    base16ct::lower::encode_string(&Sha256::digest(value.as_bytes()))
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}
