//! The local directory selected for each distribution. Persist its identity
//! after the guest publishes its marked local folder and before admitting a caller.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountNotification;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::{ProviderAccountRegistry, RegisteredAccount};
use crate::account::credential_home::StagedFolder;
use crate::account::usage_turns::credential_generation_binding;

/// Placements in order of first use. Only their names appear on the public wire.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<Placement>")]
pub struct HomePlacements(Vec<Placement>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Placement {
    place: WslPlace,
    folder: StagedFolder,
}

impl TryFrom<Vec<Placement>> for HomePlacements {
    type Error = io::Error;

    fn try_from(placements: Vec<Placement>) -> io::Result<Self> {
        let mut seen = HashSet::new();
        for placement in &placements {
            if placement.folder.is_ambiguous() || !seen.insert(&placement.place) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(Self(placements))
    }
}

impl HomePlacements {
    /// Whether the account has no distribution copy.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the account has a local copy in this distribution.
    pub fn contains(&self, place: &WslPlace) -> bool {
        self.selection(place).is_some()
    }

    /// The locations shown for an account, without any private folder information.
    pub fn places(&self) -> impl Iterator<Item = &WslPlace> {
        self.0.iter().map(|entry| &entry.place)
    }

    /// Record a newly selected private home. Only a matching prior selection
    /// can be replaced, including when a restore rebuilds a missing profile.
    pub fn set_selection(
        &mut self,
        place: &WslPlace,
        prior: Option<StagedFolder>,
        folder: StagedFolder,
    ) -> io::Result<()> {
        if folder.is_ambiguous() || self.selection(place) != prior {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some(existing) = self.0.iter_mut().find(|entry| entry.place == *place) {
            existing.folder = folder;
        } else {
            self.0.push(Placement {
                place: place.clone(),
                folder,
            });
        }
        Ok(())
    }

    /// The local profile and the account directory that originally held it.
    pub fn selection(&self, place: &WslPlace) -> Option<StagedFolder> {
        self.0
            .iter()
            .find(|entry| entry.place == *place)
            .map(|entry| entry.folder)
    }
}

impl ProviderAccountRegistry {
    /// A guest uses only the native sign-in the caller selected. Check the row
    /// again after the guest answers, including the folder just published.
    pub(crate) async fn check_guest_selection(
        &self,
        account: &RegisteredAccount,
        place: &WslPlace,
        published: Option<StagedFolder>,
    ) -> io::Result<RegisteredAccount> {
        let id = account.account_id.clone();
        let current = self.read(id.clone()).await.map_err(io::Error::other)?;
        if current.provider != account.provider
            || current.credential_home != account.credential_home
            || current.credential_generation != account.credential_generation
            || published.is_some() && current.distribution_homes.selection(place) != published
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let data = self.data_folder.clone();
        let descriptor = self
            .provider_descriptor(&current.provider)
            .ok_or(io::ErrorKind::NotFound)?;
        let home = current.credential_home.clone();
        if !run_on_blocking_thread(move || home.verify(&data, &id, Some(descriptor)))
            .await
            .map_err(io::Error::other)?
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(current)
    }

    /// Only a successful first publication adds a place. The native sign-in,
    /// its generation, and its existing distribution list must still agree.
    pub(crate) async fn record_distribution_home(
        &self,
        account: &RegisteredAccount,
        place: &WslPlace,
        folder: StagedFolder,
    ) -> io::Result<()> {
        let current = self.check_guest_selection(account, place, None).await?;
        let previous = &current.distribution_homes;
        if let Some(expected) = previous.selection(place) {
            return if expected == folder {
                Ok(())
            } else {
                Err(io::ErrorKind::InvalidData.into())
            };
        }
        let path = current
            .credential_home
            .path()
            .to_str()
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut next = previous.clone();
        next.set_selection(place, None, folder)?;
        self.write(vec![WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE provider_accounts SET distribution_homes = @next
                  WHERE account_id = @id AND removal_intent = 0 AND provider = @provider
                    AND credential_generation = @generation AND credential_home_path = @path
                    AND credential_home_identity = @owner AND distribution_homes = @previous",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@id", account.account_id.as_str()),
                text_binding("@provider", account.provider.as_str()),
                credential_generation_binding("@generation", account.credential_generation),
                text_binding("@path", path),
                text_binding("@owner", &account.credential_home.identity()?.to_stored()?),
                text_binding("@previous", &serde_json::to_string(previous)?),
                text_binding("@next", &serde_json::to_string(&next)?),
            ]),
            expected_row_count: Some(1),
        }])
        .await
        .map_err(io::Error::other)?;
        if let Some(publisher) = &self.publisher {
            if let Err(error) = self
                .check_guest_selection(account, place, Some(folder))
                .await
            {
                self.publication().await.resync();
                return Err(error);
            }
            let publication = self.publication().await;
            let updated = publication
                .read(account.account_id.clone())
                .await
                .map_err(io::Error::other)?;
            publisher.publish(ProviderAccountNotification::AccountChanged {
                account: updated.to_provider_account(),
            });
        }
        Ok(())
    }
}
