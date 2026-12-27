//! The hosting tool owns the identity used for both reads and writes. Only its structured
//! replies supply a request number or address.

use serde::Deserialize;
use sidekicks_contracts::git::hosting::{
    ChangeRequestMergeability, ChangeRequestReviewDecision, ChangeRequestState,
    ChangeRequestSummary, GitHostKind, LabelCandidate, ReviewerCandidate,
};
use sidekicks_contracts::git::local::ChangeRequestFormValues;
use sidekicks_contracts::git::shared::{ChangeRequestNumber, GitRefName, HostingAddress};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::{
    GitHosting, HostingError, Output, account_status, github, invoke, request_order, run, tool_name,
};
use crate::git::diff::DiffError;
use crate::git::diff::branch::merge_base;
use crate::git::diff::catalog::{FileStream, stream_patches};
use crate::git::worktree::reads::{UpstreamDistanceRead, read_ref_heads};

#[derive(Deserialize)]
/// The stable number and address resolved after a successful create.
pub(crate) struct Created {
    #[serde(alias = "iid")]
    /// The host-local number.
    pub(crate) number: ChangeRequestNumber,
    #[serde(alias = "web_url")]
    /// The request page.
    pub(crate) url: HostingAddress,
}

#[derive(Deserialize)]
struct MergeRequest {
    iid: ChangeRequestNumber,
    source_project_id: Option<u64>,
    target_project_id: u64,
    web_url: HostingAddress,
    state: String,
    draft: bool,
    detailed_merge_status: Option<String>,
}

/// Conditional list validator, scoped to one subscriber group's remote and branch.
#[derive(Default)]
pub struct SummaryCache {
    endpoint: String,
    tag: Option<String>,
}

/// A reviewer candidate before the search query is applied.
#[derive(Deserialize)]
pub(super) struct Reviewer {
    #[serde(alias = "username")]
    pub(super) login: NonEmptyText,
    pub(super) name: Option<String>,
}

#[derive(Deserialize)]
struct Label {
    name: NonEmptyText,
    description: Option<String>,
}

impl GitHosting<'_> {
    async fn read(&self, args: &[&str]) -> Result<Vec<u8>, HostingError> {
        run(self.git, self.kind, self.place, Some(self.root), args).await
    }

    async fn require_account(&self) -> Result<(), HostingError> {
        match account_status(self.git, self.kind, self.place, self.address().0).await {
            Err(HostingError::Refused) => Err(HostingError::NotAvailable),
            result => result,
        }
    }

    /// Lists a branch's requests with the newest open one first.
    pub async fn summaries(&self, branch: &str) -> Result<Vec<ChangeRequestSummary>, HostingError> {
        if self.kind == GitHostKind::Github {
            self.require_account().await?;
            let mut rows = github::summaries(self, branch).await?;
            rows.sort_by_key(|row| request_order(row.state, row.number));
            return Ok(rows);
        }
        self.refresh(branch, &mut SummaryCache::default())
            .await?
            .ok_or(HostingError::Refused)
    }

    /// Returns no list on an unchanged conditional read. Callers retain the last list.
    pub async fn refresh(
        &self,
        branch: &str,
        cache: &mut SummaryCache,
    ) -> Result<Option<Vec<ChangeRequestSummary>>, HostingError> {
        let (host, project) = self.address();
        let path = {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            query.append_pair("state", "all");
            let suffix = match self.kind {
                GitHostKind::Github => {
                    let (owner, _) = project.split_once('/').ok_or(HostingError::NotAvailable)?;
                    query.append_pair("head", &format!("{owner}:{branch}"));
                    "pulls"
                }
                GitHostKind::Gitlab => {
                    query
                        .append_pair("source_branch", branch)
                        .append_pair("scope", "all");
                    "merge_requests"
                }
            };
            self.project_path(&format!("{suffix}?{}", query.finish()))
        };
        let endpoint = format!("{host}/{path}");
        let tag = if cache.endpoint == endpoint {
            cache.tag.as_deref()
        } else {
            self.require_account().await?;
            None
        };
        let (mut summaries, tag) = match self.kind {
            GitHostKind::Github => {
                // The REST list supplies the validator. Only GraphQL returns review decisions.
                let Some((rows, tag)) = self.pages::<serde::de::IgnoredAny>(&path, tag).await?
                else {
                    return Ok(None);
                };
                let rows = if rows.is_empty() {
                    Vec::new()
                } else {
                    github::summaries(self, branch).await?
                };
                (rows, tag)
            }
            GitHostKind::Gitlab => {
                let Some((rows, tag)) = self.pages::<MergeRequest>(&path, tag).await? else {
                    return Ok(None);
                };
                let requests = rows
                    .into_iter()
                    .filter(|row| row.source_project_id == Some(row.target_project_id))
                    .map(MergeRequest::summary)
                    .collect::<Result<_, _>>()?;
                (requests, tag)
            }
        };
        summaries.sort_by_key(|row| request_order(row.state, row.number));
        cache.endpoint = endpoint;
        // Mergeability settles asynchronously and need not change a list validator.
        cache.tag = if summaries
            .iter()
            .any(|row| row.state == ChangeRequestState::Open && row.mergeable.is_none())
        {
            None
        } else {
            tag
        };
        Ok(Some(summaries))
    }

    fn gitlab_url(&self) -> String {
        format!("https://{}", self.repository)
    }

    /// Suggested reviewers filtered by the typed login or display name.
    pub async fn reviewers(&self, query: &str) -> Result<Vec<ReviewerCandidate>, HostingError> {
        let rows: Vec<Reviewer> = match self.kind {
            GitHostKind::Github => github::reviewers(self).await?,
            GitHostKind::Gitlab => self.api_pages(&self.project_path("members/all")).await?,
        };
        let query = query.to_lowercase();
        Ok(rows
            .into_iter()
            .filter(|row| {
                row.login.as_str().to_lowercase().contains(&query)
                    || row
                        .name
                        .as_ref()
                        .is_some_and(|name| name.to_lowercase().contains(&query))
            })
            .map(|row| ReviewerCandidate {
                login: row.login,
                name: row.name.and_then(NonEmptyText::new),
            })
            .collect())
    }

    /// Labels available on this repository.
    pub async fn labels(&self) -> Result<Vec<LabelCandidate>, HostingError> {
        let labels: Vec<Label> = self.api_pages(&self.project_path("labels")).await?;
        Ok(labels
            .into_iter()
            .map(|row| LabelCandidate {
                name: row.name,
                description: row.description.and_then(NonEmptyText::new),
            })
            .collect())
    }

    /// Stream the commits this request would publish, even on a clean checkout. Resolve an
    /// exact ref in the same order as the ship facts, without a fetch or a host request.
    pub async fn proposed_changes(
        &self,
        base: &GitRefName,
        head: &GitObjectId,
    ) -> Result<FileStream, DiffError> {
        let tracking = format!("refs/remotes/{}/{}", self.remote, base.as_str());
        let local = format!("refs/heads/{}", base.as_str());
        let refs = read_ref_heads(
            self.git,
            self.place,
            self.root,
            &[&tracking, &local],
            UpstreamDistanceRead::Skipped,
        )
        .await?;
        let target = refs
            .get(&tracking)
            .or_else(|| refs.get(&local))
            .ok_or(DiffError::Incomplete)?;
        let fork = merge_base(
            self.git,
            self.place,
            self.root,
            &target.commit,
            head.as_str(),
        )
        .await?;
        stream_patches(
            self.git,
            self.place,
            self.root,
            fork.as_str(),
            head.as_str(),
        )
        .await
    }

    /// Name of the hosted action shown when its command fails.
    pub(crate) fn create_action(&self) -> &'static str {
        match self.kind {
            GitHostKind::Github => "Open pull request",
            GitHostKind::Gitlab => "Open merge request",
        }
    }

    /// Builds the exact arguments for both preview and execution.
    pub(crate) fn create_command(&self, head: &str, form: &ChangeRequestFormValues) -> Vec<String> {
        let mut args = match self.kind {
            GitHostKind::Github => vec![
                "pr",
                "create",
                "--repo",
                &self.repository,
                "--head",
                head,
                "--base",
                form.base.as_str(),
                "--body",
                &form.description,
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
            GitHostKind::Gitlab => vec![
                "mr".into(),
                "create".into(),
                "--repo".into(),
                self.gitlab_url(),
                "--source-branch".into(),
                head.into(),
                "--target-branch".into(),
                form.base.as_str().into(),
                "--description".into(),
                form.description.clone(),
                "--yes".into(),
            ],
        };
        args.insert(0, tool_name(self.kind).into());
        args.extend(["--title".into(), form.title.as_str().into()]);
        if form.draft {
            args.push("--draft".into());
        }
        for (flag, values) in [("--reviewer", &form.reviewers), ("--label", &form.labels)] {
            for item in values {
                args.extend([flag.into(), item.as_str().into()]);
            }
        }
        args
    }

    /// Runs the previewed create command and reports the hosting tool’s output.
    pub(crate) async fn create(&self, args: &[&str]) -> Result<String, String> {
        let output = invoke(self.git, self.kind, self.place, Some(self.root), args)
            .await
            .map_err(|error| error.to_string())?;
        match output {
            Output::Success(output) => Ok(output),
            Output::Refused { detail, .. } => Err(detail),
            Output::Log { .. } => Err(HostingError::Refused.to_string()),
            Output::Missing => Err(HostingError::NotAvailable.to_string()),
        }
    }

    /// Resolves the new request through the hosting tool’s structured report.
    pub(crate) async fn created(&self, head: &str, output: &str) -> Result<Created, HostingError> {
        let bytes = match self.kind {
            GitHostKind::Github => {
                self.read(&[
                    "pr",
                    "view",
                    output.trim(),
                    "--repo",
                    &self.repository,
                    "--json",
                    "number,url",
                ])
                .await?
            }
            GitHostKind::Gitlab => {
                self.read(&[
                    "mr",
                    "view",
                    head,
                    "--repo",
                    &self.gitlab_url(),
                    "--output",
                    "json",
                ])
                .await?
            }
        };
        Ok(serde_json::from_slice(&bytes)?)
    }
}

impl MergeRequest {
    fn summary(self) -> Result<ChangeRequestSummary, HostingError> {
        let status = self.detailed_merge_status.as_deref();
        Ok(ChangeRequestSummary {
            number: self.iid,
            url: Some(self.web_url),
            state: match self.state.as_str() {
                "opened" => ChangeRequestState::Open,
                "merged" => ChangeRequestState::Merged,
                "closed" | "locked" => ChangeRequestState::Closed,
                _ => return Err(HostingError::Refused),
            },
            is_draft: self.draft,
            mergeable: match status {
                Some("mergeable") => Some(ChangeRequestMergeability::Mergeable),
                Some("conflict") => Some(ChangeRequestMergeability::Conflicting),
                _ => None,
            },
            review_decision: match status {
                Some("requested_changes") => Some(ChangeRequestReviewDecision::ChangesRequested),
                Some("not_approved") => Some(ChangeRequestReviewDecision::ReviewRequired),
                _ => None,
            },
        })
    }
}
