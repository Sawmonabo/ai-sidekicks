//! Codex skill discovery and typed YAML fields, including its repair of unquoted prose.

use std::borrow::Cow;
use std::path::PathBuf;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::{Deserialize, Deserializer};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::skill::{ProviderSkillFiles, ProviderSkillReading, SkillInventory};
use sidekicks_std::yaml::{read_typed_front_matter, split_trimmed_front_matter};

use crate::descriptor::DESCRIPTOR;
use crate::lifecycle::CodexDriver;

/// Codex reports disabled skills by path. `agents.enabled` controls tools for the whole session.
pub(super) const FILES: ProviderSkillFiles = ProviderSkillFiles {
    home_roots: &[".agents/skills", ".codex/skills"],
    project_roots: &[".codex/skills", ".agents/skills"],
    folder_depth: 6,
    settings: &[".codex/config.toml"],
    read: read_entry,
    read_visibility: None,
};

const FIELDS: &[&str] = &["name", "description", "metadata", "short-description"];

#[derive(Deserialize)]
struct FrontMatter {
    #[serde(default, deserialize_with = "scalar")]
    name: Option<String>,
    #[serde(default, deserialize_with = "scalar")]
    description: Option<String>,
    #[serde(rename = "metadata")]
    _metadata: Option<Metadata>,
}

#[derive(Deserialize)]
struct Metadata {
    #[serde(default, rename = "short-description", deserialize_with = "scalar")]
    _short_description: Option<String>,
}

fn scalar<'de, D: Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    // Reading text first keeps plain numbers and booleans in their original spelling.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Scalar {
        Text(String),
        Number(serde_json::Number),
        Flag(bool),
    }
    Ok(
        Option::<Scalar>::deserialize(input)?.and_then(|value| match value {
            Scalar::Text(text) if text.eq_ignore_ascii_case("null") => None,
            Scalar::Text(text) => Some(text),
            Scalar::Number(number) => Some(number.to_string()),
            Scalar::Flag(flag) => Some(flag.to_string()),
        }),
    )
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_entry(text: &str, folder: &str) -> Result<ProviderSkillReading, String> {
    let yaml = split_trimmed_front_matter(text)
        .ok()
        .flatten()
        .map(|entry| entry.yaml)
        .filter(|yaml| !yaml.is_empty())
        .ok_or("Missing YAML front matter delimited by ---")?;
    let parse = |yaml: &str| read_typed_front_matter::<FrontMatter>(yaml, FIELDS);
    let fields = parse(yaml)
        .or_else(|error| {
            repair(yaml)
                .and_then(|fixed| parse(&fixed).ok())
                .ok_or(error)
        })
        .map_err(|error| format!("Invalid YAML. {}", error.failure))?;
    let name = fields
        .name
        .as_deref()
        .map(single_line)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| single_line(folder));
    if let Some(limit) = DESCRIPTOR.skill_name_max_length
        && name.chars().count() as u64 > limit
    {
        return Err(format!(
            "The name exceeds the maximum length of {limit} characters."
        ));
    }
    let description = fields
        .description
        .as_deref()
        .map(single_line)
        .filter(|text| !text.is_empty())
        .ok_or("Missing field `description`")?;
    Ok(ProviderSkillReading {
        name,
        description: Some(description),
    })
}

fn repair(yaml: &str) -> Option<String> {
    let mut block = None;
    let mut changed = false;
    let mut repaired = Vec::new();
    for line in yaml.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if block.is_some_and(|start| indent > start || line.trim().is_empty()) {
            repaired.push(Cow::Borrowed(line));
            continue;
        }
        block = None;
        let mut result = Cow::Borrowed(line);
        if let Some((key, value)) = line.split_once(':')
            && !key.trim().is_empty()
            && value.starts_with(char::is_whitespace)
        {
            let start = value.trim_start();
            let comment = start
                .match_indices('#')
                .find(|(at, _)| *at == 0 || start[..*at].ends_with(char::is_whitespace));
            let scalar = start[..comment.map_or(start.len(), |(at, _)| at)].trim_end();
            if scalar.starts_with(['|', '>']) {
                block = Some(indent);
            } else if !scalar.starts_with(['\'', '"'])
                && (scalar
                    .match_indices(':')
                    .any(|(at, _)| scalar[at + 1..].starts_with(char::is_whitespace))
                    || scalar.starts_with(['[', '{', '@', '`'])
                        && read_typed_front_matter::<serde::de::IgnoredAny>(scalar, FIELDS)
                            .is_err())
            {
                let prefix = &value[..value.len() - start.len()];
                let suffix = &start[scalar.len()..];
                result = Cow::Owned(format!(
                    "{key}:{prefix}'{}'{suffix}",
                    scalar.replace('\'', "''")
                ));
                changed = true;
            }
        }
        repaired.push(result);
    }
    changed.then(|| repaired.join("\n"))
}

impl SkillInventory for CodexDriver {
    fn native_skill_name(
        &self,
        entry: &sidekicks_contracts::skill::SkillListEntry,
        _earlier: Option<&sidekicks_contracts::skill::SkillListEntry>,
    ) -> (String, Option<&'static str>) {
        (
            entry.name.as_str().to_owned(),
            Some(
                "Pick this skill in the composer to select its folder. Codex can read a typed name as a variable or a connector.",
            ),
        )
    }

    fn refresh_skills(&self, force_reload: bool) -> BoxFuture<'_, Result<(), DriverError>> {
        self.refresh_packs(force_reload).boxed()
    }

    fn skill_load_reports(
        &self,
        folder: PathBuf,
        place: Option<sidekicks_contracts::place::WslPlace>,
        account: Option<ProviderAccountId>,
        force_reload: bool,
    ) -> BoxFuture<'_, Result<Vec<sidekicks_provider::driver::skill::SkillLoadReport>, DriverError>>
    {
        self.read_skill_reports(folder, place, account, force_reload)
            .boxed()
    }
}
