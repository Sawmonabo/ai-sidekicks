//! The `mcp.*` refusal answering a provider's refusal of a write to its own config.

use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_provider::driver::mcp_server::write::{
    McpServerObserved, McpServerWriteRefusal, McpWriteFailureWords,
};

use crate::binding::blocked_by_policy;
use crate::errors::{McpConfigFileInvalid, McpConfigWriteConflict, McpRefusal};

/// The daemon's words for a config file another writer held past the write's wait.
const CONFIG_FILE_BUSY_WORDS: &str = "another writer held the provider's config file";

/// The refusal answering the provider's `refusal` of a write to `binding`; a config that does not
/// load names the layer paths `before`, the read before the write, reported.
pub(crate) fn mcp_refusal_of_write(
    binding: &McpServerBindingRef,
    refusal: McpServerWriteRefusal,
    before: &McpServerObserved,
) -> McpRefusal {
    let write_conflict = |conflict| McpRefusal::ServerConfigWriteConflict {
        binding: Box::new(binding.clone()),
        conflict,
    };
    match refusal {
        McpServerWriteRefusal::Provider { words } => McpRefusal::ProviderRefusedWrite {
            binding: Box::new(binding.clone()),
            words,
        },
        McpServerWriteRefusal::BlockedByPolicy { policy, words } => {
            blocked_by_policy(binding, Some(policy), None, Some(&words))
        }
        McpServerWriteRefusal::ConfigFileBusy => McpRefusal::ProviderRefusedWrite {
            binding: Box::new(binding.clone()),
            words: McpWriteFailureWords::service(CONFIG_FILE_BUSY_WORDS),
        },
        McpServerWriteRefusal::EntryInvalid { words } => {
            McpRefusal::ServerConfigInvalid { reason: words }
        }
        McpServerWriteRefusal::ConfigFileInvalid { words } => McpRefusal::ServerConfigFileInvalid {
            details: Box::new(McpConfigFileInvalid {
                binding: binding.clone(),
                words,
                config_files: before.config_files.clone(),
            }),
        },
        McpServerWriteRefusal::StaleVersion {
            expected_version,
            current_version,
        } => write_conflict(McpConfigWriteConflict::StaleVersion {
            expected_version,
            current_version,
        }),
        McpServerWriteRefusal::ConfigFileChanged => {
            write_conflict(McpConfigWriteConflict::ConfigFileChanged)
        }
        McpServerWriteRefusal::EntryChanged => write_conflict(McpConfigWriteConflict::EntryChanged),
    }
}
