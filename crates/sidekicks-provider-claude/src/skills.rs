//! Claude Code's skill names and the settings that switch off skills and agents.

use std::path::Path;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::skill::{
    FileVisibility, ProviderSkillFiles, ProviderSkillReading, SkillInventory,
};
use sidekicks_std::yaml::{read_front_matter, split_front_matter};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory as _};

use crate::lifecycle::ClaudeDriver;
use crate::session::settings_file::{find_claude_setting, read_claude_settings_file};

/// The personal and project folders and settings followed for skills.
pub(super) const FILES: ProviderSkillFiles = ProviderSkillFiles {
    home_roots: &[".claude/skills"],
    project_roots: &[".claude/skills"],
    folder_depth: 1,
    settings: &[".claude/settings.json", ".claude/settings.local.json"],
    read: read_entry,
    read_visibility: Some(read_visibility),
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

fn read_visibility(file: &Path) -> BoxFuture<'_, std::io::Result<FileVisibility>> {
    async move {
        let mut visibility = FileVisibility::default();
        let Some(settings) = read_claude_settings_file(file).await? else {
            return Ok(visibility);
        };
        if let Some(Value::Object(overrides)) = settings.get("skillOverrides") {
            visibility
                .skill_enabled
                .extend(overrides.iter().filter_map(|(name, choice)| {
                    choice
                        .as_str()
                        .map(|choice| (name.clone(), choice != "off"))
                }));
        }
        if let Some(Value::Array(denied)) = find_claude_setting(&settings, &["permissions", "deny"])
        {
            for rule in denied.iter().filter_map(Value::as_str) {
                if rule == "Agent" {
                    visibility.all_agents_disabled = true;
                } else if let Some(name) = rule
                    .strip_prefix("Agent(")
                    .and_then(|s| s.strip_suffix(')'))
                {
                    visibility.disabled_agents.insert(name.to_owned());
                }
            }
        }
        Ok(visibility)
    }
    .boxed()
}

impl SkillInventory for ClaudeDriver {
    fn native_skill_name(
        &self,
        entry: &sidekicks_contracts::skill::SkillListEntry,
        earlier: Option<&sidekicks_contracts::skill::SkillListEntry>,
    ) -> (String, Option<&'static str>) {
        (crate::session_pack::native_skill_name(entry, earlier), None)
    }

    fn refresh_skills(&self, force_reload: bool) -> BoxFuture<'_, Result<(), DriverError>> {
        self.refresh_packs(force_reload).boxed()
    }
}
