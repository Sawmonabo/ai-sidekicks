//! Installing and updating a provider's command in one place. Each runs the provider's own
//! installer or updater as the person, keyed by provider and place; its stream sends the last
//! outcome first.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::attention::AttentionId;
use crate::jsonrpc::streaming::SubscribeAcknowledgmentResponse;
use crate::method::methods;
use crate::method_descriptor::EmptyPayload;
use crate::place::Place;
use crate::provider::id::ProviderId;
use crate::provider::settings::{ProviderPlaceRequest, ProviderVersion};
use crate::typescript::{Definition, TypeScriptModule, ts_constants};
use crate::wire::True;
use crate::wire::text::FreeFormText;

ts_constants! {
    /// The longest install failure reason: the installer's last lines, credentials removed.
    pub const PROVIDER_INSTALL_FAILURE_REASON_MAX_LEN: usize = 4096;
    /// The longest installer command a failed install shows.
    pub const PROVIDER_INSTALL_COMMAND_MAX_LEN: usize = 1024;
}

/// Settings checks the current command. A notification also names the specific release offered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct ProviderInstallUpdateRequest {
    /// The provider.
    pub provider: ProviderId,
    /// The same place as the command's reading.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "Place")]
    pub place: Option<Place>,
    /// The available build's attention id, absent on a request from Settings.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "AttentionId")]
    pub offer_id: Option<AttentionId>,
}

/// Where one provider's install in one place has got to. The install runs the provider's own
/// installer as the person, keyed by provider and place, and the stream's first message is the
/// last outcome in that place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum ProviderInstallProgress {
    /// The installer runs.
    Running {
        /// The provider.
        provider: ProviderId,
    },
    /// The installer finished.
    Installed {
        /// The provider.
        provider: ProviderId,
    },
    /// The installer failed.
    Failed {
        /// The provider.
        provider: ProviderId,
        /// The installer's last lines, credentials removed.
        reason: FreeFormText<PROVIDER_INSTALL_FAILURE_REASON_MAX_LEN>,
        /// The installer command, for the person to run.
        command: FreeFormText<PROVIDER_INSTALL_COMMAND_MAX_LEN>,
    },
}

/// Where one provider's update in one place has got to: `Update` on its row, or the service's own
/// run when the latest-version marker names a build the command does not resolve to. The outcome
/// is read from the version the command resolves to afterwards, and the stream's first message is
/// the last outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[garde(allow_unvalidated)]
pub enum ProviderInstallUpdateProgress {
    /// This command has no previous result. Remove the earlier command's outcome.
    Cleared {
        /// The provider.
        provider: ProviderId,
    },
    /// The update runs.
    Running {
        /// The provider.
        provider: ProviderId,
    },
    /// The command resolves to a newer build.
    Updated {
        /// The provider.
        provider: ProviderId,
        /// The version it left.
        from_version: ProviderVersion,
        /// The version it resolves to.
        to_version: ProviderVersion,
    },
    /// The command already resolves to the latest build.
    Current {
        /// The provider.
        provider: ProviderId,
        /// The version it resolves to.
        version: ProviderVersion,
    },
    /// The update failed or its result could not be confirmed.
    NotUpdated {
        /// The provider.
        provider: ProviderId,
        /// The update ran, but an installation change or missing reading prevented verification.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "True")]
        is_unconfirmed: Option<True>,
        /// The installed version, when reported.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "ProviderVersion")]
        version: Option<ProviderVersion>,
        /// The update's last lines, credentials removed.
        reason: FreeFormText<PROVIDER_INSTALL_FAILURE_REASON_MAX_LEN>,
        /// A manual command when the verified update route can be safely repeated.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::wire::present"
        )]
        #[schemars(with = "FreeFormText<PROVIDER_INSTALL_COMMAND_MAX_LEN>")]
        command: Option<FreeFormText<PROVIDER_INSTALL_COMMAND_MAX_LEN>>,
    },
    /// The install sits where only an administrator can write, so the person runs the command.
    NeedsAdministrator {
        /// The provider.
        provider: ProviderId,
        /// The update command, for the person to run.
        command: FreeFormText<PROVIDER_INSTALL_COMMAND_MAX_LEN>,
    },
}

methods! {
    /// Every `provider.install.*` and `provider.installUpdate.*` method: its name, how it answers,
    /// and its shapes.
    pub const PROVIDER_INSTALL_METHOD_DESCRIPTORS = [
        /// Starts a provider's installer.
        ProviderInstallStart = mutation "provider.install.start" {
            mutating: true,
            params: ProviderPlaceRequest,
            result: EmptyPayload,
            refusals: [
                ProviderNotFound,
                ProviderPlaceRequired,
                ProviderPlaceNotOffered,
                ProviderDistributionNotFound,
                ProviderDistributionNeedsWsl2,
                ProviderNoBuildForSystem,
            ],
        },
        /// Streams a provider's install, its last outcome first.
        ProviderInstallSubscribe = subscription "provider.install.subscribe" {
            mutating: false,
            params: ProviderPlaceRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: ProviderInstallProgress,
            refusals: [
                ProviderNotFound,
                ProviderPlaceRequired,
                ProviderPlaceNotOffered,
                ProviderDistributionNotFound,
                ProviderDistributionNeedsWsl2,
            ],
        },
        /// Stops a provider's installer and everything it started.
        ProviderInstallStop = mutation "provider.install.stop" {
            mutating: true,
            params: ProviderPlaceRequest,
            result: EmptyPayload,
            refusals: [
                ProviderNotFound,
                ProviderPlaceRequired,
                ProviderPlaceNotOffered,
                ProviderDistributionNotFound,
                ProviderDistributionNeedsWsl2,
            ],
        },
        /// Updates a provider's command in one place.
        ProviderInstallUpdateStart = mutation "provider.installUpdate.start" {
            mutating: true,
            params: ProviderInstallUpdateRequest,
            result: EmptyPayload,
            refusals: [
                ProviderNotFound,
                ProviderPlaceRequired,
                ProviderPlaceNotOffered,
                ProviderDistributionNotFound,
                ProviderDistributionNeedsWsl2,
                ProviderNotInstalled,
                ProviderNoBuildForSystem,
                ProviderUpdateOfferChanged,
            ],
        },
        /// Streams a provider's update in one place, its last outcome first.
        ProviderInstallUpdateSubscribe = subscription "provider.installUpdate.subscribe" {
            mutating: false,
            params: ProviderPlaceRequest,
            result: SubscribeAcknowledgmentResponse,
            emission: ProviderInstallUpdateProgress,
            refusals: [
                ProviderNotFound,
                ProviderPlaceRequired,
                ProviderPlaceNotOffered,
                ProviderDistributionNotFound,
                ProviderDistributionNeedsWsl2,
            ],
        },
    ];
}

/// The TypeScript module of a provider's install and update.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "provider/install",
    doc: "The `provider.install.*` and `provider.installUpdate.*` methods: installing and updating \
          a provider's command in one place.",
    definitions: &[
        Definition::read::<ProviderInstallProgress>(),
        Definition::read::<ProviderInstallUpdateRequest>(),
        Definition::read::<ProviderInstallUpdateProgress>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[&PROVIDER_INSTALL_METHOD_DESCRIPTORS],
};
