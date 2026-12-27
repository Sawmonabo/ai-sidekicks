//! What a Claude Code process is started under: the legs every spawn path builds the one way, the
//! binding a later run is checked against, and the check itself.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::canonical_json::CanonicalizationRefusal;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::PathRules;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::callback_tools::host::{
    CallbackToolAdmission, CallbackToolHost, CallbackToolSpawnRequest,
};
use sidekicks_provider::callback_tools::spawn_binding::{
    CallbackToolSpawnBinding, bind_callback_tools_for_spawn,
};
use sidekicks_provider::driver::agent_run::memory::AgentMemory;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::params_and_results::StartRunParams;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusProducer;
use sidekicks_provider::driver::session_control::{
    RequestedEffort, SessionToolServer, SubagentPolicy,
};
use sidekicks_provider::run::posture::{
    CURATED_CREDENTIAL_POLICY_REF, CredentialPolicyResolveError, ExecutionPostureService,
    RunDelivery,
};
use sidekicks_provider::spawn_environment::{
    ReservedEnvironmentNames, SessionEnvironment, SpawnEnvironmentError,
};
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::{agent_memory_folder, tools_folder};

use crate::DESCRIPTOR;
use crate::account::ClaudeSessionAccount;
use crate::delivery::commands::ClaudeCommandChannel;
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::posture::{digest_output_schema, find_posture_divergence};
use crate::session::state::{ClaudeSpawnBinding, LiveClaudeSession};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::environment::{
    ClaudeAccountFolders, ClaudeProcessEnvironmentRequest, ClaudeProcessHome,
    compose_claude_process_environment, interrupted_turn_resume_environment,
    withhold_claude_auto_memory_variable, without_interrupted_turn_resume,
};
use crate::spawn::settings::ClaudeSessionAdvisor;

/// Why the callback tools are withheld while the daemon's in-process tool servers are not
/// registered: the tools ride that route, so nothing could answer them.
const CLAUDE_IN_PROCESS_ROUTE_UNAVAILABLE_DETAIL: &str = "the daemon's in-process tool servers are \
     not registered, so Claude Code has no route to reach the callback tools on";

/// Where one session's process runs and what it is started with, resolved at every spawn.
pub(crate) struct ClaudeSpawnContext {
    /// The attached project of the selected checkout. A detached folder cannot share notes.
    pub(crate) project_id: Option<sidekicks_contracts::project::ProjectId>,
    /// The distribution where this process and its files live.
    pub(crate) guest: Option<std::sync::Arc<sidekicks_provider::wsl::GuestHome>>,
    /// The session's working folder, its worktree, absolute.
    pub(crate) working_directory: PathBuf,
    /// The repository's git folder, the common one for a linked worktree; `None` outside one.
    pub(crate) git_common_folder: Option<PathBuf>,
    /// How this session's Git can register a hook for an identified agent command.
    pub(crate) git_hook: Option<sidekicks_workspace::git::process::attribution::AgentHook>,
    /// The machine's `Every project` environment rows.
    pub(crate) every_project_rows: Vec<EnvironmentRow>,
    /// The session's project's own environment rows, which win over an `Every project` row.
    pub(crate) project_rows: Vec<EnvironmentRow>,
    /// The registered payer, unchanged when a conversation keeps its original configuration.
    pub(crate) payer: ClaudeSessionAccount,
    /// Configuration and credential paths as the process sees them.
    pub(crate) account_folders: ClaudeAccountFolders,
    /// The session's advisor.
    pub(crate) advisor: ClaudeSessionAdvisor,
    /// The session's own output style, `None` where Claude Code's own setting holds.
    pub(crate) output_style: Option<String>,
    /// The session's own bound on the steps one turn takes; `None` where none is set.
    pub(crate) step_bound: Option<SafeInt<1>>,
    /// The session's `Auto memory` switch, `None` where never set.
    pub(crate) auto_memory: Option<bool>,
    /// The person's language setting applied to this session's replies and naming.
    pub(crate) language: Option<String>,
}

/// What one spawn's legs are built from: the create's or resume's spawn-bound members and the
/// context resolved for it.
pub(crate) struct ClaudeSpawnLegsRequest {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The session's model.
    pub(crate) model: String,
    /// The effort the session asked for; `None` asks for none.
    pub(crate) effort: Option<RequestedEffort>,
    /// How the session may touch the machine.
    pub(crate) execution_posture: Option<ExecutionPosture>,
    /// The session's helper policy.
    pub(crate) subagent_policy: Option<SubagentPolicy>,
    /// The person's compaction bound for Claude Code; `None` leaves Claude Code's own point.
    pub(crate) auto_compact_percent: Option<CompactionSetting>,
    /// Every tool server the session can reach.
    pub(crate) tool_servers: Option<Vec<SessionToolServer>>,
    /// The JSON Schema the final output must meet.
    pub(crate) output_schema: Option<Map<String, Value>>,
    /// Receives each tool server's status.
    pub(crate) on_mcp_server_status: Option<McpServerStatusProducer>,
    /// The command channel a session process's commands reach the daemon through, opened before
    /// the spawn; `None` for a process that runs no session's commands, or where none opens.
    pub(crate) command_channel: Option<Arc<ClaudeCommandChannel>>,
    /// Where it runs.
    pub(crate) context: ClaudeSpawnContext,
    /// Whether the process resumes a conversation whose interrupted turn it continues.
    pub(crate) continues_interrupted_turn: bool,
    /// The words the continued turn goes on with in place of Claude Code's own; `None` keeps them.
    pub(crate) resume_prompt: Option<String>,
}

/// The daemon's services a spawn's legs are built with.
pub(crate) struct ClaudeSpawnLegServices<'a> {
    session_packs: &'a sidekicks_provider::driver::session_pack::SessionPacks,
    /// Resolves the curated credential list.
    posture_service: &'a ExecutionPostureService,
    /// The daemon's data folder, absolute.
    data_folder: Cow<'a, str>,
    /// The providers' scratch folder, absolute.
    provider_scratch_folder: &'a Path,
    /// The native login environment, read at each spawn.
    base_environment: &'a sidekicks_platforms::LoginEnvironment,
    /// The names no environment row may set.
    reserved_names: &'a ReservedEnvironmentNames,
    /// Every provider's background work, which the process's settings deny.
    background_work: &'a Arc<BackgroundWorkForms>,
    /// How the place the process runs in spells paths and names.
    path_rules: PathRules,
}

impl<'a> ClaudeSpawnLegServices<'a> {
    /// The services every spawn path builds its legs with, from the driver's spawn sources, on
    /// the paths of the place the daemon runs in.
    pub(crate) fn of(sources: &'a ClaudeSpawnSources) -> Self {
        Self {
            session_packs: &sources.ports.session_packs,
            posture_service: &sources.execution_postures,
            data_folder: sources.data_folder.to_string_lossy(),
            provider_scratch_folder: &sources.provider_scratch_folder,
            base_environment: &sources.base_environment,
            reserved_names: &sources.reserved_names,
            background_work: &sources.background_work,
            path_rules: PathRules::NATIVE,
        }
    }
}

/// The callback-tool host a session's process installs its registry in, and whether the daemon's
/// in-process tool servers, the tools' route, are registered.
pub(crate) struct ClaudeCallbackToolRegistry<'a> {
    /// The host.
    pub(crate) host: &'a Arc<CallbackToolHost>,
    /// Whether the in-process tool servers are registered.
    pub(crate) is_in_process_route_registered: bool,
}

/// Why a spawn's legs could not be built.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeSpawnLegsError {
    /// The project's skill pack could not be prepared for this process.
    #[error("the Claude Code session's skill pack could not be prepared")]
    Skills(#[from] sidekicks_provider::driver::contract::error::DriverError),
    /// The curated credential list could not be resolved.
    #[error("the credential list could not be resolved")]
    CredentialPolicy(#[from] CredentialPolicyResolveError),
    /// The process's environment could not be built.
    #[error("the Claude Code process's environment could not be built")]
    Environment(#[from] SpawnEnvironmentError),
}

impl ClaudeSpawnContext {
    /// The context with its configuration home moved to `conversation_home` where one is given:
    /// the home that holds the conversation a resume continues, which a switch left apart from the
    /// account's own, while the credential store stays the account's.
    pub(crate) async fn in_conversation_home(
        mut self,
        sources: &ClaudeSpawnSources,
        conversation_home: Option<&Path>,
    ) -> Result<Self, sidekicks_provider::driver::contract::error::DriverError> {
        if let Some(home) = conversation_home {
            let owner = sources
                .check_conversation_home(home, self.guest.as_deref())
                .await?;
            if owner.id() != &self.payer.id {
                self.payer.retained = owner
                    .retain(&sources.data_folder, self.guest.as_mut())
                    .await?;
            }
            self.account_folders.config_folder = home.to_string_lossy().into_owned();
        }
        Ok(self)
    }
}

/// Builds the legs every spawn path starts a process from, offering no callback tools and
/// installing no registry: the keys that continue an interrupted turn, with the request's words
/// where it gives them, where the request asks it; the inherited auto-memory variable withheld
/// where the session set its switch. The command channel's variables travel in the process's
/// settings document, never in its environment. Fails when the curated credential list cannot be
/// resolved or the environment cannot be built.
pub(crate) async fn build_claude_spawn_bound_legs(
    request: ClaudeSpawnLegsRequest,
    services: &ClaudeSpawnLegServices<'_>,
) -> Result<ClaudeSpawnBoundLegs, ClaudeSpawnLegsError> {
    let context = request.context;
    // The curated list is handed over on every level, a posture-less spawn included.
    let credential_policy = services
        .posture_service
        .resolve_credential_policy(
            request
                .execution_posture
                .as_ref()
                .map_or(CURATED_CREDENTIAL_POLICY_REF, |posture| {
                    posture.credential_policy_ref().as_str()
                }),
        )
        .await?;
    let mut session_environment = if request.continues_interrupted_turn {
        interrupted_turn_resume_environment(request.resume_prompt.as_deref())
    } else {
        Vec::new()
    };
    if request.command_channel.is_some()
        && let (Some(hook), Some(common)) = (context.git_hook, context.git_common_folder.as_deref())
    {
        session_environment.extend(hook.marker(request.session_id, common));
    }
    let guest = context.guest.as_deref();
    let native;
    let (base, path_rules) = if let Some(guest) = guest {
        (guest.environment.as_slice(), PathRules::Posix)
    } else {
        native = services.base_environment.snapshot();
        (native.as_ref(), services.path_rules)
    };
    let spawn_environment = compose_claude_process_environment(
        ClaudeProcessEnvironmentRequest {
            session: SessionEnvironment {
                base,
                every_project_rows: &context.every_project_rows,
                project_rows: &context.project_rows,
                reserved_names: services.reserved_names,
                rules: path_rules,
            },
            deny_env_vars: credential_policy.deny_env_vars,
            home: ClaudeProcessHome::Account {
                folders: &context.account_folders,
            },
            provider_scratch_folder: guest
                .map_or(services.provider_scratch_folder, |guest| &guest.scratch),
        },
        &session_environment,
    )?;
    let working_folders = if guest.is_some() {
        vec![context.working_directory.clone()]
    } else {
        compose_claude_working_folders(&context.working_directory).await
    };
    let pack = crate::session_pack::load_pack(services.session_packs, request.session_id).await?;
    let legs = ClaudeSpawnBoundLegs {
        project_id: context.project_id,
        project_notes: None,
        payer: context.payer,
        skill_pack: Arc::new(std::sync::Mutex::new(pack)),
        agent: None,
        agent_settings: None,
        session_id: request.session_id,
        model: request.model,
        effort: request.effort,
        execution_posture: request.execution_posture,
        working_directory: context.working_directory,
        git_common_folder: context.git_common_folder,
        on_callback_tool_call: None,
        callback_tools: None,
        subagent_policy: request.subagent_policy,
        auto_compact_percent: request.auto_compact_percent,
        tool_servers: request.tool_servers.unwrap_or_default(),
        output_schema: request.output_schema,
        on_mcp_server_status: request.on_mcp_server_status,
        credential_deny_paths: guest.map_or(credential_policy.deny_paths, |guest| {
            guest.deny_paths.clone()
        }),
        tools_folder: match guest {
            Some(home) => PathRules::NATIVE
                .posix_form(&tools_folder(&home.data))
                .into(),
            None => tools_folder(Path::new(&*services.data_folder)),
        },
        memory_folders: compose_claude_memory_folders(
            Path::new(&context.account_folders.config_folder),
            Path::new(&*services.data_folder),
            guest,
        ),
        working_folders,
        guest: context.guest,
        background_work: Arc::clone(services.background_work),
        spawn_environment,
        advisor: context.advisor,
        language: context.language,
        output_style: context.output_style,
        // Set with its variable by `at_auto_memory`, the one place every start sets it.
        auto_memory: None,
        command_channel: request.command_channel,
        can_ask_for_credentials: true,
        continues_interrupted_turn: request.continues_interrupted_turn,
    };
    Ok(legs.at_auto_memory(context.auto_memory, path_rules))
}

impl ClaudeSpawnBoundLegs {
    /// An attached checkout cannot silently move between installations.
    pub(crate) fn owns_project(
        &self,
        context: &sidekicks_provider::driver::SessionSpawnContext,
    ) -> bool {
        self.project_id.is_some()
            && self.project_id == context.project_id
            && self.working_directory == context.working_directory
            && self.guest.as_ref().map(|guest| &guest.place)
                == context.guest.as_ref().map(|guest| &guest.place)
    }

    fn agent_memory(&self) -> impl Iterator<Item = &AgentMemory> {
        let helpers = self
            .subagent_policy
            .as_ref()
            .map_or(&[][..], SubagentPolicy::definitions);
        self.agent_settings
            .iter()
            .filter_map(|agent| agent.memory.as_ref())
            .chain(helpers.iter().filter_map(|helper| helper.memory.as_ref()))
    }

    /// Whether the lead or one of its helpers asked for notes.
    pub(crate) fn uses_agent_memory(&self) -> bool {
        self.agent_memory().next().is_some()
    }

    /// Whether this launch carries notes. An inactive declaration carries no prompt or grant.
    pub(crate) fn has_active_agent_memory(&self) -> bool {
        self.agent_memory()
            .any(|memory| memory.active_folder().is_some())
    }

    /// Commands cannot replace sandbox programs or write declared notes, even with memory off.
    pub(crate) fn sandbox_write_denials(&self) -> Vec<PathBuf> {
        let guest = self
            .guest
            .as_ref()
            .map(|home| (&home.place, home.mounted_data.as_path()));
        let mut folders = self.memory_folders.clone();
        folders.push(self.tools_folder.clone());
        folders.extend(
            self.project_notes
                .iter()
                .map(|notes| notes.folder().to_owned()),
        );
        folders.extend(
            self.agent_memory()
                .map(|memory| memory.declared_folder(guest)),
        );
        folders
    }

    /// Whether a positive dialog can authorize file grants on this launch.
    pub(crate) fn can_grant_memory(&self) -> bool {
        self.auto_memory != Some(false) && self.has_active_agent_memory()
    }

    /// The named helper's own All projects folder, or the lead's for a lead request.
    /// A helper using native memory can also address it through the verified home link.
    pub(crate) fn user_memory_folders(&self, helper: Option<&str>) -> Vec<PathBuf> {
        let memory = match helper {
            None => self
                .agent_settings
                .as_ref()
                .and_then(|agent| agent.memory.as_ref()),
            Some(name) => self.subagent_policy.as_ref().and_then(|policy| {
                policy
                    .definitions()
                    .iter()
                    .find(|helper| helper.name == name)?
                    .memory
                    .as_ref()
            }),
        };
        memory.map_or_default(|memory| self.user_folders(memory))
    }

    fn user_folders(&self, memory: &AgentMemory) -> Vec<PathBuf> {
        let Some(folder) = memory.active_user_folder() else {
            return Vec::new();
        };
        let mut folders = vec![folder.to_owned()];
        if memory.native_scope().is_some()
            && let [alias, canonical] = self.memory_folders.as_slice()
            && folder.parent() == Some(canonical.as_path())
            && let Some(name) = folder.file_name()
        {
            let alias = alias.join(name);
            folders.push(if self.guest.is_some() {
                PathRules::NATIVE.posix_form(&alias).into()
            } else {
                alias
            });
        }
        folders
    }

    /// Only active declarations receive a file grant. Roots covering other agents
    /// stay on the command sandbox's deny list.
    pub(crate) fn file_memory_folders(&self, authorized: bool) -> Vec<PathBuf> {
        if !authorized || !self.can_grant_memory() {
            return Vec::new();
        }
        self.agent_memory()
            .flat_map(|memory| {
                if memory.active_user_folder().is_some() {
                    self.user_folders(memory)
                } else {
                    memory
                        .active_folder()
                        .map(Path::to_owned)
                        .into_iter()
                        .collect()
                }
            })
            .collect()
    }

    /// Remove the grants and loaded indexes while retaining the folders protected from commands.
    pub(crate) fn disable_agent_memory(&mut self) {
        if let Some(memory) = self
            .agent_settings
            .as_mut()
            .and_then(|agent| agent.memory.as_mut())
        {
            memory.disable();
        }
        if let Some(policy) = &mut self.subagent_policy {
            policy.disable_memory();
        }
    }

    /// The legs at the session's `Auto memory` switch as it stands, `auto_memory`: the switch kept
    /// for the process's settings and, where set, the inherited auto-memory variable withheld from
    /// its environment, names compared under `rules`. Every start sets the switch through it.
    pub(crate) fn at_auto_memory(mut self, auto_memory: Option<bool>, rules: PathRules) -> Self {
        if auto_memory == Some(false) {
            self.project_notes = None;
            self.disable_agent_memory();
        }
        let mut spawn_environment = self.spawn_environment;
        withhold_claude_auto_memory_variable(&mut spawn_environment, auto_memory, rules);
        Self {
            spawn_environment,
            auto_memory,
            ..self
        }
    }

    /// The legs without the interrupted turn a resume continues on the one process it starts, so
    /// no later process started from them, a fork or a side question, continues it.
    pub(crate) fn without_interrupted_turn(self) -> Self {
        Self {
            spawn_environment: without_interrupted_turn_resume(self.spawn_environment),
            continues_interrupted_turn: false,
            ..self
        }
    }
}

/// Each spelling of the agent-memory folder a process whose configuration home is `config_folder`
/// reaches: the home's own link and the daemon's folder in `data_folder` it leads to, since Claude
/// Code checks a path both as given and with the link followed.
pub(crate) fn compose_claude_memory_folders(
    config_folder: &Path,
    data_folder: &Path,
    guest: Option<&sidekicks_provider::wsl::GuestHome>,
) -> Vec<PathBuf> {
    let data_folder = guest.map_or(data_folder, |home| home.mounted_data.as_path());
    DESCRIPTOR
        .account_home_memory_folder
        .map(|components| {
            components
                .iter()
                .fold(config_folder.to_path_buf(), |path, part| path.join(part))
        })
        .into_iter()
        .chain([agent_memory_folder(data_folder)])
        .map(|path| {
            if guest.is_some() {
                PathRules::NATIVE.posix_form(&path).into()
            } else {
                path
            }
        })
        .collect()
}

// Each spelling of the working folder: as given and, where a link leads elsewhere, its real path,
// since Claude Code checks a path both as given and with the link followed. A folder that does
// not resolve keeps its one spelling, and the process's start in it reports what is wrong.
async fn compose_claude_working_folders(working_directory: &Path) -> Vec<PathBuf> {
    let mut folders = vec![working_directory.to_path_buf()];
    if let Ok(real) = resolve_real_path(working_directory).await
        && real.as_path() != working_directory
    {
        folders.push(real);
    }
    folders
}

/// Installs the callback-tool registry of the session `legs` start, in `registry`, and returns
/// `legs` offering the tools it admits, with the binding the live session holds and a failed
/// spawn rolls back. A withheld registry costs the model no turns, unlike one offered and then
/// refused.
pub(crate) fn bind_claude_callback_tools(
    legs: ClaudeSpawnBoundLegs,
    registry: &ClaudeCallbackToolRegistry<'_>,
    requested_tools: Option<Vec<SessionCallbackTool>>,
) -> (ClaudeSpawnBoundLegs, CallbackToolSpawnBinding) {
    let callback_tools = bind_callback_tools_for_spawn(
        registry.host,
        CallbackToolSpawnRequest {
            session_id: legs.session_id,
            provider: DESCRIPTOR.provider_id(),
            requested_tools: requested_tools.unwrap_or_default(),
            provider_registration_unavailable: (!registry.is_in_process_route_registered)
                .then(|| CLAUDE_IN_PROCESS_ROUTE_UNAVAILABLE_DETAIL.to_owned()),
        },
    );
    let offered_tools = match callback_tools.admission() {
        CallbackToolAdmission::Admitted { tools } if !tools.is_empty() => Some(tools.clone()),
        CallbackToolAdmission::Admitted { .. } | CallbackToolAdmission::Withheld { .. } => None,
    };
    let legs = ClaudeSpawnBoundLegs {
        on_callback_tool_call: offered_tools
            .is_some()
            .then(|| Arc::clone(callback_tools.dispatcher())),
        callback_tools: offered_tools,
        ..legs
    };
    (legs, callback_tools)
}

/// The output-schema digest a session is spawned under, which later runs must match. Fails when
/// the schema has no canonical form.
pub(crate) fn build_claude_spawn_binding(
    legs: &ClaudeSpawnBoundLegs,
) -> Result<ClaudeSpawnBinding, CanonicalizationRefusal> {
    Ok(ClaudeSpawnBinding {
        output_schema_digest: legs
            .output_schema
            .as_ref()
            .map(digest_output_schema)
            .transpose()?,
    })
}

/// Refuses a run admitted against another realization than its session's process runs: the
/// level, credential list and writable roots the session runs at now, which a live level
/// move sends the running process, and the output schema, which Claude Code binds when it starts.
/// Each axis the run declares nothing on is free. Fails with `ExecutionPostureMismatch`,
/// `OutputSchemaUnbound` or `OutputSchemaMismatch`.
pub(crate) fn assert_claude_session_realization(
    params: &StartRunParams,
    live: &LiveClaudeSession,
) -> Result<(), ClaudeSessionError> {
    let unavailable = |reason, detail| ClaudeSessionError::Unavailable {
        reason,
        detail,
        session_id: Some(live.session_id),
        run_id: Some(params.run_id),
    };
    if let Some(delivery) = &params.delivery {
        let run_posture = delivery.current(params.run_id).ok_or_else(|| {
            unavailable(ClaudeSessionUnavailableReason::ExecutionPostureAbsent, None)
        })?;
        let session_posture = lock(&live.settings).execution_posture.clone();
        let Some(session_posture) = session_posture else {
            return Err(unavailable(
                ClaudeSessionUnavailableReason::ExecutionPostureMismatch,
                Some(
                    "The run declares an execution posture, but the Claude session runs at none."
                        .to_owned(),
                ),
            ));
        };
        if !RunDelivery::is_manual_fallback(&run_posture, &session_posture)
            && let Some(axis) = find_posture_divergence(&run_posture, &session_posture)
        {
            return Err(unavailable(
                ClaudeSessionUnavailableReason::ExecutionPostureMismatch,
                Some(format!("Execution posture diverges on {axis}.")),
            ));
        }
    }
    let Some(run_schema) = &params.output_schema else {
        return Ok(());
    };
    let Some(spawn_digest) = &live.spawn_binding.output_schema_digest else {
        return Err(unavailable(
            ClaudeSessionUnavailableReason::OutputSchemaUnbound,
            None,
        ));
    };
    let run_digest = digest_output_schema(run_schema).map_err(|refusal| {
        unavailable(
            ClaudeSessionUnavailableReason::OutputSchemaMismatch,
            Some(format!(
                "The run's schema has no canonical form: {refusal}."
            )),
        )
    })?;
    if &run_digest != spawn_digest {
        return Err(unavailable(
            ClaudeSessionUnavailableReason::OutputSchemaMismatch,
            Some(format!(
                "Run schema digest {}, session schema digest {}.",
                &run_digest[..16],
                &spawn_digest[..16]
            )),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rstest::rstest;
    use sidekicks_platforms::PathRules;
    use sidekicks_provider::driver::agent_run::memory::DISABLE_AGENT_MEMORY;
    use sidekicks_provider::driver::test_registry::new_session_id;

    use super::ClaudeSpawnBoundLegs;
    use crate::session::scripted::channel::ScriptedChannel;
    use crate::session::scripted::scripted_live_session;

    // Each row of the switch's table through the one step every start's legs take: a switch never
    // set passes whatever variable the process inherits and leaves the legs' switch unset, and a
    // set one withholds the variable and keeps the switch for the settings. Killed by withholding
    // the variable always or never, and by the switch left off the legs.
    #[rstest]
    #[case::never_set_and_unset(None, None, false)]
    #[case::never_set_and_off(None, Some("1"), true)]
    #[case::never_set_and_on(None, Some("0"), true)]
    #[case::never_set_and_another_value(None, Some("maybe"), true)]
    #[case::on_over_off(Some(true), Some("1"), false)]
    #[case::off_over_on(Some(false), Some("0"), false)]
    #[case::off_and_unset(Some(false), None, false)]
    #[tokio::test]
    async fn a_set_switch_withholds_the_variable_and_one_never_set_passes_it(
        #[case] auto_memory: Option<bool>,
        #[case] inherited: Option<&str>,
        #[case] is_passed: bool,
    ) {
        let live = scripted_live_session(new_session_id(), Arc::new(ScriptedChannel::default()));
        let legs = ClaudeSpawnBoundLegs {
            spawn_environment: inherited
                .map(|value| (DISABLE_AGENT_MEMORY.to_owned(), value.to_owned()))
                .into_iter()
                .collect(),
            ..live.spawn_bound_legs
        };

        let legs = legs.at_auto_memory(auto_memory, PathRules::Posix);

        assert_eq!(
            PathRules::Posix
                .environment_value(&legs.spawn_environment, DISABLE_AGENT_MEMORY)
                .is_some(),
            is_passed
        );
        assert_eq!(legs.auto_memory, auto_memory);
    }
}
