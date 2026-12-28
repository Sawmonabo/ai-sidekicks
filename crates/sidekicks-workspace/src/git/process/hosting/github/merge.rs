//! GitHub's repository methods, pull request restrictions and account-specific auto-merge.

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, MergeAction, MergeBlocker, MergeMethod, MergeOptions, ReviewContext,
};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::super::merge::Confirmation;
use super::{GitHosting, HostingError, Id, PullRequest, SUMMARY, graph, project};

pub(super) const FIELDS: &str = "
    mergeStateStatus canBeRebased isMergeQueueEnabled
    viewerCanEnableAutoMerge viewerCanDisableAutoMerge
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
    #[serde(flatten)]
    auto_merge: AutoMergePermissions,
    auto_merge_request: Option<AutoMerge>,
    base_ref: Option<BaseRef>,
}

#[derive(Deserialize)]
struct AutoMergePermissions {
    #[serde(rename = "viewerCanEnableAutoMerge")]
    can_enable: bool,
    #[serde(rename = "viewerCanDisableAutoMerge")]
    can_disable: bool,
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
            can_cancel: self.auto_merge_request.is_some() && self.auto_merge.can_disable,
            ..MergeOptions::default()
        };
        let repo = &self.repository;
        let can_write = matches!(
            repo.viewer_permission.as_deref(),
            Some("ADMIN" | "MAINTAIN" | "WRITE")
        );
        if !can_write {
            options.blockers.push(MergeBlocker::Access);
        }
        if request.is_draft || self.merge_state_status == "DRAFT" {
            options.blockers.push(MergeBlocker::Draft);
        }
        if self.is_merge_queue_enabled {
            options.blockers.push(MergeBlocker::Queue);
        }
        if request.mergeable == "CONFLICTING" || self.merge_state_status == "DIRTY" {
            options.blockers.push(MergeBlocker::Conflicts);
        }
        // GitHub can offer auto-merge while reviews and branch requirements are pending.
        let can_start = !options.auto_merge && options.blockers.is_empty();
        match request.review_decision.as_deref() {
            Some("CHANGES_REQUESTED") => options.blockers.push(MergeBlocker::RequestedChanges),
            Some("REVIEW_REQUIRED") => options.blockers.push(MergeBlocker::Approval),
            _ => {}
        }
        match self.merge_state_status.as_str() {
            "BEHIND" => options.blockers.push(MergeBlocker::Behind),
            "BLOCKED" => options.blockers.push(MergeBlocker::BranchRules),
            "DIRTY" | "DRAFT" => {}
            "CLEAN" | "HAS_HOOKS" | "UNSTABLE"
                if matches!(request.mergeable.as_str(), "MERGEABLE" | "CONFLICTING") => {}
            _ => options.blockers.push(MergeBlocker::Evaluating),
        }
        if !can_start {
            return options;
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
        if self.auto_merge.can_enable {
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
