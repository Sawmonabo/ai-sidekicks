//! The checks a mutation passes before anything is written or any driver is called: the name rule
//! and declared transports and members of the binding's provider, the one name a provider that
//! emulates `local` servers keeps across its user file, and the binding a removal or a switch
//! addresses being declared or in config its provider's read could not take.

use std::path::Path;

use sidekicks_contracts::mcp::server::config::McpServerConfigInput;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpWritableBindingRef};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_provider::driver::mcp_server::write::McpWriteFailureWords;

use crate::errors::McpRefusal;
use crate::inventory_service::unread_config::McpUnreadConfig;

/// A mutation as the preflight reads it.
pub(crate) enum McpMutationCheck<'a> {
    /// Adds a binding or changes its declaration.
    Upsert {
        /// The binding written.
        binding: &'a McpWritableBindingRef,
        /// The declaration submitted for it.
        config: &'a McpServerConfigInput,
    },
    /// Removes a binding.
    Remove {
        /// The binding removed.
        binding: &'a McpWritableBindingRef,
    },
    /// Switches a binding on or off.
    SetEnabled {
        /// The binding switched.
        binding: &'a McpServerBindingRef,
    },
}

/// Whether `check` may go ahead, given `descriptor`, the fixed facts of its binding's provider as
/// the registry holds them, `None` for a provider it does not hold, `declared`, every binding
/// that provider declares across every root, and `unread`, the part of its config the read that
/// found them could not take. Refuses an upsert as `ServerConfigInvalid`, and a removal or switch
/// of a binding not declared as `ServerConfigUnreadable` where `unread` may declare it and as
/// `ServerNotFound` otherwise; it reads nothing and writes nothing.
pub(crate) fn check_mutation(
    check: &McpMutationCheck<'_>,
    descriptor: Option<&ProviderDescriptor>,
    declared: &[McpServerBindingRef],
    unread: &McpUnreadConfig,
) -> Result<(), McpRefusal> {
    match check {
        McpMutationCheck::Upsert { binding, config } => {
            check_upsert(binding, config, descriptor, declared)
        }
        McpMutationCheck::Remove { binding } => {
            check_declared_binding(&binding.binding(), descriptor, declared, unread)
        }
        McpMutationCheck::SetEnabled { binding } => {
            check_declared_binding(binding, descriptor, declared, unread)
        }
    }
}

// An upsert's name, then its declaration against what the provider takes, then, where the
// provider keeps `local` servers in its user file, the name's one use across that file.
fn check_upsert(
    binding: &McpWritableBindingRef,
    config: &McpServerConfigInput,
    descriptor: Option<&ProviderDescriptor>,
    declared: &[McpServerBindingRef],
) -> Result<(), McpRefusal> {
    let binding = binding.binding();
    let Some(descriptor) = descriptor else {
        return Err(config_invalid("no provider has this id"));
    };
    descriptor
        .mcp_server_names
        .check(binding.server_name())
        .map_err(|refusal| config_invalid(&refusal.to_string()))?;
    config
        .check_declared(&descriptor.mcp_declaration())
        .map_err(|error| config_invalid(&error.to_string()))?;
    if !descriptor.is_mcp_local_scope_emulated || user_file_holder(&binding).is_none() {
        return Ok(());
    }
    match declared
        .iter()
        .filter(|other| **other != binding && other.server_name() == binding.server_name())
        .find_map(user_file_holder)
    {
        Some(holder) => Err(config_invalid(&format!(
            "the name is already {holder}, and the provider keeps one server of a name across its \
             user file"
        ))),
        None => Ok(()),
    }
}

// A removal's or a switch's binding, which must be one its provider declares; one it does not
// list may still be in the config its read could not take, which a not-found would hide.
fn check_declared_binding(
    binding: &McpServerBindingRef,
    descriptor: Option<&ProviderDescriptor>,
    declared: &[McpServerBindingRef],
    unread: &McpUnreadConfig,
) -> Result<(), McpRefusal> {
    match descriptor {
        Some(_) if declared.contains(binding) => Ok(()),
        Some(_) => Err(unread.refuse_unlisted(binding)),
        None => Err(McpRefusal::ServerNotFound {
            binding: Box::new(binding.clone()),
        }),
    }
}

// Whom the binding's entry stands for, where the provider emulates `local` servers in its user
// file: a user server, or a local server of a project named by its root's last folder name and
// never by its path; `None` for a binding whose entry is not in that file.
fn user_file_holder(binding: &McpServerBindingRef) -> Option<String> {
    match binding {
        McpServerBindingRef::User { .. } => Some("a user server".to_owned()),
        McpServerBindingRef::Local { scope_ref, .. } => {
            Some(match Path::new(scope_ref.as_str()).file_name() {
                Some(folder) => {
                    format!("a local server of the project {}", folder.to_string_lossy())
                }
                None => "a local server of another project".to_owned(),
            })
        }
        McpServerBindingRef::Project { .. }
        | McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => None,
    }
}

fn config_invalid(reason: &str) -> McpRefusal {
    McpRefusal::ServerConfigInvalid {
        reason: McpWriteFailureWords::service(reason),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sidekicks_contracts::mcp::server::McpServerName;
    use sidekicks_provider::driver::mcp_server::read::McpFailedAccount;
    use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
    use sidekicks_provider::driver::test_registry::first_provider;
    use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;

    use super::*;

    // Switching a connector that no read lists is refused as an unreadable config when the
    // connector's account failed to read its servers, and as not found when it read. Killed by a
    // not-found that ignores the failed account, and by an unreadable config with nothing failed.
    #[rstest]
    #[case::account_failed(true)]
    #[case::account_read(false)]
    fn an_unlisted_switch_names_the_unread_config_only_where_it_may_declare_the_binding(
        #[case] is_account_failed: bool,
    ) {
        let binding = McpServerBindingRef::Connector {
            provider: first_provider(),
            scope_ref: test_provider_account_id(),
            server_name: McpServerName::new("docs".to_owned()).expect("a server name"),
        };
        let failed_account = McpFailedAccount {
            provider_account_id: test_provider_account_id(),
        };
        let unread = McpUnreadConfig {
            accounts: if is_account_failed {
                vec![failed_account]
            } else {
                Vec::new()
            },
            ..McpUnreadConfig::default()
        };

        let answer = check_mutation(
            &McpMutationCheck::SetEnabled { binding: &binding },
            STAND_IN_PROVIDERS.first().copied(),
            &[],
            &unread,
        );

        match answer {
            Err(McpRefusal::ServerConfigUnreadable { .. }) => assert!(is_account_failed),
            Err(McpRefusal::ServerNotFound { .. }) => assert!(!is_account_failed),
            other => panic!("an unlisted switch is refused, not {other:?}"),
        }
    }
}
