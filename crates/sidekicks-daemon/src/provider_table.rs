//! The one table of providers: each provider's registration, their descriptors, the statements
//! their drivers keep prepared, and the lookup of a descriptor by id that a run with no daemon
//! start hands its readers. The daemon is the one crate that names a provider's driver, here.

use std::sync::Arc;

use sidekicks_provider::driver::daemon_stop::RecordedServices;
use sidekicks_provider::driver::{
    ProviderDescriptor, ProviderDescriptorLookup, ProviderRegistration, descriptor_in,
};

mod checks;

/// The one table of providers: each provider's registration, in the order the providers are listed
/// and their drivers registered, which the daemon's start builds the registry from once.
pub(crate) const PROVIDER_REGISTRATIONS: &[ProviderRegistration] = &[
    ProviderRegistration {
        descriptor: &sidekicks_provider_claude::DESCRIPTOR,
        build: sidekicks_provider_claude::build,
        helper_mode_account_legs: sidekicks_provider_claude::helper_mode_account_legs,
        // Claude Code runs only as the daemon's child and keeps no lasting service.
        recorded_services: None,
    },
    ProviderRegistration {
        descriptor: &sidekicks_provider_codex::DESCRIPTOR,
        build: sidekicks_provider_codex::build,
        helper_mode_account_legs: sidekicks_provider_codex::helper_mode_account_legs,
        recorded_services: Some(RecordedServices {
            has_records: sidekicks_provider_codex::has_recorded_services,
            stop: sidekicks_provider_codex::stop_recorded_services,
        }),
    },
];

/// Every provider's descriptor, in the table's order.
pub(crate) const PROVIDERS: &[&ProviderDescriptor] =
    &descriptors_of::<{ PROVIDER_REGISTRATIONS.len() }>(PROVIDER_REGISTRATIONS);

/// The statements the drivers keep prepared on a read connection of the daemon's pool, which the
/// pool's capacity counts.
pub(crate) const DRIVERS_STATEMENT_CAPACITY: usize =
    sidekicks_provider_codex::CODEX_CALIBRATION_STATEMENT_CAPACITY;

/// The descriptor in the table of the provider whose id is `provider_id`; `None` for an id no
/// provider has.
pub(crate) fn descriptor_of(provider_id: &str) -> Option<&'static ProviderDescriptor> {
    descriptor_in(PROVIDERS, provider_id)
}

/// The lookup over the whole table that a run of the program with no daemon start, a helper mode
/// or the command wrapper, hands each reader that holds no registry.
pub(crate) fn table_descriptor_lookup() -> ProviderDescriptorLookup {
    Arc::new(descriptor_of)
}

/// The descriptors of the first `N` of `registrations`, in their order; `N` is at least one.
const fn descriptors_of<const N: usize>(
    registrations: &[ProviderRegistration],
) -> [&'static ProviderDescriptor; N] {
    let mut descriptors = [registrations[0].descriptor; N];
    let mut i = 1;
    while i < N {
        descriptors[i] = registrations[i].descriptor;
        i += 1;
    }
    descriptors
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sidekicks_provider::driver::ProviderDescriptor;
    use sidekicks_provider::driver::install_table::{
        LatestVersionAddress, ProviderInstallKind, ProviderUpdateCommand,
    };

    // Every family a provider ships a build for names its installer, lists each placed kind of
    // install once, `Unknown` only in its own row, and gives every row an update that names what it
    // runs or shows and a marker it reads. Killed by a family left with no installer, a kind listed
    // twice, or a row with an empty update or marker.
    #[rstest]
    #[case::claude_code(&sidekicks_provider_claude::DESCRIPTOR)]
    #[case::codex(&sidekicks_provider_codex::DESCRIPTOR)]
    fn every_family_names_its_installer_and_each_kinds_update_and_marker(
        #[case] descriptor: &ProviderDescriptor,
    ) {
        let families = [&descriptor.command.unix, &descriptor.command.windows];
        for lookup in families.into_iter().flatten() {
            assert!(!lookup.installer.trim().is_empty(), "{}", descriptor.id);
            assert_eq!(
                lookup.unknown.kind,
                ProviderInstallKind::Unknown,
                "{}",
                descriptor.id
            );
            for (i, row) in lookup.kinds.iter().enumerate() {
                assert!(
                    row.kind != ProviderInstallKind::Unknown
                        && lookup.kinds[..i]
                            .iter()
                            .all(|earlier| earlier.kind != row.kind),
                    "{} lists {:?} twice or among the placed kinds",
                    descriptor.id,
                    row.kind
                );
            }
            for row in lookup.kinds.iter().chain([&lookup.unknown]) {
                let is_update_named = match row.command {
                    ProviderUpdateCommand::OwnCommand(words)
                    | ProviderUpdateCommand::Program(words) => !words.is_empty(),
                    ProviderUpdateCommand::InstallerAtRelease { release_variable } => {
                        !release_variable.is_empty()
                    }
                    ProviderUpdateCommand::Shown(command) => !command.trim().is_empty(),
                };
                let address = match row.marker.address {
                    LatestVersionAddress::Fixed(address)
                    | LatestVersionAddress::PerChannel(address) => address,
                };
                assert!(
                    is_update_named && address.starts_with("https://"),
                    "{} {:?}",
                    descriptor.id,
                    row.kind
                );
            }
        }
    }
}
