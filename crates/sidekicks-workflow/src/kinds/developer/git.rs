//! Approval shows one quoted command. Git receives each value as a separate argument.

use serde_json::json;
use sidekicks_workspace::git::process::in_folder;

use super::{
    BoxFuture, GitRunner, NodeExecutor, NodeKind, Parameters, StepContext, StepFailure,
    StepOutcome, WorkflowItem, WorkflowNodeSideEffects, failed, repository_kind,
    repository_parameter, required_text, text,
};
use crate::engine::ports::{ApprovedGitWrite, StepCommand};
use crate::kinds::items::data_item;
use crate::runs::step_action::StepAction;

struct Git(GitRunner);

/// Creates branches and tags at HEAD, commits the index or pushes to the configured upstream.
pub(crate) fn kind(git: GitRunner) -> NodeKind {
    repository_kind(
        "developer.git",
        "Branch, commit, push or tag in a repo.",
        "git-branch",
        json!([
            {"id": "operation","label":"Operation","type":"select","default":"commit",
                "options":[
                    {"value":"branch","label":"Branch"}, {"value":"commit","label":"Commit"},
                    {"value":"push","label":"Push"}, {"value":"tag","label":"Tag"}
                ]},
            repository_parameter(),
            {"id":"name","label":"Name","type":"string","required":true,
                "showWhen":{"operation":["branch","tag"]}},
            {"id":"message","label":"Message","type":"text",
                "showWhen":{"operation":["commit","tag"]},
                "help":"Required for a commit. Leave empty for a lightweight tag."}
        ]),
        WorkflowNodeSideEffects::External,
        Git(git),
    )
}

fn arguments<'a>(params: &'a Parameters, operation: &'a str) -> Result<Vec<&'a str>, StepFailure> {
    match operation {
        "branch" => Ok(vec!["branch", "--", required_text(params, "name", "")?]),
        "commit" => Ok(vec!["commit", "-m", required_text(params, "message", "")?]),
        "tag" => {
            let name = required_text(params, "name", "")?;
            let message = text(params, "message", "")?;
            if message.is_empty() {
                Ok(vec!["tag", "--", name])
            } else {
                Ok(vec!["tag", "-m", message, "--", name])
            }
        }
        "push" => Ok(vec!["push"]),
        _ => Err(failed(format!("Unknown Git operation {operation}."))),
    }
}

impl NodeExecutor for Git {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        _inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let params = context.item_params(0).await.map_err(failed)?;
            let folder = context
                .working_folder
                .join(required_text(&params, "path", ".")?);
            let operation = text(&params, "operation", "commit")?;
            let write_args = arguments(&params, operation)?;
            let path = folder
                .to_str()
                .ok_or_else(|| failed("Git needs a text path."))?;
            let line = shlex::try_join(
                ["git", "-C", path]
                    .into_iter()
                    .chain(write_args.iter().copied()),
            )
            .map_err(|_| failed("A Git argument cannot contain a null byte."))?;
            let arguments = in_folder(&folder, &write_args);
            context
                .approve(StepAction::Command {
                    shown_line: context.redaction.scrub(&line).into_owned(),
                    line,
                })
                .await?;
            let result = context
                .launch_process(
                    StepCommand::Git(ApprovedGitWrite {
                        git: self.0.clone(),
                        arguments,
                    }),
                    None,
                    Vec::new(),
                    None,
                )
                .await?;
            let mut output = crate::kinds::shell::process_output(context, &result);
            output["operation"] = json!(operation);
            output["path"] = json!(folder);
            Ok(StepOutcome::Outputs(vec![vec![data_item(output)]]))
        })
    }
}
