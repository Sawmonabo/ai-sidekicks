//! A session's inboxes, the session's own place first. Each address lasts across process
//! restarts. A distribution supplies its own path while it can serve that address.

use std::sync::Arc;

use futures::stream::{self, BoxStream, StreamExt as _};
use sidekicks_contracts::place::{Place, WindowsPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::{SessionAddress, SessionAddresses};
use sidekicks_platforms::PathRules;
use sidekicks_provider::port::session_inbox_address::SessionInboxAddresser;

/// A place listed for a computer whose own system cannot hold it: on Windows every place, the
/// computer's own system included, is named, and on macOS and Linux none is.
#[derive(Debug, thiserror::Error)]
#[error("{place:?} is not a place on a computer whose own system follows {native_rules:?} rules")]
pub struct ForeignPlaceError {
    /// The place listed.
    pub(crate) place: Option<Place>,
    /// The rules of the computer's own system.
    pub(crate) native_rules: PathRules,
}

/// Composes each session's inbox addresses on this computer.
pub struct SessionInboxAddresses {
    /// The computer's own system: `windows` on Windows, `None` on macOS and Linux.
    own_system: Option<Place>,
    /// The places a messaging provider is installed in, each once.
    installed_places: Vec<Option<Place>>,
    /// Whether the computer has a WSL 2 distribution, whether or not a provider is installed there.
    has_wsl_distribution: bool,
    /// Absent when no registered driver uses inboxes.
    addresser: Option<Arc<dyn SessionInboxAddresser>>,
}

impl SessionInboxAddresses {
    /// Composes addresses in the places served by the driver. Refuses an unnamed place on
    /// Windows or a named place elsewhere.
    pub fn new(
        native_rules: PathRules,
        installed_places: Vec<Option<Place>>,
        has_wsl_distribution: bool,
        addresser: Option<Arc<dyn SessionInboxAddresser>>,
    ) -> Result<Self, ForeignPlaceError> {
        let is_windows = native_rules == PathRules::Windows;
        if let Some(place) = installed_places
            .iter()
            .find(|place| place.is_some() != is_windows)
        {
            return Err(ForeignPlaceError {
                place: place.clone(),
                native_rules,
            });
        }
        Ok(Self {
            own_system: is_windows.then_some(Place::Windows(WindowsPlace::Value)),
            installed_places,
            has_wsl_distribution,
            addresser,
        })
    }

    /// Subscribe before reading to catch binds and releases that race the snapshot.
    pub fn changes(&self, session_id: SessionId) -> BoxStream<'static, ()> {
        self.addresser.as_ref().map_or_else(
            || stream::pending().boxed(),
            |addresser| addresser.address_changes(session_id),
        )
    }

    /// Lists the session's own place first and each other place once. A daemon without an
    /// inbox driver has no addresses to publish.
    pub fn addresses_of(&self, session_id: &SessionId) -> SessionAddresses {
        let mut addresses = Vec::new();
        if let Some(addresser) = &self.addresser {
            let bound = addresser.bound_inboxes(session_id);
            let owner = bound.owner.map(Place::Wsl);
            let own_place = owner.as_ref().or(self.own_system.as_ref());
            let distributions = bound.distributions;
            let name_places = self.has_wsl_distribution
                || matches!(own_place, Some(Place::Wsl(_)))
                || !distributions.is_empty();
            let native = self.own_system.as_ref();
            if (own_place == native || self.installed_places.contains(&self.own_system))
                && let Some(address) = bound.native
            {
                addresses.push(SessionAddress {
                    address,
                    place: native.cloned().filter(|_| name_places),
                });
            }
            addresses.extend(
                distributions
                    .into_iter()
                    .map(|(place, address)| SessionAddress {
                        place: Some(Place::Wsl(place)),
                        address,
                    }),
            );
            if matches!(own_place, Some(Place::Wsl(_)))
                && let Some(index) = addresses
                    .iter()
                    .position(|row| row.place.as_ref() == own_place)
            {
                addresses[..=index].rotate_right(1);
            }
        }
        SessionAddresses::new(addresses).expect("the address list accepts any length")
    }
}
