//! The same whole patches as Review, with arbitrary Git revisions as endpoints.

use serde_json::{Value, json};
use sidekicks_workspace::git::diff::{DiffError, read_patches};
use sidekicks_workspace::git::process::GitError;

use super::{
    BoxFuture, GitRunner, NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome,
    WorkflowItem, WorkflowNodeSideEffects, failed, repository_kind, repository_parameter,
    required_text,
};
use crate::engine::ports::artifacts::{ArtifactSource, StepArtifact};
use crate::kinds::items::{attach, check_running, data_item, publish};

struct RepoDiff(GitRunner);

/// Reads the selected revision against a base, emitting a whole patch per changed file.
pub(super) fn kind(git: GitRunner) -> NodeKind {
    repository_kind(
        "developer.repoDiff",
        "The patch between two refs, one item per file.",
        "diff",
        json!([
            repository_parameter(),
            {"id":"ref","label":"Ref","type":"string","required":true},
            {"id":"against","label":"Against","type":"string","default":"main"}
        ]),
        WorkflowNodeSideEffects::None,
        RepoDiff(git),
    )
}

impl NodeExecutor for RepoDiff {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        _inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let params = context.item_params(0).await.map_err(failed)?;
            let folder = crate::wsl::join(context, required_text(&params, "path", ".")?);
            let from = required_text(&params, "against", "main")?;
            let to = required_text(&params, "ref", "")?;
            let files = tokio::select! {
                biased;
                ()=context.cancel.cancelled()=>return Err(failed("The comparison was canceled.")),
                result=read_patches(&self.0,context.place.as_ref(),&folder,from,to)=>result.map_err(|error|{
                    if let DiffError::Git(GitError::Exited{stderr,..})=&error {
                        for line in stderr.lines() { context.write_log(line); }
                    }
                    failed(error)
                })?,
            };
            let mut items = Vec::with_capacity(files.len());
            for file in files {
                check_running(context)?;
                let mut item = data_item(json!({"path": file.path, "binary":file.binary}));
                if let Some(old_path) = file.old_path {
                    item.json.0["oldPath"] = Value::String(old_path);
                }
                let bytes = context
                    .cancel
                    .run_until_cancelled(file.patch.bytes())
                    .await
                    .ok_or_else(|| failed("The comparison was canceled."))?
                    .map_err(failed)?;
                match String::from_utf8(bytes) {
                    Ok(patch) => item.json.0["patch"] = Value::String(patch),
                    Err(error) => {
                        let mut scrubber = context.redaction.stream();
                        let mut bytes = scrubber.push(error.as_bytes());
                        bytes.extend(scrubber.finish());
                        let artifact = StepArtifact {
                            name: "change.patch".to_owned(),
                            media_type: "text/x-diff".to_owned(),
                            saved: false,
                            source: ArtifactSource::Bytes(bytes),
                        };
                        attach(
                            &mut item,
                            "patch".to_owned(),
                            publish(context, artifact).await?,
                        );
                    }
                }
                items.push(item);
            }
            Ok(StepOutcome::Outputs(vec![items]))
        })
    }
}
