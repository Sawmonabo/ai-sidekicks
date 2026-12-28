//! The planning session's vocabulary, gathered for a seed that crosses to another provider: every
//! name the session knows, as its provider's driver reports it, with the description reported
//! beside it, and the provider's permission identifiers from its descriptor.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandEntry,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::known_names::{KnownNamesParams, ProviderKnownNames};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_pack::NativeAgentRead;
use sidekicks_provider::driver::{ProviderAccountReader, ProviderDescriptor};
use sidekicks_session::directory::provider_port::agents::read_spawn_subagent_definitions;
use sidekicks_session::driver_resolution::resolve_admitted_account;
use sidekicks_std::port_registration::PortRegistration;

use super::{WriterBareName, WriterName, WriterNameKind, WriterVocabulary};

/// Reads the planning session's vocabulary from its driver and its provider's descriptor.
pub(crate) struct WriterVocabularyReader {
    reads: Arc<sidekicks_store::database::connection::read_pool::DatabaseReadPool>,
    providers: Arc<ProviderRegistry>,
    provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
}

/// Why the vocabulary was not read: the provider refused, or its driver's read failed. The seed
/// step fails with it and runs again.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WriterVocabularyError {
    /// The provider is not registered, not read yet, or lists no commands.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// The driver's read of the names, or of the session's account, failed.
    #[error("the planning session's driver did not report the names it knows")]
    Driver(#[from] DriverError),
}

impl WriterVocabularyReader {
    /// A reader over the registry of `providers` and the accounts `provider_accounts` reads.
    pub(crate) fn new(
        reads: Arc<sidekicks_store::database::connection::read_pool::DatabaseReadPool>,
        providers: Arc<ProviderRegistry>,
        provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    ) -> Self {
        Self {
            reads,
            providers,
            provider_accounts,
        }
    }

    /// The vocabulary of `planning_session_id`, which runs on `provider`'s `driver` bound to
    /// `bound_account`, as the session's driver resolution answered them: every name its driver
    /// reports it knows, offered the helpers its spawn offers, with the provider's permission
    /// identifiers. Fails `Refused` where the provider lists no commands, and `Driver` as the
    /// account or the names cannot be read.
    pub(crate) async fn read(
        &self,
        planning_session_id: SessionId,
        writer_binding: RuntimeBindingId,
        provider: &ProviderId,
        bound_account: Option<ProviderAccountId>,
        independent_agent: Option<AgentId>,
        driver: &dyn ProviderDriver,
    ) -> Result<WriterVocabulary, WriterVocabularyError> {
        self.providers
            .check_capability(provider, DriverCapabilityFlag::ProviderCommands)?;
        let provider_account_id =
            resolve_admitted_account(&self.provider_accounts, provider, bound_account).await?;
        let binding = ProviderCommandBinding {
            provider_name: provider.clone(),
            provider_account_id,
        };
        let known = driver
            .list_known_names(KnownNamesParams {
                session_id: planning_session_id,
                writer_binding,
                independent_agent,
                binding: binding.clone(),
                subagent_definitions: read_spawn_subagent_definitions(
                    &self.reads,
                    &self.providers,
                    planning_session_id,
                    binding,
                    NativeAgentRead::PlanHandoff,
                )
                .await?,
            })
            .await?;
        let descriptor = self.providers.descriptor(provider)?;
        Ok(compose_writer_vocabulary(descriptor, known))
    }
}

/// Keep the driver's exact spellings and descriptions. Only delivered tools match in prose.
fn compose_writer_vocabulary(
    descriptor: &ProviderDescriptor,
    known: ProviderKnownNames,
) -> WriterVocabulary {
    let entries = known.entries.into_iter().map(|entry| {
        let (kind, name, description) = match entry {
            ProviderCommandEntry::Command {
                name, description, ..
            } => (WriterNameKind::Command, name, description),
            ProviderCommandEntry::Skill {
                name, description, ..
            } => (WriterNameKind::Skill, name, description),
            ProviderCommandEntry::Prompt {
                name, description, ..
            } => (WriterNameKind::Prompt, name, description),
        };
        WriterBareName {
            kind,
            name: WriterName {
                name: name.as_str().to_owned(),
                description: description.map(|text| text.as_str().to_owned()),
            },
        }
    });
    let agents = known.agents.into_iter().map(|agent| WriterBareName {
        kind: WriterNameKind::Agent,
        name: WriterName {
            name: agent.name,
            description: agent.description,
        },
    });
    WriterVocabulary {
        names: known
            .tools
            .into_iter()
            .map(|tool| WriterName {
                name: tool.name,
                description: tool.description.map(FreeFormText::into_string),
            })
            .collect(),
        bare_names: entries.chain(agents).collect(),
        permission_identifiers: descriptor
            .permission_identifiers
            .iter()
            .map(|identifier| (*identifier).to_owned())
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use sidekicks_contracts::provider::account::record::ProviderAccountId;
    use sidekicks_contracts::provider::driver::commands::{
        ProviderCommandBinding, ProviderCommandEntry, ProviderPromptInvocation,
    };
    use sidekicks_contracts::wire::text::{ComposedText, FreeFormText};
    use sidekicks_provider::driver::contract::known_names::{
        DeliveredTool, ProviderAgent, ProviderKnownNames,
    };

    use super::compose_writer_vocabulary;
    use crate::plan_verdict::seed::{WriterBareName, WriterName, WriterNameKind, WriterVocabulary};
    use crate::provider_table::descriptor_of;

    fn binding(provider: &str) -> ProviderCommandBinding {
        ProviderCommandBinding {
            provider_name: descriptor_of(provider)
                .expect("the provider is in the table")
                .provider_id(),
            provider_account_id: ProviderAccountId::new("account-1".to_owned())
                .expect("an account id"),
        }
    }

    fn text<const MAX: usize>(value: &str) -> FreeFormText<MAX> {
        FreeFormText::new(value.to_owned()).expect("a short entry text")
    }

    fn reviewer_agent() -> ProviderAgent {
        ProviderAgent {
            name: "reviewer".to_owned(),
            description: Some("Reviews code".to_owned()),
        }
    }

    fn bare(kind: WriterNameKind, name: &str, description: Option<&str>) -> WriterBareName {
        WriterBareName {
            kind,
            name: WriterName {
                name: name.to_owned(),
                description: description.map(str::to_owned),
            },
        }
    }

    // What Claude Code's driver answers: a command, a tool server's prompt with no description,
    // an agent and one delivered tool name.
    fn claude_known_names() -> ProviderKnownNames {
        let binding = binding("claude");
        ProviderKnownNames {
            entries: vec![
                ProviderCommandEntry::Command {
                    declaration: None,
                    name: text("review"),
                    description: Some(text("Review the diff")),
                    argument_hint: None,
                    scope: None,
                    enabled: None,
                    binding: binding.clone(),
                    server: None,
                    title: None,
                },
                ProviderCommandEntry::Prompt {
                    name: text("triage"),
                    description: None,
                    argument_hint: None,
                    scope: None,
                    enabled: None,
                    binding,
                    server: text("tracker"),
                    invocation: ProviderPromptInvocation::Insert {
                        text: ComposedText::new("/tracker:triage".to_owned()).expect("a command"),
                        origin: None,
                    },
                    arguments: Vec::new(),
                    title: None,
                },
            ],
            agents: vec![reviewer_agent()],
            tools: vec![DeliveredTool {
                name: "mcp__my_server__create-issue".to_owned(),
                description: None,
            }],
        }
    }

    // What Codex's driver answers: a skill, no agents and no tool names.
    fn codex_known_names() -> ProviderKnownNames {
        ProviderKnownNames {
            entries: vec![ProviderCommandEntry::Skill {
                name: text("deploy"),
                description: Some(text("Deploy the app")),
                argument_hint: None,
                scope: None,
                enabled: None,
                binding: binding("codex"),
                server: None,
                title: None,
            }],
            agents: Vec::new(),
            tools: Vec::new(),
        }
    }

    #[rstest]
    #[case::claude_code(
        "claude",
        claude_known_names(),
        vec![WriterName {
            name: "mcp__my_server__create-issue".to_owned(),
            description: None,
        }],
        vec![
            bare(WriterNameKind::Command, "review", Some("Review the diff")),
            bare(WriterNameKind::Prompt, "triage", None),
            bare(WriterNameKind::Agent, "reviewer", Some("Reviews code")),
        ],
    )]
    #[case::codex(
        "codex",
        codex_known_names(),
        Vec::new(),
        vec![bare(WriterNameKind::Skill, "deploy", Some("Deploy the app"))],
    )]
    fn the_vocabulary_keeps_every_name_as_reported(
        #[case] provider: &str,
        #[case] known: ProviderKnownNames,
        #[case] names: Vec<WriterName>,
        #[case] bare_names: Vec<WriterBareName>,
    ) {
        let descriptor = descriptor_of(provider).expect("the provider is in the table");
        let expected = WriterVocabulary {
            names,
            bare_names,
            permission_identifiers: descriptor
                .permission_identifiers
                .iter()
                .map(|identifier| (*identifier).to_owned())
                .collect(),
        };
        assert_eq!(compose_writer_vocabulary(descriptor, known), expected);
    }
}
