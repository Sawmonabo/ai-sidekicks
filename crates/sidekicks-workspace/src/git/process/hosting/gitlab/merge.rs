//! GitLab sets the merge strategy on the project and exposes squash and auto-merge separately
//! on each request. Only the host can decide when a pending merge may proceed.

use semver::Version;
use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, MergeAction, MergeMethod, MergeOptions,
};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::super::api::graph;
use super::super::merge::Confirmation;
use super::{GitHosting, HostingError, MergeRequest, User, read, version};

#[derive(Deserialize)]
struct Project {
    merge_method: Option<String>,
    permissions: Option<Permissions>,
}

#[derive(Deserialize)]
struct Permissions {
    project_access: Option<Access>,
    group_access: Option<Access>,
}

#[derive(Deserialize)]
struct Access {
    access_level: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    current_user: Account,
    project: Repository,
}

#[derive(Deserialize)]
struct Account {
    username: NonEmptyText,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    merge_request: Policy,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent GitLab merge policy fields"
)]
struct Policy {
    source_project: Option<Source>,
    target_branch: NonEmptyText,
    diff_head_sha: Option<GitObjectId>,
    user_permissions: Grant,
    auto_merge_enabled: bool,
    available_auto_merge_strategies: Option<Vec<String>>,
    squash_on_merge: bool,
    squash_read_only: bool,
    merge_ongoing: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    full_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Grant {
    can_merge: bool,
}

pub(super) async fn options(
    host: &GitHosting<'_>,
    request: &MergeRequest,
    viewer: &User,
) -> Result<(Option<NonEmptyText>, MergeOptions), HostingError> {
    let query = "query($path:ID!, $iid:String!) {
        currentUser { username }
        project(fullPath:$path) { mergeRequest(iid:$iid) {
            sourceProject { fullPath } targetBranch diffHeadSha userPermissions { canMerge }
            autoMergeEnabled availableAutoMergeStrategies squashOnMerge squashReadOnly mergeOngoing
        } }
    }";
    let variables = json!({"path":host.address().1, "iid":request.iid.get().to_string()});
    let path = format!("projects/{}", request.target_project_id);
    let (project, data) = tokio::try_join!(
        host.api::<Project>("GET", &path, None),
        graph::<Data>(host, query, variables),
    )?;
    if data.current_user.username != viewer.username {
        return Err(HostingError::Host(
            "Account changed · Reload the request".into(),
        ));
    }
    let policy = data.project.merge_request;
    let source = policy
        .source_project
        .as_ref()
        .and_then(|project| host.head_repository(&project.full_path));
    if request.state == "locked" {
        let mut pending = MergeOptions::default();
        pending
            .blockers
            .extend(NonEmptyText::new("Merge in progress".into()));
        return Ok((source, pending));
    }
    if request.state != "opened" {
        return Ok((source, MergeOptions::default()));
    }
    if policy.target_branch != request.target_branch
        || policy.diff_head_sha.as_ref() != Some(&request.sha)
        || request
            .diff_refs
            .as_ref()
            .is_none_or(|refs| refs.head_sha != request.sha)
    {
        let mut options = MergeOptions {
            auto_merge: policy.auto_merge_enabled,
            ..MergeOptions::default()
        };
        options
            .blockers
            .extend(NonEmptyText::new("Waiting for the latest diff".into()));
        return Ok((source, options));
    }
    Ok((source, policy.options(&project, request, viewer)))
}

impl Policy {
    fn options(&self, project: &Project, request: &MergeRequest, viewer: &User) -> MergeOptions {
        let method = match project.merge_method.as_deref() {
            Some("ff") => Some(MergeMethod::FastForward),
            Some("merge" | "rebase_merge") => Some(MergeMethod::Merge),
            _ => None,
        };
        let mut options = MergeOptions::default();
        if self.auto_merge_enabled {
            let developer = project.permissions.as_ref().is_some_and(|permissions| {
                [&permissions.project_access, &permissions.group_access]
                    .into_iter()
                    .flatten()
                    .any(|access| access.access_level >= 30)
            });
            options.auto_merge = true;
            options.auto_method = if self.squash_on_merge {
                Some(MergeMethod::Squash)
            } else {
                method
            };
            options.can_cancel =
                viewer.id == request.author.id || self.user_permissions.can_merge || developer;
            return options;
        }
        let status = request.status.detailed_merge_status.as_deref();
        let blocked = if self.merge_ongoing {
            Some("Merge in progress")
        } else if request.status.has_conflicts == Some(true) || status == Some("conflict") {
            Some("Resolve conflicts")
        } else if request.status.draft {
            Some("Mark the merge request ready")
        } else if !self.user_permissions.can_merge {
            Some("Merge permission required")
        } else if method.is_none() {
            Some("Check the project’s merge method on GitLab")
        } else {
            None
        };
        if let Some(reason) = blocked {
            options.blockers.extend(NonEmptyText::new(reason.into()));
            return options;
        }
        let mut methods = Vec::new();
        if self.squash_on_merge || !self.squash_read_only {
            methods.push(MergeMethod::Squash);
        }
        if !self.squash_on_merge || !self.squash_read_only {
            methods.extend(method);
        }
        if self
            .available_auto_merge_strategies
            .as_ref()
            .is_some_and(|items| !items.is_empty())
        {
            options.auto_methods.clone_from(&methods);
        }
        if status == Some("mergeable") {
            options.methods = methods;
        } else {
            let reason = match status {
                Some("not_approved") => "Approval required",
                Some("requested_changes") => "Address requested changes",
                Some("ci_still_running") => "Pipeline still running",
                Some("ci_must_pass" | "security_policy_pipeline_check") => "Pipeline must pass",
                Some("discussions_not_resolved") => "Resolve open discussions",
                Some("status_checks_must_pass") => "Status checks must pass",
                Some("need_rebase") => "Rebase the branch",
                Some("merge_request_blocked") => "Waiting for another merge request",
                Some("checking" | "unchecked" | "preparing" | "approvals_syncing") => {
                    "Checking merge requirements"
                }
                _ => "Check merge requirements on GitLab",
            };
            options.blockers.extend(NonEmptyText::new(reason.into()));
        }
        options
    }
}

pub(in super::super) async fn apply(
    host: &GitHosting<'_>,
    confirmation: &Confirmation<'_>,
) -> Result<ChangeRequestDetail, HostingError> {
    let number = confirmation.request.number;
    let release = version(host).await?;
    let (request, viewer) =
        tokio::try_join!(read(host, number), host.api::<User>("GET", "user", None),)?;
    let (_, policy) = options(host, &request, &viewer).await?;
    confirmation.check(&request.sha, &request.context(viewer.id), &policy)?;
    // Use the resolved project ID for the write, even if its path changes hands.
    let path = format!(
        "projects/{}/merge_requests/{}",
        request.target_project_id,
        number.get()
    );
    let submitted = match confirmation.action {
        MergeAction::Merge { method } | MergeAction::EnableAutoMerge { method } => {
            let auto = matches!(confirmation.action, MergeAction::EnableAutoMerge { .. });
            if auto && release < Version::new(17, 11, 0) {
                return Err(HostingError::Host(
                    "Auto-merge requires GitLab 17.11 or later".into(),
                ));
            }
            let input = json!({
                "sha": confirmation.head,
                "auto_merge": auto,
                "squash": method == MergeMethod::Squash,
                "should_remove_source_branch": false,
            });
            host.api_empty("PUT", &format!("{path}/merge"), Some(&input))
                .await
        }
        MergeAction::CancelAutoMerge { .. } => {
            let cancel = if release >= Version::new(19, 5, 0) {
                "cancel_auto_merge"
            } else {
                "cancel_merge_when_pipeline_succeeds"
            };
            host.api_empty("POST", &format!("{path}/{cancel}"), None)
                .await
        }
    };
    confirmation.reconcile(host, submitted).await
}
