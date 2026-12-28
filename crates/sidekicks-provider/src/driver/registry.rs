//! The live drivers, one per registered provider in the table's order, and the capability gate. A
//! provider id a request or a provider message brings in is checked here: one no driver answers is
//! refused `provider.notFound`. The gate and the contract version read the capability snapshot the
//! start or a refresh recorded, never the driver or the database, and the gate fails closed: a flag
//! is supported only when a recorded snapshot declares it, and a provider not read yet is
//! unavailable. A steer is not gated here, since it is how the run queue delivers a held message.

use std::io;
use std::sync::{Arc, RwLock};

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::capabilities::ProviderLeg;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use tokio::sync::watch;

use crate::driver::capabilities::{DriverCapabilities, DriverCapabilityFlag};
use crate::driver::contract::ProviderDriver;
use crate::driver::contract::error::PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE;
use crate::driver::daemon_stop::RecordedServicesStop;
use crate::driver::{DriverServices, ProviderDescriptor, ProviderRegistration};
use crate::service_log::RunningServiceLog;

/// A driver, its provider's fixed facts and the capability snapshot recorded for it.
struct RegisteredDriver {
    /// The provider the driver answers.
    provider: ProviderId,
    /// The provider's fixed facts.
    descriptor: &'static ProviderDescriptor,
    /// The live driver.
    driver: Arc<dyn ProviderDriver>,
    /// The capabilities its last read reported, `None` until the provider check records one; the
    /// lock is held only for a read or a write of the snapshot.
    capabilities: RwLock<Option<DriverCapabilities>>,
    /// Ends the lasting services the provider's records name, `None` for a provider that keeps
    /// none.
    stop_recorded_services: Option<RecordedServicesStop>,
}

/// Holds the registered drivers in the table's order and gates capability-bound calls on their
/// recorded flags.
pub struct ProviderRegistry {
    /// Executes saved hook handlers the provider does not run on its own.
    pub agent_hooks: crate::port::agent_hook::AgentHookPort,
    /// The same pack reader the drivers use, for checking picks before a process starts.
    pub session_packs: crate::driver::session_pack::SessionPacks,
    /// The drivers in table order; a short list, scanned.
    drivers: Vec<RegisteredDriver>,
    // A refresh may change the command version even when all the same flags are on.
    capability_changes: watch::Sender<()>,
}

impl ProviderRegistry {
    /// Builds every provider in `table`, in its order, from the one bundle of shared services. A
    /// build does no I/O and starts no process, so it cannot fail.
    pub fn register_from(table: &[ProviderRegistration], services: &DriverServices) -> Self {
        Self {
            agent_hooks: Arc::clone(&services.ports.agent_hooks),
            session_packs: Arc::clone(&services.ports.session_packs),
            capability_changes: watch::Sender::new(()),
            drivers: table
                .iter()
                .map(|registration| RegisteredDriver {
                    provider: registration.descriptor.provider_id(),
                    descriptor: registration.descriptor,
                    driver: (registration.build)(services),
                    capabilities: RwLock::new(None),
                    stop_recorded_services: registration
                        .recorded_services
                        .map(|services| services.stop),
                })
                .collect(),
        }
    }

    /// The registered entry for `provider`, refused `provider.notFound` when no driver answers it.
    fn entry(&self, provider: &ProviderId) -> Result<&RegisteredDriver, DomainError> {
        self.drivers
            .iter()
            .find(|registered| registered.provider == *provider)
            .ok_or_else(|| provider_not_found(provider))
    }

    /// Records the capabilities `provider`'s read reported, replacing the earlier snapshot. Refused
    /// `provider.notFound` when no driver answers it.
    pub fn record_capabilities(
        &self,
        provider: &ProviderId,
        capabilities: DriverCapabilities,
    ) -> Result<(), DomainError> {
        *self
            .entry(provider)?
            .capabilities
            .write()
            .expect("no snapshot writer panics holding the lock") = Some(capabilities);
        self.capability_changes.send_replace(());
        Ok(())
    }

    /// Wakes after a capability snapshot is replaced. A reader takes the latest values each time.
    pub fn watch_capabilities(&self) -> watch::Receiver<()> {
        self.capability_changes.subscribe()
    }

    /// The contract version `provider`'s recorded snapshot declares, `None` until a snapshot is
    /// recorded; refused `provider.notFound` when no driver answers it.
    pub fn contract_version(
        &self,
        provider: &ProviderId,
    ) -> Result<Option<FreeFormText<PROVIDER_WIRE_CONTRACT_VERSION_MAX_LEN>>, DomainError> {
        Ok(self
            .entry(provider)?
            .capabilities
            .read()
            .expect("no snapshot writer panics holding the lock")
            .as_ref()
            .map(|capabilities| capabilities.contract_version.clone()))
    }

    /// The driver for `provider`, refused `provider.notFound` when no driver answers it.
    pub fn lookup(&self, provider: &ProviderId) -> Result<Arc<dyn ProviderDriver>, DomainError> {
        self.entry(provider)
            .map(|registered| Arc::clone(&registered.driver))
    }

    /// Whether this driver is registered for the destination. Refuses an unknown provider.
    pub fn matches_driver(
        &self,
        provider: &ProviderId,
        driver: &dyn ProviderDriver,
    ) -> Result<bool, DomainError> {
        Ok(std::ptr::addr_eq(
            self.entry(provider)?.driver.as_ref(),
            driver,
        ))
    }

    /// The fixed facts `provider`'s driver declares, refused `provider.notFound` when no driver
    /// answers it.
    pub fn descriptor(
        &self,
        provider: &ProviderId,
    ) -> Result<&'static ProviderDescriptor, DomainError> {
        self.entry(provider).map(|registered| registered.descriptor)
    }

    /// Passes when `provider`'s recorded snapshot declares `flag`. Refuses with
    /// `provider_not_found` when no driver answers it, `provider.unavailable` while no snapshot is
    /// recorded yet, since the provider has not been read, and `provider_capability_unsupported`
    /// when the flag is off.
    pub fn check_capability(
        &self,
        provider: &ProviderId,
        flag: DriverCapabilityFlag,
    ) -> Result<(), DomainError> {
        match self.supports(provider, flag)? {
            Some(true) => Ok(()),
            Some(false) => Err(provider_capability_unsupported(provider, flag)),
            None => Err(DomainError::new(
                "The provider's capabilities have not been read yet",
                RefusalCode::ProviderUnavailable,
            )
            .with_detail(json!({ "providerId": provider.as_str() }))),
        }
    }

    /// Whether the recorded snapshot offers `flag`, or `None` before the first read.
    pub fn supports(
        &self,
        provider: &ProviderId,
        flag: DriverCapabilityFlag,
    ) -> Result<Option<bool>, DomainError> {
        Ok(self
            .entry(provider)?
            .capabilities
            .read()
            .expect("no snapshot writer panics holding the lock")
            .as_ref()
            .map(|capabilities| capabilities.flags.is_on(flag)))
    }

    /// The logs the registered providers' running services write, which the diagnostic-log expiry
    /// never deletes; blocking. Fails with the first driver's failure to name its services' logs.
    pub fn running_service_log_files(&self) -> io::Result<Vec<RunningServiceLog>> {
        let mut files = Vec::new();
        for registered in &self.drivers {
            files.extend(registered.driver.running_service_log_files()?);
        }
        Ok(files)
    }

    /// The stop of each registered provider's recorded services, in the table's order, for each
    /// provider that keeps lasting services.
    pub fn recorded_service_stops(&self) -> impl Iterator<Item = RecordedServicesStop> + '_ {
        self.drivers
            .iter()
            .filter_map(|registered| registered.stop_recorded_services)
    }

    /// Each registered provider with its driver, in the table's order.
    pub fn drivers(&self) -> impl Iterator<Item = (&ProviderId, &Arc<dyn ProviderDriver>)> {
        self.drivers
            .iter()
            .map(|registered| (&registered.provider, &registered.driver))
    }
}

/// The refusal for a call naming a provider no registered driver answers; its detail carries only
/// the id, so nothing internal leaks.
pub(crate) fn provider_not_found(provider: &ProviderId) -> DomainError {
    DomainError::new(
        "No provider driver answers that provider id",
        RefusalCode::ProviderNotFound,
    )
    .with_detail(json!({ "providerId": provider.as_str() }))
}

/// The refusal for a call gated on `flag` that the driver does not declare; its detail carries only
/// the provider's id and the flag.
pub fn provider_capability_unsupported(
    provider: &ProviderId,
    flag: DriverCapabilityFlag,
) -> DomainError {
    DomainError::new(
        PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE,
        RefusalCode::ProviderCapabilityUnsupported,
    )
    .with_detail(json!({ "providerId": provider.as_str(), "flag": flag }))
}

/// The refusal for a call to `leg`, which the provider's driver withholds; its detail carries only
/// the provider's id and the leg.
pub fn provider_leg_unsupported(provider: &ProviderId, leg: ProviderLeg) -> DomainError {
    DomainError::new(
        PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE,
        RefusalCode::ProviderCapabilityUnsupported,
    )
    .with_detail(json!({ "providerId": provider.as_str(), "leg": leg }))
}

/// The refusal for a call the provider itself refused for want of `flag`'s capability, beyond what
/// the static flag shows: [`provider_capability_unsupported`]'s detail with the provider's own
/// words as `providerFailureDetail` where it gave any.
pub fn provider_capability_refused(
    provider: &ProviderId,
    flag: DriverCapabilityFlag,
    provider_failure_detail: Option<&FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
) -> DomainError {
    let mut detail = json!({ "providerId": provider.as_str(), "flag": flag });
    if let Some(words) = provider_failure_detail {
        detail["providerFailureDetail"] = json!(words.as_str());
    }
    DomainError::new(
        PROVIDER_CAPABILITY_UNSUPPORTED_MESSAGE,
        RefusalCode::ProviderCapabilityUnsupported,
    )
    .with_detail(detail)
}

/// A provider id for a test that needs any provider; no table holds it.
#[cfg(any(test, feature = "test-support"))]
pub fn test_provider() -> ProviderId {
    ProviderId::new("test-provider".to_owned()).expect("the id matches the pattern")
}

/// A model or effort token for a test, read from `text`, which must fit one.
#[cfg(any(test, feature = "test-support"))]
pub fn test_token(text: &str) -> sidekicks_contracts::agent::definition::binding::ProviderToken {
    FreeFormText::new(text.to_owned()).expect("a test token fits")
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use sidekicks_contracts::provider::driver::capabilities::ProviderLeg;

    use super::{provider_leg_unsupported, test_provider};

    #[test]
    fn a_withheld_leg_is_refused_naming_the_provider_and_the_leg() {
        let refusal = provider_leg_unsupported(&test_provider(), ProviderLeg::CloudTasks);
        assert_eq!(
            refusal.detail.map(|detail| Value::Object(*detail)),
            Some(json!({ "providerId": "test-provider", "leg": "cloudTasks" })),
        );
    }
}
