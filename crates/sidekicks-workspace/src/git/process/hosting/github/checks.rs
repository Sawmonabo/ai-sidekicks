//! The rollup identifies which check a log belongs to. A GitHub Actions job id comes from
//! its details URL, since a check run's database id belongs to a different API.

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::git::hosting::{
    ChangeRequestCheck, ChangeRequestCheckStatus, GitCheckLogReadRequest, GitCheckLogReadResponse,
};
use sidekicks_contracts::git::shared::{HostHandle, HostingAddress};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;

use super::{Connection, GitHosting, HostingError, PAGE, graph, project};

const FIELDS: &str = "
    ... on CheckRun { id name conclusion detailsUrl url }
    ... on StatusContext { id name:context state targetUrl }
";

/// The request head’s combined check runs and commit statuses.
#[derive(Deserialize)]
pub(super) struct Rollup {
    id: HostHandle,
    contexts: Connection<Check>,
}

/// A check run or commit status. The run’s details can identify its job.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Check {
    id: HostHandle,
    name: NonEmptyText,
    conclusion: Option<String>,
    state: Option<String>,
    details_url: Option<HostingAddress>,
    target_url: Option<HostingAddress>,
    url: Option<HostingAddress>,
}

/// The selection shared by the review read and the on-demand log read.
pub(super) fn rollup() -> String {
    format!("id contexts(first:100) {{ nodes {{ {FIELDS} }} {PAGE} }}")
}

/// Reads the rest of the head’s check connection, if any.
pub(super) async fn read(
    host: &GitHosting<'_>,
    rollup: Option<Rollup>,
) -> Result<Vec<Check>, HostingError> {
    let Some(rollup) = rollup else {
        return Ok(Vec::new());
    };
    rollup
        .contexts
        .all(host, &rollup.id, "StatusCheckRollup", "contexts", FIELDS)
        .await
}

impl Check {
    /// Combines both kinds of check into one status row.
    pub(super) fn into_wire(self) -> ChangeRequestCheck {
        let status = match self.conclusion.or(self.state).as_deref() {
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => ChangeRequestCheckStatus::Success,
            Some(
                "ERROR" | "FAILURE" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED"
                | "STARTUP_FAILURE" | "STALE",
            ) => ChangeRequestCheckStatus::Failure,
            _ => ChangeRequestCheckStatus::Pending,
        };
        ChangeRequestCheck {
            check_id: self.id,
            name: self.name,
            status,
            run_url: self.details_url.or(self.target_url).or(self.url),
        }
    }
}

/// Reads the job log or the report the check provider gave the host.
pub(in super::super) async fn check_log(
    host: &GitHosting<'_>,
    request: &GitCheckLogReadRequest,
) -> Result<GitCheckLogReadResponse, HostingError> {
    #[derive(Deserialize)]
    struct Data {
        repository: Repository,
    }
    #[derive(Deserialize)]
    struct Repository {
        pull: Pull,
    }
    #[derive(Deserialize)]
    struct Pull {
        checks: Option<Rollup>,
    }

    let (owner, name) = project(host)?;
    let query = format!(
        "query($owner:String!, $name:String!, $number:Int!) {{
        repository(owner:$owner, name:$name) {{ pull:pullRequest(number:$number) {{
            checks:statusCheckRollup {{ {} }}
        }} }}
    }}",
        rollup()
    );
    let data: Data = graph(
        host,
        &query,
        json!({
            "owner":owner, "name":name, "number":request.change_request_number
        }),
    )
    .await?;
    let check = read(host, data.repository.pull.checks)
        .await?
        .into_iter()
        .find(|row| row.id == request.check_id)
        .ok_or(HostingError::Refused)?;
    let job = check
        .details_url
        .as_ref()
        .and_then(|address| job_id(host, address));
    let run_url = check.into_wire().run_url;
    if let Some(job) = job {
        return host
            .log_tail(
                &host.project_path(&format!("actions/jobs/{job}/logs")),
                run_url,
            )
            .await;
    }
    // An outside CI vendor can supply its output directly on the check. Never follow a
    // vendor-supplied URL with the hosting tool's credentials.
    #[derive(Deserialize)]
    struct Record {
        node: Output,
    }
    #[derive(Deserialize)]
    struct Output {
        summary: Option<String>,
        text: Option<String>,
        description: Option<String>,
    }
    let query = "query($id:ID!) { node(id:$id) {
        ... on CheckRun { summary text }
        ... on StatusContext { description }
    } }";
    let record: Record = graph(host, query, json!({"id": request.check_id})).await?;
    let node = record.node;
    let text = [node.summary, node.text, node.description]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        return Err(HostingError::Host(
            "The check provider did not publish a log here.".into(),
        ));
    }
    Ok(GitCheckLogReadResponse {
        total_bytes: SafeInt::from_usize(text.len()),
        truncated: false,
        text,
        run_url,
    })
}

fn job_id(host: &GitHosting<'_>, address: &HostingAddress) -> Option<u64> {
    let url = url::Url::parse(address.0.as_str()).ok()?;
    let (domain, project) = host.address();
    if url.host_str()? != domain {
        return None;
    }
    let mut parts = url.path_segments()?;
    for component in project.split('/') {
        if !parts.next()?.eq_ignore_ascii_case(component) {
            return None;
        }
    }
    if parts.next()? != "actions" || parts.next()? != "runs" {
        return None;
    }
    parts.next()?;
    if parts.next()? != "job" {
        return None;
    }
    parts.next()?.parse().ok()
}
