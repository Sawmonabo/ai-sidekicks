//! Which bindings Codex's config layers declare, read from `config/read` replies alone: each layer
//! that declares a server with its transport binds it, each higher layer naming the same server
//! supersedes or switches it off there, and each server's view is Codex's own merge at that root,
//! or its own layer's entry where a layer of another role declares the name over it.

use serde_json::{Map, Value};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::mcp::server::inventory::{
    McpManagedLayer, McpManagedLayerKind, McpOverrideOrigin,
};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::mcp_server::read::{
    McpRootReading, McpServerDeclaration, McpServerPolicy,
};

use crate::DESCRIPTOR;
use crate::config_read::{CodexConfigLayer, CodexConfigLayerSource};
use crate::mcp::config::server_entry::{
    CodexServerTransport, has_transport, is_switched_off, read_codex_server_entry,
    read_codex_server_transport, read_switch, sets_other_members,
};
use crate::mcp::config::{CodexLoadedServer, CodexMcpConfigReading, CodexRootConfigRead};
use crate::thread::settings::MCP_SERVERS_KEY;

/// The config table of the plugins' switches and their servers' overrides.
pub(crate) const PLUGINS_KEY: &str = "plugins";

/// A layer that can own a tool-server transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayerRole {
    /// The person's settings.
    User,
    /// A repository's settings.
    Project,
    /// Machine or organization settings.
    Administrator,
}

// One layer Codex merges, with its role, its servers and where it comes from: the file it is
// written in, or for an administrator's layer in no file, its kind.
struct RankedLayer<'read> {
    role: LayerRole,
    above_session: bool,
    servers: Option<&'read Map<String, Value>>,
    origin: Option<McpOverrideOrigin>,
}

// A declaration being gathered across the reads, the transport its view declares, and whether its
// view came from a read where no project layer names its server, the view a server outside any
// project has.
struct DeclarationDraft {
    declaration: McpServerDeclaration,
    transport: Option<CodexServerTransport>,
    is_view_outside_projects: bool,
}

impl RankedLayer<'_> {
    fn server(&self, name: &str) -> Option<&Value> {
        self.servers.and_then(|servers| servers.get(name))
    }
}

/// The bindings, views, per-root provider-loaded sets and loaded servers the `config/read` replies
/// in `reads` declare, the plugins' servers aside.
pub(crate) fn attribute_codex_mcp_servers(reads: &[CodexRootConfigRead]) -> CodexMcpConfigReading {
    let provider = DESCRIPTOR.provider_id();
    let mut drafts: Vec<DeclarationDraft> = Vec::new();
    let mut isolated = Vec::new();
    let mut legacy_managed = Vec::new();
    let mut roots = Vec::new();
    let mut session_configs = Vec::new();
    let mut loaded_servers: Vec<CodexLoadedServer> = Vec::new();
    let mut is_machine_managed = false;
    for root_read in reads {
        let root = root_read.root.as_ref();
        let effective = root_read
            .read
            .config
            .get(MCP_SERVERS_KEY)
            .and_then(Value::as_object);
        // Codex lists its layers highest precedence first; a layer it ignores binds nothing.
        let layers: Vec<RankedLayer<'_>> = root_read
            .read
            .layers
            .iter()
            .flatten()
            .filter(|layer| layer.disabled_reason.is_none())
            .filter_map(|layer| rank_layer(layer, root))
            .collect();
        let mut candidates = Vec::new();
        let mut provider_loaded: Vec<McpServerBindingRef> = Vec::new();
        for (index, layer) in layers.iter().enumerate() {
            for (name, entry) in layer.servers.into_iter().flatten() {
                if !has_transport(entry) {
                    continue;
                }
                let Ok(server_name) = McpServerName::new(name.clone()) else {
                    continue;
                };
                if layer.above_session && !legacy_managed.contains(&server_name) {
                    legacy_managed.push(server_name.clone());
                }
                let binding = match layer.role {
                    LayerRole::User => McpServerBindingRef::User {
                        provider: provider.clone(),
                        server_name,
                    },
                    LayerRole::Project => {
                        let Some(root) = root else {
                            continue;
                        };
                        McpServerBindingRef::Project {
                            provider: provider.clone(),
                            scope_ref: root.path.clone(),
                            place: root.place.clone(),
                            server_name,
                        }
                    }
                    LayerRole::Administrator => {
                        is_machine_managed = true;
                        McpServerBindingRef::Managed {
                            provider: provider.clone(),
                            server_name,
                        }
                    }
                };
                let merged = effective.and_then(|servers| servers.get(name));
                // A second transport is another binding. Its headers, command and grants
                // must not be inherited through the provider's recursive table merge.
                let shared_name = layers.iter().any(|other| {
                    other.role != layer.role && other.server(name).is_some_and(has_transport)
                });
                if shared_name && let Some(members) = entry.as_object() {
                    isolated.push((
                        root.cloned(),
                        binding.clone(),
                        sidekicks_provider::driver::mcp_server::write::McpServerEntry::from_members(
                            members.clone(),
                        ),
                    ));
                }
                let project_changes_other_scope = layer.role != LayerRole::Project
                    && layers.iter().any(|other| {
                        other.role == LayerRole::Project && other.server(name).is_some()
                    });
                let view_entry = merged
                    .filter(|merged| {
                        !shared_name && !project_changes_other_scope && has_transport(merged)
                    })
                    .unwrap_or(entry);
                let enabled = layers[..index]
                    .iter()
                    .filter_map(|higher| higher.server(name))
                    .filter(|entry| !has_transport(entry))
                    .find_map(read_switch)
                    .or_else(|| read_switch(view_entry))
                    .unwrap_or(true);
                candidates.push(
                    sidekicks_provider::driver::mcp_server::read::McpConfiguredServer {
                        binding: binding.clone(),
                        is_enabled: enabled,
                        declared: None,
                        plugin: None,
                    },
                );
                // Layers rank highest first, so the first that declares the name is what loads.
                if !loaded_servers.iter().any(|loaded| {
                    loaded.root.as_ref() == root
                        && loaded.binding.server_name() == binding.server_name()
                }) {
                    loaded_servers.push(CodexLoadedServer {
                        root: root.cloned(),
                        binding: binding.clone(),
                        is_switched_on: enabled,
                    });
                }
                let Some(declared) = read_codex_server_entry(view_entry, &binding) else {
                    continue;
                };
                let (superseded_in, disabled_in) = read_overrides(&layers[..index], layer, name);
                if root.is_some()
                    && layer.role != LayerRole::User
                    && is_loaded_without_user_layers(&layers, name)
                    && !provider_loaded.contains(&binding)
                {
                    provider_loaded.push(binding.clone());
                }
                let is_view_outside_projects = !layers
                    .iter()
                    .any(|named| named.role == LayerRole::Project && named.server(name).is_some());
                gather(
                    &mut drafts,
                    DeclarationDraft {
                        declaration: McpServerDeclaration {
                            binding,
                            config: declared.config,
                            superseded_in,
                            disabled_in,
                            is_read_only: layer.role == LayerRole::Administrator,
                            sign_in_settings: declared.sign_in_settings,
                            is_switch_kept_by_daemon: false,
                            tool_defaults: declared.tool_defaults,
                            kept_out_by: Vec::new(),
                            native_signed_in: None,
                            display_name: None,
                            plugin_label: None,
                            unreported_text: None,
                            description: None,
                            organization_managed: None,
                            plugin_verdict: None,
                        },
                        transport: read_codex_server_transport(view_entry),
                        is_view_outside_projects,
                    },
                );
            }
        }
        session_configs.push(
            sidekicks_provider::driver::mcp_server::read::McpSessionConfig {
                root: root.cloned(),
                servers: candidates,
            },
        );
        if let Some(root) = root {
            roots.push(McpRootReading {
                root: root.clone(),
                // The requirements' allow list fills it once the read has every declaration.
                kept_out_server_names: Vec::new(),
                provider_loaded,
            });
        }
    }
    let mut transports = Vec::with_capacity(drafts.len());
    let mut declarations = Vec::with_capacity(drafts.len());
    for draft in drafts {
        if let Some(transport) = draft.transport {
            transports.push((draft.declaration.binding.clone(), transport));
        }
        declarations.push(draft.declaration);
    }
    CodexMcpConfigReading {
        declarations,
        session_configs,
        transports,
        roots,
        is_machine_managed,
        // Codex's config layers carry no allow or deny list; its requirements file does.
        server_policy: McpServerPolicy::default(),
        // The CLI reports restrictions after the read gathers every declaration.
        home_kept_out_server_names: Vec::new(),
        refused_when_sent: Vec::new(),
        loaded_servers,
        plugin_switch_origins: Vec::new(),
        isolated,
        legacy_managed,
        config_versions: Vec::new(),
        failed_roots: Vec::new(),
        failed_accounts: Vec::new(),
    }
}

/// Returns the source of a plugin server's switch. Only the provider's list decides
/// whether the switch is off.
pub(super) fn plugin_switch_origin(
    read: &CodexRootConfigRead,
    plugin_key: &str,
    server: &str,
) -> Option<McpOverrideOrigin> {
    let source = [
        format!("{PLUGINS_KEY}.{plugin_key}.{MCP_SERVERS_KEY}.{server}.enabled"),
        format!("{PLUGINS_KEY}.{plugin_key}.enabled"),
        format!("{PLUGINS_KEY}._default.enabled"),
    ]
    .into_iter()
    .find_map(|key| read.read.origins.get(&key))?;
    layer_origin(&source.name, read.root.as_ref())?.1
}

fn rank_layer<'read>(
    layer: &'read CodexConfigLayer,
    root: Option<&PlacedPath>,
) -> Option<RankedLayer<'read>> {
    let (role, origin) = layer_origin(&layer.name, root)?;
    Some(RankedLayer {
        role,
        above_session: matches!(
            layer.name.kind.as_str(),
            CodexConfigLayerSource::LEGACY_MANAGED_FILE_KIND
                | CodexConfigLayerSource::LEGACY_MANAGED_MDM_KIND
        ),
        servers: layer.config.get(MCP_SERVERS_KEY).and_then(Value::as_object),
        origin,
    })
}

impl LayerRole {
    /// Classifies a provider layer. Launch flags and unknown layers declare no binding.
    pub(crate) fn of_source(source: &CodexConfigLayerSource) -> Option<Self> {
        Some(match source.kind.as_str() {
            CodexConfigLayerSource::USER_KIND => LayerRole::User,
            CodexConfigLayerSource::PROJECT_KIND => LayerRole::Project,
            CodexConfigLayerSource::MDM_KIND
            | CodexConfigLayerSource::SYSTEM_KIND
            | CodexConfigLayerSource::ENTERPRISE_MANAGED_KIND
            | CodexConfigLayerSource::LEGACY_MANAGED_FILE_KIND
            | CodexConfigLayerSource::LEGACY_MANAGED_MDM_KIND => LayerRole::Administrator,
            _ => return None,
        })
    }

    /// Whether the transport belongs to this binding's scope.
    pub(crate) fn owns(self, binding: &McpServerBindingRef) -> bool {
        matches!(
            (self, binding),
            (Self::User, McpServerBindingRef::User { .. })
                | (Self::Project, McpServerBindingRef::Project { .. })
                | (Self::Administrator, McpServerBindingRef::Managed { .. })
        )
    }
}

fn layer_origin(
    source: &CodexConfigLayerSource,
    root: Option<&PlacedPath>,
) -> Option<(LayerRole, Option<McpOverrideOrigin>)> {
    let role = LayerRole::of_source(source)?;
    // A project root in a WSL distribution is read in its Linux form; no other layer names a root.
    let place = root
        .and_then(|root| root.place.clone())
        .filter(|_| role == LayerRole::Project);
    let rules = if place.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    let file = source.config_file(rules).and_then(|path| {
        Some(PlacedPath {
            path: FilesystemPath::new(path).ok()?,
            place,
        })
    });
    let origin = if role == LayerRole::Administrator {
        let managed_layer = match source.kind.as_str() {
            CodexConfigLayerSource::MDM_KIND | CodexConfigLayerSource::LEGACY_MANAGED_MDM_KIND => {
                McpManagedLayerKind::DeviceManagement
            }
            CodexConfigLayerSource::ENTERPRISE_MANAGED_KIND => {
                McpManagedLayerKind::OrganizationCloud
            }
            _ => McpManagedLayerKind::AdministratorFile,
        };
        Some(McpOverrideOrigin::ManagedLayer(McpManagedLayer {
            managed_layer,
            provider_account_id: None,
            disabled_reason: None,
        }))
    } else {
        file.map(McpOverrideOrigin::Placed)
    };
    Some((role, origin))
}

// The origins of the layers in `higher` whose entry for `name` takes the place of `layer`'s
// declaration (a declaration of another binding, or an override of any member but the switch),
// and of those whose entry switches it off.
fn read_overrides(
    higher: &[RankedLayer<'_>],
    layer: &RankedLayer<'_>,
    name: &str,
) -> (Vec<McpOverrideOrigin>, Vec<McpOverrideOrigin>) {
    let mut superseded_in: Vec<McpOverrideOrigin> = Vec::new();
    let mut disabled_in: Vec<McpOverrideOrigin> = Vec::new();
    for overriding in higher {
        let Some(entry) = overriding.server(name) else {
            continue;
        };
        // A layer of no known origin cannot be named; a profile over the user's own file is the
        // same file.
        let Some(file) = overriding.origin.as_ref() else {
            continue;
        };
        if Some(file) == layer.origin.as_ref() {
            continue;
        }
        if has_transport(entry) {
            // A declaration in a layer of the same role is the same binding.
            if overriding.role != layer.role {
                push_once(&mut superseded_in, file);
            }
            continue;
        }
        if is_switched_off(entry) {
            push_once(&mut disabled_in, file);
        }
        if sets_other_members(entry) {
            push_once(&mut superseded_in, file);
        }
    }
    (superseded_in, disabled_in)
}

// Whether a session whose Codex home holds none of the person's own config loads `name`: the
// highest project or administrator layer that sets its switch decides, and it is on by default.
fn is_loaded_without_user_layers(layers: &[RankedLayer<'_>], name: &str) -> bool {
    layers
        .iter()
        .filter(|layer| layer.role != LayerRole::User)
        .find_map(|layer| read_switch(layer.server(name)?))
        .unwrap_or(true)
}

// Adds `draft` to `drafts`, or folds it into the draft of the same binding another read gave: their
// files joined, and the view taken from a read where no project names the server where one does.
fn gather(drafts: &mut Vec<DeclarationDraft>, draft: DeclarationDraft) {
    let Some(kept) = drafts
        .iter_mut()
        .find(|kept| kept.declaration.binding == draft.declaration.binding)
    else {
        drafts.push(draft);
        return;
    };
    for file in &draft.declaration.superseded_in {
        push_once(&mut kept.declaration.superseded_in, file);
    }
    for file in &draft.declaration.disabled_in {
        push_once(&mut kept.declaration.disabled_in, file);
    }
    if draft.is_view_outside_projects && !kept.is_view_outside_projects {
        kept.declaration.config = draft.declaration.config;
        kept.declaration.tool_defaults = draft.declaration.tool_defaults;
        kept.declaration.sign_in_settings = draft.declaration.sign_in_settings;
        kept.transport = draft.transport;
        kept.is_view_outside_projects = true;
    }
}

fn push_once(files: &mut Vec<McpOverrideOrigin>, file: &McpOverrideOrigin) {
    if !files.contains(file) {
        files.push(file.clone());
    }
}
