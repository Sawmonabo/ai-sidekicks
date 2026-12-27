//! The installed command and the actual version transition of a live session.

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::settings::ProviderVersion;

use super::DriverResumeResult;

/// The current installation, including on a recheck after a failed or deferred move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderBuildTarget {
    /// Only sessions in this distribution move. Absent for the native command.
    pub place: Option<WslPlace>,
    /// The version identified by checking the selected command.
    pub to_version: ProviderVersion,
}

/// The versions either side of a provider build move.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderBuildChange {
    /// The same place as the target.
    pub place: Option<WslPlace>,
    /// The version the session ran on.
    pub from_version: ProviderVersion,
    /// The version the session moves to.
    pub to_version: ProviderVersion,
}

impl ProviderBuildTarget {
    /// The version the resumed binding reports, even when the installed
    /// command changed again after the move was requested.
    pub fn resumed(place: Option<WslPlace>, result: &DriverResumeResult) -> Option<Self> {
        let DriverResumeResult::Resumed {
            spawned_version, ..
        } = result
        else {
            return None;
        };
        let version = spawned_version.cli_version.parsed_version.as_ref()?;
        Some(Self {
            place,
            to_version: ProviderVersion::new(version.clone()).ok()?,
        })
    }

    /// Compare the actual process with the installation. Neither an unidentified
    /// process nor one already on the installed build needs a move.
    pub fn change_from(&self, running: Option<&str>) -> Option<ProviderBuildChange> {
        let running = running.filter(|version| *version != self.to_version.as_str())?;
        Some(ProviderBuildChange {
            place: self.place.clone(),
            from_version: ProviderVersion::new(running.to_owned()).ok()?,
            to_version: self.to_version.clone(),
        })
    }
}

impl ProviderBuildChange {
    /// The installed command can change again before resume. Record only the
    /// transition the new binding confirms.
    pub fn landed_on(&self, result: &DriverResumeResult) -> Option<Self> {
        ProviderBuildTarget::resumed(self.place.clone(), result)?
            .change_from(Some(self.from_version.as_str()))
    }
}
