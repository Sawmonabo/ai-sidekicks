//! GitHub's repository methods, pull request restrictions and account-specific auto-merge.

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, MergeAction, MergeMethod, MergeOptions, ReviewContext,
};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::super::merge::Confirmation;
use super::{GitHosting, HostingError, Id, PullRequest, SUMMARY, graph, project};

pub(super) const FIELDS: &str = "
    mergeStateStatus canBeRebased isMergeQueueEnabled viewerCanEnableAutoMerge viewerCanDisableAutoMerge
    autoMergeRequest { mergeMethod }
    repository { viewerPermission mergeCommitAllowed rebaseMergeAllowed squashMergeAllowed }
    baseRef { branchProtectionRule { requiresLinearHistory } }
";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Permissions {
    repository: Repository,
    merge_state_status: String,
    can_be_rebased: bool,
    is_merge_queue_enabled: bool,
    viewer_can_enable_auto_merge: bool,
    viewer_can_disable_auto_merge: bool,
    auto_merge_request: Option<AutoMerge>,
    base_ref: Option<BaseRef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    viewer_permission: Option<String>,
    merge_commit_allowed: bool,
    rebase_merge_allowed: bool,
    squash_merge_allowed: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BaseRef {
    branch_protection_rule: Option<Protection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Protection {
    requires_linear_history: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AutoMerge {
    merge_method: String,
}

impl Permissions {
    pub(super) fn options(&self, request: &PullRequest) -> MergeOptions {
        if request.state != "OPEN" {
            return MergeOptions::default();
        }
        let mut options = MergeOptions {
            auto_merge: self.auto_merge_request.is_some(),
            auto_method: self.auto_merge_request.as_ref().and_then(|pending| {
                match pending.merge_method.as_str() {
                    "MERGE" => Some(MergeMethod::Merge),
                    "REBASE" => Some(MergeMethod::Rebase),
                    "SQUASH" => Some(MergeMethod::Squash),
                    _ => None,
                }
            }),
            can_cancel: self.auto_merge_request.is_some() && self.viewer_can_disable_auto_merge,
            ..MergeOptions::default()
        };
        let repo = &self.repository;
        let can_write = matches!(
            repo.viewer_permission.as_deref(),
            Some("ADMIN" | "MAINTAIN" | "WRITE")
        );
        let mut block = |message: &str| {
            options
                .blockers
                .push(NonEmptyText::new(message.to_owned()).expect("a blocker"));
        };
        if !can_write {
            block("Write access required");
        }
        if request.is_draft {
            block("Mark the pull request ready for review");
        }
        if self.is_merge_queue_enabled {
            block("Use the merge queue on GitHub");
        }
        if request.mergeable == "CONFLICTING" || self.merge_state_status == "DIRTY" {
            block("Resolve conflicts");
        }
        if request.is_draft
            || self.is_merge_queue_enabled
            || !can_write
            || options.auto_merge
            || request.mergeable == "CONFLICTING"
        {
            return options;
        }
        match request.review_decision.as_deref() {
            Some("CHANGES_REQUESTED") => block("Address requested changes"),
            Some("REVIEW_REQUIRED") => block("Approval required"),
            _ => {}
        }
        match self.merge_state_status.as_str() {
            "BEHIND" => block("Update the branch"),
            "BLOCKED" => block("Check branch requirements on GitHub"),
            "CLEAN" | "HAS_HOOKS" | "UNSTABLE" if request.mergeable == "MERGEABLE" => {}
            _ => block("Checking merge requirements"),
        }
        let linear = self
            .base_ref
            .as_ref()
            .and_then(|base| base.branch_protection_rule.as_ref())
            .is_some_and(|rule| rule.requires_linear_history);
        let mut methods = Vec::new();
        if repo.merge_commit_allowed && !linear {
            methods.push(MergeMethod::Merge);
        }
        if repo.squash_merge_allowed {
            methods.push(MergeMethod::Squash);
        }
        if repo.rebase_merge_allowed && self.can_be_rebased {
            methods.push(MergeMethod::Rebase);
        }
        if self.viewer_can_enable_auto_merge {
            options.auto_methods.clone_from(&methods);
        }
        if options.blockers.is_empty() {
            options.methods = methods;
        }
        options
    }
}

/// Refuse a stale confirmation before the write. Keep a write failure for reconciliation.
pub(in super::super) async fn apply(
    host: &GitHosting<'_>,
    confirmation: &Confirmation<'_>,
) -> Result<ChangeRequestDetail, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        viewer: Id,
        repository: Project,
    }
    #[derive(Deserialize)]
    struct Project {
        pull: Current,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Current {
        #[serde(flatten)]
        request: PullRequest,
        #[serde(flatten)]
        permissions: Permissions,
        head_ref_oid: GitObjectId,
        base_ref_oid: GitObjectId,
        base_ref_name: NonEmptyText,
    }
    let (owner, name) = project(host)?;
    let number = confirmation.request.number;
    let query = format!(
        "query($owner:String!, $name:String!, $number:Int!) {{
        viewer {{ id }}
        repository(owner:$owner, name:$name) {{ pull:pullRequest(number:$number) {{
            {SUMMARY}
            {FIELDS}
            headRefOid baseRefOid baseRefName
        }} }}
    }}"
    );
    let data: Data = graph(
        host,
        &query,
        json!({"owner":owner,"name":name,"number":number}),
    )
    .await?;
    let current = data.repository.pull;
    host.canonical_url(number, &current.request.url)?;
    let options = current.permissions.options(&current.request);
    let context = ReviewContext {
        request_id: current.request.id,
        viewer_id: data.viewer.id,
        base_branch: current.base_ref_name,
        base_commit_id: Some(current.base_ref_oid),
    };
    confirmation.check(&current.head_ref_oid, &context, &options)?;
    let mut input = json!({"pullRequestId": context.request_id});
    if let MergeAction::Merge { method } | MergeAction::EnableAutoMerge { method } =
        confirmation.action
    {
        let method = match method {
            MergeMethod::Merge => "MERGE",
            MergeMethod::Rebase => "REBASE",
            MergeMethod::Squash => "SQUASH",
            MergeMethod::FastForward => return Err(HostingError::Refused),
        };
        input["mergeMethod"] = json!(method);
        input["expectedHeadOid"] = json!(confirmation.head);
    }
    let (operation, arguments) = match confirmation.action {
        MergeAction::Merge { .. } => ("mergePullRequest", "MergePullRequestInput"),
        MergeAction::EnableAutoMerge { .. } => (
            "enablePullRequestAutoMerge",
            "EnablePullRequestAutoMergeInput",
        ),
        MergeAction::CancelAutoMerge { .. } => (
            "disablePullRequestAutoMerge",
            "DisablePullRequestAutoMergeInput",
        ),
    };
    let query = format!(
        "mutation($input:{arguments}!) {{
        {operation}(input:$input) {{ pullRequest {{ id }} }}
    }}"
    );
    let submitted = graph::<serde::de::IgnoredAny>(host, &query, json!({"input": input}))
        .await
        .map(|_| ());
    confirmation.reconcile(host, submitted).await
}
