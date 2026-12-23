//! A session's inbox addresses, one per place where a provider that messages other sessions is
//! installed, the session's own place first. Each is derived from the session id alone, so it
//! reads the same whether or not a process runs for the session, for the session's whole life.

use std::sync::Arc;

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

    /// Lists the session's own place first and each other place once. A daemon without an
    /// inbox driver has no addresses to publish.
    pub fn addresses_of(
        &self,
        session_id: &SessionId,
        own_place: Option<&Place>,
    ) -> SessionAddresses {
        let mut addresses = Vec::new();
        if let Some(addresser) = &self.addresser {
            let own_place = own_place.or(self.own_system.as_ref());
            let distributions = addresser.distribution_inboxes(session_id);
            let name_places = self.has_wsl_distribution
                || matches!(own_place, Some(Place::Wsl(_)))
                || !distributions.is_empty();
            let address_in = |place: Option<&Place>| SessionAddress {
                address: addresser.session_inbox_address(session_id, place),
                place: place.cloned().filter(|_| name_places),
            };
            addresses.push(address_in(own_place));
            if name_places {
                for place in self.installed_places.iter().cloned().chain(
                    distributions
                        .into_iter()
                        .map(|place| Some(Place::Wsl(place))),
                ) {
                    if !addresses.iter().any(|address| address.place == place) {
                        addresses.push(address_in(place.as_ref()));
                    }
                }
            }
        }
        SessionAddresses::new(addresses).expect("the address list accepts any length")
    }
}
