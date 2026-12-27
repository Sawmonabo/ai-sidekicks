//! A session's installed packs and the skill identities shared by the drivers and the queue.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::QueuedSkillPick;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_std::port_registration::PortRegistration;

use crate::driver::contract::error::DriverError;
use crate::driver::native_helpers::{HelperServer, PackAgent};
use crate::driver::session_control::SubagentDefinition;

/// A listed skill and the name the target provider uses in its own inventory.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SkillGrant {
    /// The original folder and name, unchanged across providers.
    pub source: QueuedSkillPick,
    /// Its command, including the target provider's sigil.
    pub command: String,
    /// Spellings from the other providers, for messages redirected after composition.
    pub alternatives: Vec<String>,
    /// The plugin supplying the skill, absent for a native folder.
    pub plugin: Option<String>,
    /// The provider's own installed plugin ID for a native plugin, independent of account path.
    pub installed_plugin_id: Option<String>,
}

/// The skill block of a shared provider pack. Its files are daemon-owned copies.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SkillPack {
    /// The local marketplace file for the pack.
    pub marketplace: PathBuf,
    /// This pack's own marketplace name.
    pub name: String,
    /// The stable location for each origin's plugin, including empty ones.
    pub plugins: BTreeMap<String, PathBuf>,
    /// The installed or reserved plugin IDs, shared across projects on this provider.
    #[serde(skip)]
    pub installed: Arc<RwLock<BTreeSet<String>>>,
    /// Native folders switched off in the app.
    pub disabled_paths: Vec<PathBuf>,
    /// Native names switched off, after project choices override global ones.
    pub disabled_names: BTreeSet<String>,
    /// Skills selectable here, by their original identity.
    pub grants: Vec<SkillGrant>,
    /// Only the copied plugin contents. Native skill edits need no reinstall.
    pub plugin_revision: String,
    /// A digest of the folder revisions, call forms and switches this pack carries.
    pub revision: String,
}

impl SkillPack {
    /// True only for a managed plugin that belongs to another project.
    pub fn excludes(&self, plugin_id: &str) -> bool {
        plugin_id.split_once('@').is_some_and(|(_, marketplace)| {
            marketplace.starts_with(MARKETPLACE_PREFIX) && marketplace != self.name
        })
    }

    /// The IDs this thread must exclude, including packs created after its launch.
    pub fn disabled_plugin_ids(&self) -> Vec<String> {
        self.installed
            .read()
            .expect("the pack index has a single writer")
            .iter()
            .filter(|id| self.excludes(id))
            .cloned()
            .collect()
    }
}

/// Reserved marketplace names distinguish managed copies from installed third-party plugins.
pub const MARKETPLACE_PREFIX: &str = "sidekicks-pack-";

/// The daemon registers the pack library once the providers and the skill list are both live.
pub type SessionPacks = Arc<PortRegistration<Arc<dyn SessionPackSource>>>;

/// Build the current pack for an already activated session scope. A driver
/// can serialize this part with installation without locking during activation.
pub type SkillPreparation<'a> = BoxFuture<'a, Result<Arc<SkillPack>, DriverError>>;

/// A launch can enable memory. A crossing plan needs a complete list of readable roles.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NativeAgentRead {
    /// Supply the native definitions for a launch or refresh.
    Launch {
        /// Whether the caller has authorized reading agent memory.
        auto_memory: bool,
    },
    /// Fail the handoff when an applicable role cannot be read. Never load memory.
    PlanHandoff,
}

/// Reads a session's authorized skill set and prepares any provider plugin folders.
pub trait SessionPackSource: Send + Sync {
    /// A session's active definitions, re-read when a driver reloads its helpers.
    fn agents(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<Vec<PackAgent>, DriverError>>;

    /// A portable definition's published name can have a collision suffix.
    /// Read the exact revision without loading a helper roster.
    fn published_role_name(
        &self,
        provider: &ProviderId,
        definition_id: AgentDefinitionId,
        revision: &WireInstant,
    ) -> Option<String>;

    /// Private declarations for one captured native role, verified again at launch.
    fn role_servers(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        definition_id: AgentDefinitionId,
        revision: String,
    ) -> BoxFuture<'_, Result<Vec<HelperServer>, DriverError>>;

    /// The provider's own definitions for a launch, idle change or crossing plan.
    fn native_agents(
        &self,
        session_id: SessionId,
        binding: ProviderCommandBinding,
        working_folder: PathBuf,
        purpose: NativeAgentRead,
    ) -> BoxFuture<'_, Result<Vec<SubagentDefinition>, DriverError>>;

    /// A provider installed a new project on a shared account. Other threads need fresh settings.
    fn plugins_installed(&self);

    /// Signals that a provider observed a change to its own skill inventory.
    fn skills_changed(&self);

    /// Select the session's project and activate its place before reading the pack.
    fn select_skills(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<SkillPreparation<'_>, DriverError>>;

    /// Reuses the project and place's pack, rebuilding only after its sources change.
    fn skills(&self, session_id: SessionId, provider: ProviderId) -> SkillPreparation<'_> {
        Box::pin(async move {
            let prepare = self.select_skills(session_id, provider).await?;
            prepare.await
        })
    }
}
