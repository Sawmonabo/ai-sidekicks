//! A provider's new build as an attention entry: the build its command moved to, or a newer build
//! the provider was kept from taking. It belongs to no session, never counts, and no notification
//! carries it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::attention::{AttentionId, InformationalSeverity};
use crate::place::Place;
use crate::provider::id::ProviderId;
use crate::provider::settings::ProviderVersion;
use crate::web_address::HttpsAddress;
use crate::wire::instant::WireInstant;
use crate::wire::literal;
use crate::wire::text::NonEmptyText;

literal! {
    /// The trigger of a provider's new build.
    pub enum ProviderBuildTrigger = "providerBuild";
    /// The banner state of an entry no notification carries.
    pub enum WithheldBannerState = "withheld";
}

fn release_notes_go_with_a_move(has_from_version: bool, has_address: bool) -> garde::Result {
    if has_from_version == has_address {
        Ok(())
    } else {
        Err(garde::Error::new(
            "releaseNotesAddress and fromVersion are present together",
        ))
    }
}

/// A provider's new build: the build its command moved from and to, with the address of the
/// provider's own release notes for the new build, or a build only available, with neither.
/// Versions are as the command printed them, never ordered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(extend("dependentRequired" = {
    "fromVersion": ["releaseNotesAddress"],
    "releaseNotesAddress": ["fromVersion"],
}))]
pub struct AttentionProviderBuild {
    /// The provider.
    pub provider: ProviderId,
    /// The installation's place on Windows, absent on a single-place system.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// The build the command moved from; absent on a build only available.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "ProviderVersion")]
    pub from_version: Option<ProviderVersion>,
    /// The new build.
    pub to_version: ProviderVersion,
    /// The provider's official release notes for the new build; present exactly with
    /// `fromVersion`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "HttpsAddress<{ usize::MAX }>")]
    #[garde(custom(|address: &Option<HttpsAddress<{ usize::MAX }>>, (): &()| {
        release_notes_go_with_a_move(self.from_version.is_some(), address.is_some())
    }))]
    pub release_notes_address: Option<HttpsAddress<{ usize::MAX }>>,
}

/// A provider's new build in the notifications list: listed once under `Earlier`, never counted,
/// and never sent anywhere. It carries no session, run, source event, resolution, web-address
/// state or seen fact, so a member naming one is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
#[schemars(inline)]
pub struct AttentionProviderBuildItem {
    /// The entry, the same as its moment id.
    pub id: AttentionId,
    /// `providerBuild:` and 32 hex digits of the BLAKE3 hash of the installation and build.
    pub moment_id: AttentionId,
    /// Always `providerBuild`.
    pub trigger: ProviderBuildTrigger,
    /// Always `informational`.
    pub severity: InformationalSeverity,
    /// The provider's name.
    pub display_name: NonEmptyText,
    /// What follows the name: `updated · <from> → <to>`, or `<to> available`.
    pub state_word: NonEmptyText,
    /// The build.
    #[garde(dive)]
    pub provider_build: AttentionProviderBuild,
    /// When the build was recorded.
    #[garde(dive)]
    pub created_at: WireInstant,
    /// Always `withheld`: no banner is raised for it.
    pub banner_state: WithheldBannerState,
}
