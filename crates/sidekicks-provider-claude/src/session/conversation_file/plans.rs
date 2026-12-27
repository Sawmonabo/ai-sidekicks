//! What a conversation file says of its plans, read for a purge: every name Claude Code gave the
//! conversation's plan files, the `slug` of its rows, and every plan path it reported, on a plan
//! mode attachment, on the `ExitPlanMode` call and on that call's result.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sidekicks_provider::lenient_json::{LenientList, read_lenient};
use sidekicks_provider::lenient_object;

use crate::session::conversation_file::lines::read_conversation_lines;

// The attachments that carry the plan's path.
const PLAN_ATTACHMENT_TYPES: [&str; 4] = [
    "plan_mode",
    "plan_mode_reentry",
    "plan_mode_exit",
    "plan_file_reference",
];

// The tool Claude Code leaves plan mode through, whose input and result carry the plan's path.
const EXIT_PLAN_MODE_TOOL: &str = "ExitPlanMode";

/// One native conversation, including its transcript copies in this home.
#[derive(Default)]
pub(crate) struct ClaudeConversationPlans {
    plan_slugs: BTreeSet<String>,
    /// Every absolute plan path reported; a path that is not absolute, or a claude.ai address a
    /// session with no disk reports, is left out.
    plan_file_paths: BTreeSet<PathBuf>,
    inherited: BTreeSet<String>,
}

// The members of a row the read takes, each read leniently.
#[derive(Deserialize)]
struct PlanEntry {
    #[serde(rename = "sessionId")]
    native: Option<String>,
    #[serde(rename = "forkedFrom")]
    copied: Option<serde::de::IgnoredAny>,
    #[serde(default, deserialize_with = "read_lenient")]
    slug: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    attachment: Option<PlanAttachment>,
    #[serde(default, deserialize_with = "read_lenient")]
    message: Option<PlanMessage>,
    #[serde(rename = "toolUseResult", default, deserialize_with = "read_lenient")]
    tool_use_result: Option<PlanToolResult>,
}

#[derive(Deserialize)]
struct PlanAttachment {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    attachment_type: Option<String>,
    #[serde(rename = "planFilePath", default, deserialize_with = "read_lenient")]
    plan_file_path: Option<String>,
}

#[derive(Deserialize)]
struct PlanMessage {
    #[serde(default, deserialize_with = "read_lenient")]
    content: Option<LenientList<PlanBlock>>,
}

// A tool call's or a tool result's block, as far as the read needs it.
#[derive(Deserialize)]
struct PlanBlock {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    block_type: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    name: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    input: Option<PlanToolInput>,
    #[serde(default, deserialize_with = "read_lenient")]
    tool_use_id: Option<String>,
}

#[derive(Deserialize)]
struct PlanToolInput {
    #[serde(rename = "planFilePath", default, deserialize_with = "read_lenient")]
    plan_file_path: Option<String>,
}

#[derive(Deserialize)]
struct PlanToolResult {
    #[serde(rename = "filePath", default, deserialize_with = "read_lenient")]
    file_path: Option<String>,
}

/// Adds what `file`'s rows say of its plans to `plans`. Fails as the file cannot be opened or
/// read.
pub(crate) async fn read_claude_conversation_plans(
    opened: tokio::fs::File,
    file: &Path,
    native: &str,
    plans: &mut ClaudeConversationPlans,
) -> io::Result<()> {
    let mut inherited = ClaudeConversationPlans::default();
    let mut valid = true;
    let mut bytes = 0;
    let size = opened.metadata().await?.len();
    // The `ExitPlanMode` calls met so far, whose results come after them.
    let mut exit_plan_calls: HashSet<String> = HashSet::new();
    let end = read_conversation_lines(opened, file, 0, |line| {
        let entry: PlanEntry = line.entry;
        if entry.native.as_deref().is_some_and(|id| id != native) {
            valid = false;
            return ControlFlow::Break(());
        }
        bytes += line.text.len() as u64 + 1;
        let plans = if entry.copied.is_some() {
            &mut inherited
        } else {
            &mut *plans
        };
        if let Some(slug) = entry.slug.filter(|slug| !slug.is_empty()) {
            plans.plan_slugs.insert(slug);
        }
        if let Some(attachment) = entry.attachment
            && attachment
                .attachment_type
                .is_some_and(|kind| PLAN_ATTACHMENT_TYPES.contains(&kind.as_str()))
        {
            plans.add_reported(attachment.plan_file_path.as_deref());
        }
        let blocks = entry
            .message
            .and_then(|message| message.content)
            .into_iter()
            .flat_map(|LenientList(blocks)| blocks);
        let mut is_exit_plan_result = false;
        for block in blocks {
            match block.block_type.as_deref() {
                Some("tool_use") if block.name.as_deref() == Some(EXIT_PLAN_MODE_TOOL) => {
                    let input = block.input.and_then(|input| input.plan_file_path);
                    plans.add_reported(input.as_deref());
                    exit_plan_calls.extend(block.id);
                }
                Some("tool_result") => {
                    is_exit_plan_result |= block
                        .tool_use_id
                        .is_some_and(|call| exit_plan_calls.contains(&call));
                }
                _ => {}
            }
        }
        if is_exit_plan_result {
            let result = entry.tool_use_result.and_then(|result| result.file_path);
            plans.add_reported(result.as_deref());
        }
        ControlFlow::Continue(())
    })
    .await?;
    if !valid || bytes != size || end != size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    plans.inherited.extend(inherited.plan_slugs);
    for path in inherited.plan_file_paths {
        if let Some(stem) = path.file_stem().and_then(OsStr::to_str) {
            plans.inherited.insert(stem.to_owned());
        }
    }
    Ok(())
}

impl ClaudeConversationPlans {
    /// Group proven slugs by directory. Only a recorded proposal can supply
    /// a new slug. An attachment can name any file, so its name must already
    /// belong to this transcript. Never reassign a copied plan to the fork.
    pub(crate) fn collect(
        mut self,
        home: &Path,
        recorded: &[PathBuf],
        folders: &mut BTreeMap<PathBuf, BTreeSet<String>>,
    ) {
        self.plan_slugs
            .retain(|slug| !self.inherited.contains(slug));
        let mut located = BTreeSet::new();
        for path in recorded.iter().chain(
            self.plan_file_paths
                .iter()
                .filter(|path| plan_stem(path).is_some_and(|name| self.plan_slugs.contains(name))),
        ) {
            if path.is_absolute()
                && let Some(stem) = plan_stem(path)
                && !self.inherited.contains(stem)
                && let Some(parent) = path.parent()
            {
                located.insert(stem.to_owned());
                folders
                    .entry(parent.to_owned())
                    .or_default()
                    .insert(stem.to_owned());
            }
        }
        // Claude can write a plan without ever exiting plan mode.
        for slug in self.plan_slugs.difference(&located) {
            folders
                .entry(home.join("plans"))
                .or_default()
                .insert(slug.clone());
        }
    }

    // Keeps a path a row reported where it is absolute; its stem names no plan, since a row's
    // file reference can name any file of the person's.
    fn add_reported(&mut self, plan_file_path: Option<&str>) {
        if let Some(path) = plan_file_path.map(Path::new)
            && path.is_absolute()
        {
            self.plan_file_paths.insert(path.to_path_buf());
        }
    }
}

fn plan_stem(path: &Path) -> Option<&str> {
    if path
        .components()
        .any(|item| matches!(item, std::path::Component::ParentDir))
    {
        return None;
    }
    path.file_name()?
        .to_str()?
        .strip_suffix(".md")
        .filter(|name| !name.is_empty())
}

lenient_object!(
    PlanEntry,
    PlanAttachment,
    PlanMessage,
    PlanBlock,
    PlanToolInput,
    PlanToolResult
);
