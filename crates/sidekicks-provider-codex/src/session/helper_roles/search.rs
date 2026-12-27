//! A native role cannot disable hosted search. Check the role Codex will
//! actually apply before it starts. Standalone search has its own tool hook.

use std::collections::HashSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
use sidekicks_std::mutex_lock::lock;

use super::{DEFAULT_ROLE, effective_role, implicit_v1_default};
use crate::DESCRIPTOR;
use crate::compaction::bound::project_may_override;
use crate::config_read::{
    CodexConfigRead, FeatureRequirements, OPENAI_PROVIDER_ID, read_codex_requirements,
    read_feature_switch,
};
use crate::hooks::pause::targets::{
    CODEX_FOLLOWUP_TASK_TOOL, CODEX_RESUME_AGENT_TOOL, CODEX_SEND_INPUT_TOOL,
    CODEX_SEND_MESSAGE_TOOL, CODEX_SPAWN_TOOL, helper_target, target_name,
};
use crate::hooks::server::CodexHookInput;
use crate::mcp::proxy::CodexProxy;
use crate::service::supervisor::routing::CodexMultiAgentVersion;
use crate::session::errors::CodexError;
use crate::session::establishment::resumed_thread::ReopenTarget;
use crate::thread::settings::tool_servers::changed_route;
use crate::thread::settings::{CodexThreadSettings, WEB_SEARCH_OFF, disable_web_search};
use crate::thread::view::{CodexThreadReading, request_thread_reading};
use crate::tools::{CODEX_WEB_SEARCH_TOOL, CodexToolAccess};
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, read_codex_object,
};

const STANDALONE: &str = "standalone_web_search";
const REFUSAL: &str = "This Sidekick’s tool list excludes web search. Codex can’t enforce that limit for this Sidekick alone. Choose another Sidekick or turn off web search in Codex.";

fn unavailable() -> CodexError {
    CodexError::Transport {
        detail: "Codex couldn’t confirm this Sidekick’s search settings.".to_owned(),
        cause: None,
    }
}

/// Config facts captured at launch. A later config read could describe a different thread.
#[derive(Clone, Default)]
pub(crate) struct SearchConfig {
    disabled: bool,
    standalone: bool,
    standalone_providers: HashSet<String>,
}

impl SearchConfig {
    /// Keep only the switches and provider names, never server or account configuration.
    pub(crate) fn read(read: &CodexConfigRead<Value>) -> Self {
        let config = &read.config;
        let layers = read.layers.as_deref();
        let (key, off) = WEB_SEARCH_OFF;
        let disabled = config[key] == off && !project_may_override(layers, &[key]);
        let standalone =
            config["features"][STANDALONE] == true && !project_may_override(layers, &["features"]);
        let mut standalone_providers = HashSet::new();
        if let Some(providers) = config["model_providers"].as_object()
            && !project_may_override(layers, &["model_providers"])
        {
            for (id, provider) in providers {
                // Codex ignores configuration entries shadowing built-in local providers.
                if matches!(id.as_str(), "lmstudio" | "ollama") {
                    continue;
                }
                let actor = provider["requires_openai_auth"] != true
                    && provider["http_headers"].as_object().is_some_and(|headers| {
                        headers.iter().any(|(key, value)| {
                            key.eq_ignore_ascii_case("x-openai-actor-authorization")
                                && value.as_str().is_some_and(|text| !text.trim().is_empty())
                        })
                    });
                if actor
                    || (id != "amazon-bedrock"
                        && provider["supports_standalone_web_search"] == true)
                {
                    standalone_providers.insert(id.clone());
                }
            }
        }
        Self {
            disabled,
            standalone,
            standalone_providers,
        }
    }

    // Codex's built-in Vertex and Bedrock Runtime providers omit search entirely.
    // Bedrock Mantle and custom providers can still offer cached hosted search.
    async fn permits(
        &self,
        connection: &CodexAppServerConnection,
        parent: &str,
        provider: Option<&str>,
        role: Role,
    ) -> Result<bool, CodexError> {
        if self.disabled || matches!(provider, Some("gcp" | "amazon-bedrock-runtime")) {
            return Ok(true);
        }
        // A feature alone doesn't register the extension on an unsupported endpoint.
        if !provider
            .is_some_and(|id| id == OPENAI_PROVIDER_ID || self.standalone_providers.contains(id))
            || !self.standalone
            || matches!(role, Role::UnnamedDefault)
        {
            return Ok(false);
        }
        Ok(
            read_feature_switch(connection, Some(parent.to_owned()), STANDALONE).await?
                == Some(true),
        )
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Requirements {
    allowed_web_search_modes: Option<Vec<String>>,
    #[serde(flatten)]
    features: FeatureRequirements,
}

/// Search restrictions belong to the same generation as the admitted roles.
pub(crate) struct SearchGuard {
    roles: HashSet<String>,
    config: SearchConfig,
}

enum RecordedRole<'a> {
    Known(Option<&'a str>),
    Lookup(SessionId, Option<&'a dyn AgentTreeLookup>),
}

impl SearchGuard {
    // A message or approval can name a helper not currently loaded. Consult
    // the node only when the omission could hide an actual exclusion.
    async fn restricted(
        &self,
        helper: &CodexThreadReading,
        source: RecordedRole<'_>,
    ) -> Result<bool, CodexError> {
        let version = helper.multi_agent_version;
        let reported = helper.agent_role.as_deref();
        let saved;
        let recorded = match source {
            RecordedRole::Known(role) => role,
            RecordedRole::Lookup(session, lookup)
                if reported.is_none()
                    && version == CodexMultiAgentVersion::V1
                    && self.roles.contains(DEFAULT_ROLE) =>
            {
                let id = helper.id.as_ref().ok_or_else(unavailable)?;
                saved = lookup
                    .ok_or_else(unavailable)?
                    .helper_by_subagent_id(session, DESCRIPTOR.provider_id(), id.clone())
                    .await
                    .map_err(|_| unavailable())?;
                saved.as_ref().and_then(|node| node.role.as_deref())
            }
            RecordedRole::Lookup(..) => None,
        };
        Ok(effective_role(version, reported, recorded)
            .is_some_and(|role| self.roles.contains(role)))
    }

    // A full V1 fork rejects a role. V2 applies an explicit role on either
    // kind of fork, and applies an implicit default only with no history.
    async fn spawning(
        &self,
        proxy: &CodexProxy,
        parent: &str,
        args: &Value,
    ) -> Result<Option<Role>, CodexError> {
        if args["fork_context"] == true {
            return Ok(None);
        }
        if let Some(role) = args["agent_type"]
            .as_str()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            return Ok(self.roles.contains(role).then_some(Role::Named));
        }
        if !self.roles.contains(DEFAULT_ROLE) || !implicit_v1_default(args) {
            return Ok(None);
        }
        // V1 ignores extra arguments, so a task name alone cannot prove a V2 fork.
        if !args["task_name"].is_string() {
            return Ok(Some(Role::UnnamedDefault));
        }
        let connection = proxy
            .live_service()
            .ok_or_else(changed_route)?
            .connection()?;
        if read_feature_switch(&connection, Some(parent.to_owned()), "multi_agent_v2").await?
            != Some(true)
        {
            return Ok(Some(Role::UnnamedDefault));
        }
        Ok(args["fork_turns"]
            .as_str()
            .is_some_and(|fork| fork.trim().eq_ignore_ascii_case("none"))
            .then_some(Role::Named))
    }

    fn for_settings(settings: &CodexThreadSettings) -> Option<Self> {
        let roles: HashSet<String> = settings
            .effective_helper_policy()
            .into_iter()
            .flat_map(|policy| policy.definitions())
            .filter(|role| {
                CodexToolAccess::for_helper(role)
                    .is_some_and(|access| access.denies(CODEX_WEB_SEARCH_TOOL))
            })
            .map(|role| role.name.clone())
            .collect();
        (!roles.is_empty()).then(|| Self {
            roles,
            config: SearchConfig::default(),
        })
    }
}

impl CodexProxy {
    /// Only this route's launch can attest the static search mode. An unreadable
    /// managed policy leaves the restriction in place without failing the lead.
    pub(crate) async fn install_search_guard(
        &self,
        settings: &CodexThreadSettings,
        config: &SearchConfig,
        connection: &CodexAppServerConnection,
    ) {
        let mut guard = SearchGuard::for_settings(settings);
        if let Some(guard) = guard.as_mut() {
            if config.disabled {
                guard.config.disabled = true;
            } else if let Ok(requirements) =
                read_codex_requirements::<Requirements>(connection).await
            {
                let requirements = requirements.unwrap_or_default();
                guard.config = config.clone();
                guard.config.disabled = requirements
                    .allowed_web_search_modes
                    .is_some_and(|modes| modes.iter().all(|mode| mode == WEB_SEARCH_OFF.1));
                guard.config.standalone = requirements
                    .features
                    .pin(STANDALONE)
                    .unwrap_or(config.standalone);
            }
        }
        *lock(&self.helper_search) = guard.map(Arc::new);
    }

    /// A held launch keeps its original selection. A foreign loaded thread
    /// has no evidence of an explicit disable or a standalone extension.
    pub(crate) fn retain_search_guard(
        &self,
        settings: &CodexThreadSettings,
        previous: Option<&Self>,
    ) {
        let guard = match previous {
            Some(previous) => lock(&previous.helper_search).clone(),
            None => SearchGuard::for_settings(settings).map(Arc::new),
        };
        *lock(&self.helper_search) = guard;
    }
}

/// Only named roles have a tool list on the later standalone search hook.
enum Role {
    Named,
    UnnamedDefault,
}

/// The names Codex serializes for PreToolUse, after namespace flattening.
pub(crate) enum SearchCall {
    Spawn,
    Message,
}

impl SearchCall {
    /// Only these calls can start a helper or bring one back from disk.
    pub(crate) fn read(input: &CodexHookInput) -> Option<Self> {
        match input.tool_name.as_deref()? {
            CODEX_SPAWN_TOOL => Some(Self::Spawn),
            CODEX_SEND_MESSAGE_TOOL
            | CODEX_FOLLOWUP_TASK_TOOL
            | CODEX_SEND_INPUT_TOOL
            | CODEX_RESUME_AGENT_TOOL => Some(Self::Message),
            _ => None,
        }
    }
}

/// A restriction can follow a restored helper without granting it the lead's route.
pub(crate) struct SearchCheck {
    proxy: Arc<CodexProxy>,
    guard: Arc<SearchGuard>,
}

impl SearchCheck {
    /// Return no check for a session with no search exclusions.
    pub(crate) fn for_proxy(proxy: Arc<CodexProxy>) -> Option<Self> {
        let guard = lock(&proxy.helper_search).clone()?;
        Some(Self { proxy, guard })
    }

    /// An awaited check cannot approve a replaced configuration.
    pub(crate) fn same_launch(&self, current: &Self) -> bool {
        Arc::ptr_eq(&self.guard, &current.guard) && Arc::ptr_eq(&self.proxy, &current.proxy)
    }

    /// Check the actual target and the launch whose settings the helper inherits.
    /// Fails if the provider cannot identify the target or the route changed.
    pub(crate) async fn check(
        &self,
        call: SearchCall,
        input: &CodexHookInput,
        lookup: Option<&dyn AgentTreeLookup>,
        origin: Option<&Arc<CodexProxy>>,
    ) -> Result<Option<&'static str>, CodexError> {
        let attested = origin.is_some_and(|origin| Arc::ptr_eq(&self.proxy, origin));
        if attested && self.guard.config.disabled {
            return Ok(None);
        }
        let args = input
            .tool_input
            .as_deref()
            .and_then(|raw| read_codex_object::<Value>(raw.get()))
            .ok_or_else(unavailable)?;
        let role = if matches!(call, SearchCall::Spawn) {
            let Some(role) = self
                .guard
                .spawning(&self.proxy, &input.thread_id, &args)
                .await?
            else {
                return Ok(None);
            };
            role
        } else {
            Role::Named
        };
        let service = self.proxy.live_service().ok_or_else(changed_route)?;
        let connection = service.connection()?;
        let mut parent = &input.thread_id;
        let mut target = None;
        if let SearchCall::Message = call {
            let Some(name) = target_name(input, &args) else {
                return Ok(None);
            };
            if input.root_thread_id.as_deref() == Some(name) || name == input.thread_id {
                return Ok(None);
            }
            let id = helper_target(&service, lookup, input, name.to_owned())
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(unavailable)?;
            let helper = read_helper(&connection, &id).await?;
            if !self
                .guard
                .restricted(
                    &helper,
                    RecordedRole::Lookup(input.owner.session_id, lookup),
                )
                .await?
            {
                return Ok(None);
            }
            if helper.multi_agent_version == CodexMultiAgentVersion::V2 {
                target = Some(helper);
            }
        }
        // A lost generation can identify a restriction but cannot prove the
        // helper inherited this launch's settings or its server bindings.
        if !attested {
            return Err(unavailable());
        }
        let provider = if let Some(helper) = &target {
            parent = helper.spawned_by.as_ref().ok_or_else(unavailable)?;
            helper.model_provider.clone()
        } else if let Some(provider) = service.thread_model_provider(parent) {
            Some(provider)
        } else {
            read_helper(&connection, parent).await?.model_provider
        };
        let allowed = self
            .guard
            .config
            .permits(&connection, parent, provider.as_deref(), role)
            .await?;
        if !self.proxy.is_live() {
            return Err(changed_route());
        }
        Ok((!allowed).then_some(REFUSAL))
    }
}

async fn read_helper(
    connection: &CodexAppServerConnection,
    id: &str,
) -> Result<CodexThreadReading, CodexError> {
    request_thread_reading(connection, id, CODEX_REQUEST_TIMEOUT)
        .await?
        .filter(|thread| thread.id.as_deref() == Some(id))
        .ok_or_else(|| CodexError::Transport {
            detail: "Codex did not identify the conversation to reopen.".to_owned(),
            cause: None,
        })
}

/// A direct helper takes a local override. A V2 child starts from its own
/// parent's config even when the resume request supplies overrides. Returns
/// whether the helper can take direct input. Fails before an unsafe reopen.
pub(in crate::session) async fn prepare_helper_resume(
    proxy: Option<&CodexProxy>,
    connection: &CodexAppServerConnection,
    thread_id: &str,
    session: SessionId,
    target: ReopenTarget<'_>,
    config: &mut Option<Map<String, Value>>,
) -> Result<bool, CodexError> {
    let guard = proxy.and_then(|proxy| lock(&proxy.helper_search).clone());
    let approved_direct = matches!(target, ReopenTarget::ApprovedHelper(_));
    if approved_direct && guard.is_none() {
        return Ok(true);
    }
    let helper = read_helper(connection, thread_id).await?;
    if approved_direct && !helper.can_accept_direct_input {
        return Err(unavailable());
    }
    let role = match target {
        ReopenTarget::Registered(role) | ReopenTarget::RestoreHelper(role) => {
            RecordedRole::Known(role)
        }
        ReopenTarget::ApprovedHelper(lookup) => RecordedRole::Lookup(session, lookup),
    };
    if let Some(guard) = guard
        && guard.restricted(&helper, role).await?
    {
        if helper.can_accept_direct_input {
            disable_web_search(config.get_or_insert_with(Map::new));
        } else if !guard
            .config
            .permits(
                connection,
                helper.spawned_by.as_deref().ok_or_else(unavailable)?,
                helper.model_provider.as_deref(),
                Role::Named,
            )
            .await?
        {
            return Err(CodexError::Transport {
                detail: REFUSAL.to_owned(),
                cause: None,
            });
        }
    }
    Ok(helper.can_accept_direct_input)
}
