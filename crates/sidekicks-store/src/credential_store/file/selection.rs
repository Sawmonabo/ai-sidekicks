//! Pin the items file read for a change and recheck it before publication or removal.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_platforms::{FileFacts, file_facts_of};
use zeroize::Zeroizing;

use super::{ITEMS_FILE_NAME, ItemsForm, ItemsText, Publication, file_failure};
use crate::credential_store::KeychainRefusal;
use crate::credential_store::items::is_probe;
use crate::credential_store::place::item_changed;
use crate::credential_store::service::KeychainService;
use crate::data_folder::removal::RemovalRoot;

/// Keep the file read for an update open until the final change check.
pub(super) struct SelectedFile {
    file: File,
    facts: FileFacts,
}

impl SelectedFile {
    /// Select a single regular file under the original root. Refuse any other occupant.
    pub(super) fn open(root: &RemovalRoot) -> io::Result<Option<Self>> {
        Ok(root
            .held()?
            .open_isolated_file(root.path(), Path::new(ITEMS_FILE_NAME))?
            .map(|(file, facts)| Self { file, facts }))
    }

    /// Read the selected file and verify it still names these bytes. Never
    /// include a parse error that could quote secret text in a refusal.
    pub(super) fn read(&self, root: &RemovalRoot) -> Result<ItemsText, KeychainRefusal> {
        let length = usize::try_from(self.facts.size).map_err(file_failure)?;
        let mut bytes = Zeroizing::new(Vec::new());
        bytes.try_reserve_exact(length).map_err(file_failure)?;
        bytes.resize(length, 0);
        (&self.file).read_exact(&mut bytes).map_err(file_failure)?;
        self.verify(root).map_err(file_failure)?;
        serde_json::from_slice(&bytes).map_err(|_quotes_the_text| {
            KeychainRefusal::new(
                KeychainRefusalCause::Unavailable,
                format!(
                    "{} is not an items file, so it is left as it is",
                    root.path().join(ITEMS_FILE_NAME).display()
                ),
            )
        })
    }

    /// Only plain check items can remain after a move back to the login keychain.
    /// Refuse an unexpected service, account or value, even in the probe service.
    pub(super) fn require_probes(&self, root: &RemovalRoot) -> Result<(), KeychainRefusal> {
        let text = self.read(root)?;
        if text.form != ItemsForm::Plain
            || text.items.len() != 1
            || !text
                .items
                .get(KeychainService::Probe.as_str())
                .is_some_and(|entries| {
                    !entries.is_empty()
                        && entries
                            .iter()
                            .all(|(account, value)| is_probe(account, value))
                })
        {
            return Err(item_changed());
        }
        Ok(())
    }

    /// Fail if the name, identity or file facts changed.
    pub(super) fn verify(&self, root: &RemovalRoot) -> io::Result<()> {
        if Self::open(root)?.is_none_or(|current| current.facts != self.facts)
            || file_facts_of(&self.file)? != self.facts
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Remove only this selection if the caller's check still succeeds.
    /// Report the unlink before any subsequent folder flush failure.
    pub(super) fn remove(
        self,
        root: &RemovalRoot,
        published: Option<Publication>,
        check: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let parent = root.held()?;
        if !parent.remove_swept_file_while(
            root.path(),
            Path::new(ITEMS_FILE_NAME),
            &self.file,
            || {
                check()?;
                root.verify()?;
                Ok(file_facts_of(&self.file)? == self.facts)
            },
        )? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        drop(self);
        if let Some(published) = published {
            // The unlink landed even if its folder flush now fails.
            published.confirm();
            parent.flush(root.path())?;
        }
        Ok(())
    }
}
