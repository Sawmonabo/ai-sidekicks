//! The hosting tool owns the identity used for both reads and writes. Only its structured
//! replies supply a request number or address.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use sidekicks_contracts::git::hosting::{
    ChangeRequestMergeability, ChangeRequestReviewDecision, ChangeRequestState,
    ChangeRequestSummary, GitHostKind, LabelCandidate, ReviewerCandidate,
};
use sidekicks_contracts::git::local::ChangeRequestFormValues;
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostingAddress};
use sidekicks_contracts::wire::text::NonEmptyText;

use super::{GitHosting, HostingError, Output, invoke, run, tool_name};

#[derive(Deserialize)]
pub(crate) struct Created {
    #[serde(alias = "iid")]
    pub(crate) number: ChangeRequestNumber,
    #[serde(alias = "web_url")]
    pub(crate) url: HostingAddress,
}

#[derive(Deserialize)]
struct Summary {
    #[serde(flatten)]
    request: Created,
    state: String,
    #[serde(alias = "isDraft")]
    draft: bool,
    #[serde(alias = "merge_status")]
    mergeable: Option<String>,
    #[serde(rename = "reviewDecision")]
    review: Option<String>,
}

#[derive(Deserialize)]
struct Reviewer {
    #[serde(alias = "username")]
    login: NonEmptyText,
    name: Option<String>,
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

    /// Lists a branch's requests with the newest open one first.
    pub async fn summaries(&self, branch: &str) -> Result<Vec<ChangeRequestSummary>, HostingError> {
        let host = self
            .repository
            .split_once('/')
            .ok_or(HostingError::NotAvailable)?
            .0;
        match run(
            self.git,
            self.kind,
            self.place,
            None,
            &["auth", "status", "--hostname", host],
        )
        .await
        {
            Err(HostingError::Refused) => return Err(HostingError::NotAvailable),
            result => {
                result?;
            }
        }
        let bytes = match self.kind {
            GitHostKind::Github => {
                self.read(&[
                    "pr",
                    "list",
                    "--repo",
                    &self.repository,
                    "--head",
                    branch,
                    "--state",
                    "all",
                    "--json",
                    "number,url,state,isDraft,mergeable,reviewDecision",
                ])
                .await?
            }
            GitHostKind::Gitlab => {
                self.read(&[
                    "mr",
                    "list",
                    "--repo",
                    &self.gitlab_url(),
                    "--source-branch",
                    branch,
                    "--all",
                    "--output",
                    "json",
                ])
                .await?
            }
        };
        let rows = serde_json::from_slice::<Vec<Summary>>(&bytes)?;
        let mut summaries = Vec::with_capacity(rows.len());
        for row in rows {
            summaries.push(ChangeRequestSummary {
                number: row.request.number,
                url: Some(row.request.url),
                state: match row.state.as_str() {
                    "OPEN" | "opened" => ChangeRequestState::Open,
                    "MERGED" | "merged" => ChangeRequestState::Merged,
                    "CLOSED" | "closed" => ChangeRequestState::Closed,
                    _ => return Err(HostingError::Refused),
                },
                is_draft: row.draft,
                mergeable: match row.mergeable.as_deref() {
                    Some("MERGEABLE" | "can_be_merged") => {
                        Some(ChangeRequestMergeability::Mergeable)
                    }
                    Some("CONFLICTING" | "cannot_be_merged") => {
                        Some(ChangeRequestMergeability::Conflicting)
                    }
                    _ => None,
                },
                review_decision: match row.review.as_deref() {
                    Some("APPROVED") => Some(ChangeRequestReviewDecision::Approved),
                    Some("CHANGES_REQUESTED") => {
                        Some(ChangeRequestReviewDecision::ChangesRequested)
                    }
                    Some("REVIEW_REQUIRED") => Some(ChangeRequestReviewDecision::ReviewRequired),
                    _ => None,
                },
            });
        }
        summaries.sort_by_key(|row| {
            (
                row.state != ChangeRequestState::Open,
                std::cmp::Reverse(row.number),
            )
        });
        Ok(summaries)
    }

    fn gitlab_url(&self) -> String {
        format!("https://{}", self.repository)
    }

    async fn candidates<T: DeserializeOwned>(
        &self,
        github: &str,
        gitlab: &str,
    ) -> Result<Vec<T>, HostingError> {
        let (host, project) = self
            .repository
            .split_once('/')
            .ok_or(HostingError::NotAvailable)?;
        let path = match self.kind {
            GitHostKind::Github => format!("repos/{project}/{github}"),
            GitHostKind::Gitlab => format!("projects/{}/{gitlab}", project.replace('/', "%2F")),
        };
        let bytes = self
            .read(&["api", "--hostname", host, "--paginate", &path])
            .await?;
        let mut items = Vec::new();
        for page in serde_json::Deserializer::from_slice(&bytes).into_iter::<Vec<T>>() {
            items.extend(page?);
        }
        Ok(items)
    }

    /// Suggested reviewers filtered by the typed login or display name.
    pub async fn reviewers(&self, query: &str) -> Result<Vec<ReviewerCandidate>, HostingError> {
        let rows: Vec<Reviewer> = self.candidates("collaborators", "members/all").await?;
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
        let labels: Vec<Label> = self.candidates("labels", "labels").await?;
        Ok(labels
            .into_iter()
            .map(|row| LabelCandidate {
                name: row.name,
                description: row.description.and_then(NonEmptyText::new),
            })
            .collect())
    }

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

    pub(crate) async fn create(&self, args: &[&str]) -> Result<String, String> {
        let output = invoke(self.git, self.kind, self.place, Some(self.root), args)
            .await
            .map_err(|error| error.to_string())?;
        match output {
            Output::Success(output) => Ok(output),
            Output::Refused(detail) => Err(detail),
            Output::Missing => Err(HostingError::NotAvailable.to_string()),
        }
    }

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
