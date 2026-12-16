//! Skill names, defaults and visibility as Claude Code reads them.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use crate::lifecycle::ClaudeDriver;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::skill::SkillInventory;
use sidekicks_provider::driver::skill::{ProviderSkillFiles, ProviderSkillReading};
use sidekicks_std::yaml::{read_front_matter, split_front_matter};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory as _};

/// The personal and project folders and settings followed for skills.
pub(super) const FILES: ProviderSkillFiles = ProviderSkillFiles {
    home_roots: &[".claude/skills"],
    project_roots: &[".claude/skills"],
    folder_depth: 1,
    settings: &[".claude/settings.json", ".claude/settings.local.json"],
    read: read_entry,
    disabled_names: Some(disabled_names),
};

#[derive(Default, Deserialize)]
struct FrontMatter {
    name: Option<String>,
    description: Option<String>,
}

fn valid_name(name: &str) -> bool {
    !name.chars().any(|character| {
        matches!(character, '<' | '>' | '\u{034f}' | '\u{115f}' | '\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
            || character != ' ' && character.is_whitespace()
            || matches!(character.general_category(), GeneralCategory::Control
                | GeneralCategory::Format | GeneralCategory::PrivateUse | GeneralCategory::Unassigned)
    })
}

fn read_entry(text: &str, folder: &str) -> Result<ProviderSkillReading, String> {
    if folder.eq_ignore_ascii_case("synced")
        || folder == "anthropic-skills"
        || folder.starts_with("anthropic-skills:")
    {
        return Err("This skill folder name is reserved.".to_owned());
    }
    if !valid_name(folder) {
        return Err(
            "The folder name has a character that cannot be used in a skill name.".to_owned(),
        );
    }
    // A broken header is ignored. Instructions are still available by folder name.
    let (fields, body) = match split_front_matter(text) {
        Ok(Some(entry)) => (
            read_front_matter::<FrontMatter>(entry.yaml).unwrap_or_default(),
            entry.body,
        ),
        Ok(None) | Err(_) => (FrontMatter::default(), text),
    };
    let name = match fields.name.as_deref() {
        Some(name) if !name.trim().is_empty() && valid_name(name) => name.trim(),
        Some(name) if !name.is_empty() => {
            tracing::warn!(
                folder,
                "Skill name contains a refused character, using its folder name"
            );
            folder
        }
        _ => folder,
    };
    Ok(ProviderSkillReading {
        name: name.to_owned(),
        description: fields
            .description
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                body.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_owned)
            }),
    })
}

#[derive(Deserialize)]
struct Settings {
    #[serde(default, rename = "skillOverrides")]
    overrides: HashMap<String, String>,
}

fn disabled_names(account: Option<&Path>, project: Option<&Path>) -> Vec<String> {
    let mut names = HashMap::new();
    for file in account
        .into_iter()
        .map(|folder| folder.join("settings.json"))
        .chain(
            project
                .into_iter()
                .flat_map(|root| FILES.settings.iter().map(move |path| root.join(path))),
        )
    {
        match fs::read(&file) {
            Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
                Ok(settings) => names.extend(settings.overrides),
                Err(error) => {
                    tracing::warn!(%error, path = %file.display(), "Cannot read skill overrides");
                }
            },
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, path = %file.display(), "Cannot open skill overrides");
            }
        }
    }
    names
        .into_iter()
        .filter_map(|(name, value)| (value == "off").then_some(name))
        .collect()
}

impl SkillInventory for ClaudeDriver {
    fn native_skill_name(
        &self,
        entry: &sidekicks_contracts::skill::SkillListEntry,
        earlier: Option<&sidekicks_contracts::skill::SkillListEntry>,
    ) -> (String, Option<&'static str>) {
        (crate::session_pack::native_skill_name(entry, earlier), None)
    }

    fn refresh_skills(&self) -> BoxFuture<'_, Result<(), DriverError>> {
        self.refresh_packs(false).boxed()
    }
}
