//! What a conversation file says of its plans, read for a purge: every name Claude Code gave the
//! conversation's plan files, the `slug` of its rows, and every plan path it reported, on a plan
//! mode attachment, on the `ExitPlanMode` call and on that call's result.

use std::collections::{BTreeSet, HashSet};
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

/// The plan names and plan paths of a session's conversations, gathered across their files.
#[derive(Default)]
pub(crate) struct ClaudeConversationPlans {
    /// Every non-empty `slug`, and the stem of every plan path the daemon recorded, each naming a
    /// conversation's plan files.
    pub(crate) plan_slugs: BTreeSet<String>,
    /// Every absolute plan path reported; a path that is not absolute, or a claude.ai address a
    /// session with no disk reports, is left out.
    pub(crate) plan_file_paths: BTreeSet<PathBuf>,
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
    /// Copied plan references and the same paths in the session's event history
    /// belong to the original, even if a resumed fork reports them again.
    pub(crate) fn exclude_inherited(&mut self) {
        self.plan_slugs
            .retain(|slug| !self.inherited.contains(slug));
        self.plan_file_paths.retain(|path| {
            path.file_stem()
                .and_then(OsStr::to_str)
                .is_some_and(|stem| !self.inherited.contains(stem))
        });
    }

    /// Keeps `plan_file_path`, a plan path the daemon recorded from Claude Code's own report, where
    /// it is absolute, with its file stem as one of the conversation's plan names, so the plan and
    /// its helpers' plans go though no file gave that name.
    pub(crate) fn add_recorded_plan_file_path(&mut self, plan_file_path: &Path) {
        if !plan_file_path.is_absolute() {
            return;
        }
        if let Some(plan_slug) = plan_file_path.file_stem().and_then(OsStr::to_str) {
            self.plan_slugs.insert(plan_slug.to_owned());
        }
        self.plan_file_paths.insert(plan_file_path.to_path_buf());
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

lenient_object!(
    PlanEntry,
    PlanAttachment,
    PlanMessage,
    PlanBlock,
    PlanToolInput,
    PlanToolResult
);
