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
        guest_steps: sidekicks_provider_claude::guest_steps,
        descriptor: &sidekicks_provider_claude::DESCRIPTOR,
        build: sidekicks_provider_claude::build,
        rule_files: sidekicks_provider_claude::serve_rule_files,
        helper_mode_account_legs: sidekicks_provider_claude::helper_mode_account_legs,
        agent_command: None,
        // Claude Code runs only as the daemon's child and keeps no lasting service.
        recorded_services: None,
    },
    ProviderRegistration {
        guest_steps: sidekicks_provider_codex::guest_steps,
        descriptor: &sidekicks_provider_codex::DESCRIPTOR,
        build: sidekicks_provider_codex::build,
        rule_files: sidekicks_provider_codex::serve_rule_files,
        helper_mode_account_legs: sidekicks_provider_codex::helper_mode_account_legs,
        agent_command: Some(sidekicks_provider_codex::select_agent_command),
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
    use std::sync::Arc;

    use rstest::rstest;
    use sidekicks_agent::definition::tool_catalog::find_unlisted_tools;
    use sidekicks_agent::tools::group::{AgentTool, AgentToolGroup};
    use sidekicks_agent::tools::session::{self, remind};
    use sidekicks_contracts::agent::definition::ToolName;
    use sidekicks_provider::background_work::BackgroundWorkForms;
    use sidekicks_provider::driver::install_table::{
        LatestVersionAddress, ProviderInstallKind, ProviderUpdateCommand,
    };
    use sidekicks_provider::driver::registry::ProviderRegistry;
    use sidekicks_provider::driver::test_registry::test_driver_services;
    use sidekicks_provider::driver::{DriverServices, ProviderDescriptor};
    use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;

    use super::{PROVIDER_REGISTRATIONS, PROVIDERS};

    // Here because only the daemon names the drivers. Each driver's built-in tools are read through
    // the registry: the catalog takes a built-in name of the provider beside a callback tool and a
    // configured server, takes the reminder tool only where the provider has no wake-up tool of its
    // own, and refuses a name no source lists, naming it and every name the catalog lists. Killed by
    // a catalog that skips a source, lists a callback tool a spawn is not offered, takes an
    // unlisted name, or drops the supported set from its refusal.
    #[rstest]
    #[case::claude_code(&sidekicks_provider_claude::DESCRIPTOR, false)]
    #[case::codex(&sidekicks_provider_codex::DESCRIPTOR, true)]
    #[tokio::test]
    async fn the_catalog_lists_each_drivers_built_in_tools_and_refuses_a_name_none_lists(
        #[case] table_descriptor: &ProviderDescriptor,
        #[case] is_reminder_offered: bool,
    ) {
        let services = DriverServices {
            reserved_names: Arc::new(ReservedEnvironmentNames::of_providers(PROVIDERS)),
            background_work: Arc::new(BackgroundWorkForms::of_providers(PROVIDERS)),
            ..test_driver_services()
        };
        let registry = ProviderRegistry::register_from(PROVIDER_REGISTRATIONS, &services);
        let descriptor = registry
            .descriptor(&table_descriptor.provider_id())
            .expect("the table's provider is registered");
        let (built_in, _) = *descriptor
            .built_in_tools
            .first()
            .expect("the driver has built-in tools");
        let name = |text: &str| ToolName::new(text.to_owned()).expect("the name fits");
        let callback_tools = AgentToolGroup::session(&session::TOOLS, Some(descriptor))
            .tools
            .iter()
            .map(AgentTool::callback_tool)
            .collect::<Vec<_>>();
        let callback_name = session::TOOLS[0].description.name;
        let reminder = remind::DESCRIPTION.name;
        let servers = [name("docs")];

        let allowlist = [name(built_in), name(callback_name), name("docs")];
        assert_eq!(
            find_unlisted_tools(&allowlist, descriptor, &callback_tools, &servers),
            None,
            "{}: a name each source lists is taken",
            descriptor.id
        );
        let reminder_unlisted =
            find_unlisted_tools(&[name(reminder)], descriptor, &callback_tools, &servers);
        assert_eq!(
            reminder_unlisted.is_none(),
            is_reminder_offered,
            "{}: the reminder tool is listed only where a spawn is offered it",
            descriptor.id
        );

        let allowlist = [name(built_in), name("not_a_tool")];
        let unlisted = find_unlisted_tools(&allowlist, descriptor, &callback_tools, &servers)
            .expect("a name no source lists is refused");
        assert_eq!(unlisted.tool_names.as_slice(), [name("not_a_tool")]);
        let supported: Vec<&str> = unlisted
            .supported_tool_names
            .iter()
            .map(ToolName::as_str)
            .collect();
        let built_ins = descriptor.built_in_tools.iter().map(|&(tool, _)| tool);
        let offered_callbacks = session::TOOLS
            .iter()
            .map(|tool| tool.description.name)
            .filter(|&tool| is_reminder_offered || tool != reminder);
        let tasks = sidekicks_agent::tools::tasks::TOOLS
            .into_iter()
            .filter(|_| {
                descriptor.agent_tool_long_call
                    == sidekicks_provider::driver::agent_tools::AgentToolLongCall::DaemonHandle
            })
            .map(|tool| tool.description.name);
        let expected: Vec<&str> = built_ins
            .chain(offered_callbacks)
            .chain(tasks)
            .chain(["docs"])
            .collect();
        assert_eq!(supported, expected, "{}", descriptor.id);
    }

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
