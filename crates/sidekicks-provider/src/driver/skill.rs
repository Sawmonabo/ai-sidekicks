//! The provider's skill discovery rules and the settings shared with saved agents.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::skill::SkillListEntry;

use super::contract::error::DriverError;

/// A skill as the provider loads it, before any display truncation.
pub struct ProviderSkillReading {
    /// The name the provider would use.
    pub name: String,
    /// Its description when one is available.
    pub description: Option<String>,
}

/// The facts the provider's own listing reports about one file.
pub struct SkillLoadReport {
    /// Absolute path to the entry file.
    pub path: PathBuf,
    /// Whether the provider's settings permit the skill to load, when explicitly reported.
    pub enabled: Option<bool>,
    /// The provider's own load failure, where it reported one.
    pub error: Option<String>,
}

/// Only the explicit switches in one settings file, safe to return from a distribution.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileVisibility {
    /// Named skills with an explicit choice. A nearer choice replaces an earlier one.
    pub skill_enabled: HashMap<String, bool>,
    /// Agent names the provider refuses to start as helpers.
    pub disabled_agents: HashSet<String>,
    /// The provider refuses every helper, including ones added after this read.
    pub all_agents_disabled: bool,
}

/// Reads one watched settings file on the machine that owns it.
pub type ReadVisibility = fn(&Path) -> BoxFuture<'_, std::io::Result<FileVisibility>>;

/// Where skills live under a home or a project directory and how a provider loads them.
#[derive(Clone, Copy, Debug)]
pub struct ProviderSkillFiles {
    /// Personal roots in discovery order.
    pub home_roots: &'static [&'static str],
    /// Project roots in discovery order.
    pub project_roots: &'static [&'static str],
    /// How far below the root to follow visible directories for a skill folder.
    pub folder_depth: usize,
    /// Reads one entry file given its text and folder name.
    pub read: fn(&str, &str) -> Result<ProviderSkillReading, String>,
    /// Project settings in application order. The first file also lives in the account home.
    pub settings: &'static [&'static str],
    /// Reads switches by name when the provider records them in settings.
    pub read_visibility: Option<ReadVisibility>,
}

/// How a provider names skills and keeps its inventory current.
pub trait SkillInventory {
    /// The native name of a skill beside an earlier folder with the same name, if any.
    fn native_skill_name(
        &self,
        entry: &SkillListEntry,
        earlier: Option<&SkillListEntry>,
    ) -> (String, Option<&'static str>);

    /// Refreshes changed packs. An explicit reload also refreshes unchanged provider caches.
    fn refresh_skills(&self, force_reload: bool) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Evidence from the provider's own skill listing for this working folder.
    fn skill_load_reports(
        &self,
        _folder: PathBuf,
        _place: Option<sidekicks_contracts::place::WslPlace>,
        _account: Option<ProviderAccountId>,
        _force_reload: bool,
    ) -> BoxFuture<'_, Result<Vec<SkillLoadReport>, DriverError>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl SkillInventory for super::contract::MockProviderDriver {
    fn native_skill_name(
        &self,
        entry: &SkillListEntry,
        _earlier: Option<&SkillListEntry>,
    ) -> (String, Option<&'static str>) {
        (entry.name.as_str().to_owned(), None)
    }

    fn refresh_skills(&self, _force_reload: bool) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}
