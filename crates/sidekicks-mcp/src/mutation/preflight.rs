//! The checks a mutation passes before anything is written or any driver is called: the name rule
//! and declared transports and members of the binding's provider, the one name a provider that
//! emulates `local` servers keeps across its user file, and the binding a removal or a switch
//! addresses being declared.

use std::path::Path;

use sidekicks_contracts::mcp::server::config::McpServerConfigInput;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpWritableBindingRef};
use sidekicks_provider::driver::ProviderDescriptor;

use crate::errors::McpRefusal;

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
/// the registry holds them, `None` for a provider it does not hold, and `declared`, every binding
/// that provider declares across every root. Refuses an upsert as `ServerConfigInvalid` and a
/// removal or switch of a binding not declared as `ServerNotFound`; it reads nothing and writes
/// nothing.
pub(crate) fn check_mutation(
    check: &McpMutationCheck<'_>,
    descriptor: Option<&ProviderDescriptor>,
    declared: &[McpServerBindingRef],
) -> Result<(), McpRefusal> {
    match check {
        McpMutationCheck::Upsert { binding, config } => {
            check_upsert(binding, config, descriptor, declared)
        }
        McpMutationCheck::Remove { binding } => {
            check_declared_binding(&binding.binding(), descriptor, declared)
        }
        McpMutationCheck::SetEnabled { binding } => {
            check_declared_binding(binding, descriptor, declared)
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
        return Err(config_invalid("no provider has this id".to_owned()));
    };
    descriptor
        .mcp_server_names
        .check(binding.server_name())
        .map_err(|refusal| config_invalid(refusal.to_string()))?;
    config
        .check_declared(&descriptor.mcp_declaration())
        .map_err(|error| config_invalid(error.to_string()))?;
    if !descriptor.is_mcp_local_scope_emulated || user_file_holder(&binding).is_none() {
        return Ok(());
    }
    match declared
        .iter()
        .filter(|other| **other != binding && other.server_name() == binding.server_name())
        .find_map(user_file_holder)
    {
        Some(holder) => Err(config_invalid(format!(
            "the name is already {holder}, and the provider keeps one server of a name across its \
             user file"
        ))),
        None => Ok(()),
    }
}

// A removal's or a switch's binding, which must be one its provider declares.
fn check_declared_binding(
    binding: &McpServerBindingRef,
    descriptor: Option<&ProviderDescriptor>,
    declared: &[McpServerBindingRef],
) -> Result<(), McpRefusal> {
    if descriptor.is_some() && declared.contains(binding) {
        Ok(())
    } else {
        Err(McpRefusal::ServerNotFound {
            binding: Box::new(binding.clone()),
        })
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

fn config_invalid(reason: String) -> McpRefusal {
    McpRefusal::ServerConfigInvalid { reason }
}
