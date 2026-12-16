//! The file rules a provider supplies for the machine's skill library.

use super::contract::error::DriverError;
use futures::future::BoxFuture;
use sidekicks_contracts::skill::SkillListEntry;
use std::path::{Path, PathBuf};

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
    /// Whether the provider's settings permit the skill to load.
    pub enabled: bool,
    /// The provider's own load failure, where it reported one.
    pub error: Option<String>,
}

/// Reads the settings that actually exist for a project and the selected account.
pub type SkillVisibility = fn(Option<&Path>, Option<&Path>) -> Vec<String>;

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
    /// Files whose changes affect a provider's skill visibility.
    pub settings: &'static [&'static str],
    /// Reads settings that suppress skills by name from an account and a project.
    pub disabled_names: Option<SkillVisibility>,
}

/// How a provider names skills and keeps its inventory current.
pub trait SkillInventory {
    /// The native name of a skill beside an earlier folder with the same name, if any.
    fn native_skill_name(
        &self,
        entry: &SkillListEntry,
        earlier: Option<&SkillListEntry>,
    ) -> (String, Option<&'static str>);

    /// Refreshes the live sessions whose skill pack changed since their last load.
    fn refresh_skills(&self) -> BoxFuture<'_, Result<(), DriverError>>;

    /// Evidence from the provider's own skill listing for this working folder.
    fn skill_load_reports(
        &self,
        _folder: PathBuf,
        _place: Option<sidekicks_contracts::place::WslPlace>,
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

    fn refresh_skills(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}
