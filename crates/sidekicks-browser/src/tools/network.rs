//! A session's routes and network emulation apply to its own current and future tabs.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use regex::Regex;
use serde_json::{Value, json};
use sidekicks_std::mutex_lock::lock;

use crate::cdp::{Connection, Result, field};
use crate::host::LivePages;

/// Network emulation and routes last requested by the agent for one session.
#[derive(Default)]
pub(crate) struct Settings {
    routes: Mutex<Vec<Route>>,
    // Serialize new frame setup with changes, without blocking paused requests.
    applied: tokio::sync::Mutex<Applied>,
}

#[derive(Default)]
struct Applied {
    offline: bool,
    // An interrupted update requires a full protocol refresh before reuse.
    dirty: bool,
}

struct Route {
    pattern: String,
    matcher: Regex,
    status: Option<u64>,
    body: Option<String>,
    remove: Vec<String>,
    headers: BTreeMap<String, String>,
    content_type: Option<String>,
}

impl Route {
    fn parse(args: &Value) -> Result<Self> {
        let pattern = field(args, "pattern")?.to_owned();
        let mut escaped = regex::escape(&pattern);
        while let Some((start, end)) = escaped.find("\\{").zip(escaped.find("\\}")) {
            if end <= start {
                return Err("Invalid URL pattern.".into());
            }
            let group = escaped[start + 2..end].replace(',', "|");
            escaped.replace_range(start..end + 2, &format!("(?:{group})"));
        }
        let matcher = Regex::new(&format!(
            "^{}$",
            escaped
                .replace("\\*\\*", "\u{1}")
                .replace("\\*", "[^/]*")
                .replace('\u{1}', ".*")
        ))?;
        let mut headers = BTreeMap::new();
        for header in args["headers"].as_array().into_iter().flatten() {
            let (name, value) = header
                .as_str()
                .and_then(|line| line.split_once(':'))
                .filter(|(name, _)| !name.trim().is_empty())
                .ok_or("Expected Name: Value.")?;
            headers.insert(name.trim().to_owned(), value.trim().to_owned());
        }
        let remove = args["removeHeaders"]
            .as_str()
            .filter(|names| !names.is_empty())
            .into_iter()
            .flat_map(|names| names.split(','))
            .map(|name| name.trim().to_owned())
            .collect();
        Ok(Self {
            pattern,
            matcher,
            headers,
            content_type: args["contentType"].as_str().map(ToOwned::to_owned),
            remove,
            status: args["status"].as_u64(),
            body: args["body"].as_str().map(ToOwned::to_owned),
        })
    }
    fn description(&self, index: usize) -> Result<String> {
        let mut details = Vec::new();
        if let Some(status) = self.status {
            details.push(format!("status={status}"));
        }
        if let Some(body) = &self.body {
            let mut units = body.encode_utf16();
            let preview = String::from_utf16_lossy(&units.by_ref().take(50).collect::<Vec<_>>());
            let more = if units.next().is_some() { "..." } else { "" };
            details.push(format!("body={preview}{more}"));
        }
        if let Some(value) = &self.content_type
            && !value.is_empty()
        {
            details.push(format!("contentType={value}"));
        }
        if !self.headers.is_empty() {
            details.push(format!(
                "addHeaders={}",
                serde_json::to_string(&self.headers)?
            ));
        }
        if !self.remove.is_empty() {
            details.push(format!("removeHeaders={}", self.remove.join(",")));
        }
        let mut line = format!("{}. {}", index + 1, self.pattern);
        if !details.is_empty() {
            line.push_str(&format!(" ({})", details.join(", ")));
        }
        Ok(line)
    }
}

impl Settings {
    pub(super) async fn initialize(
        &self,
        connection: &Connection,
        session: &str,
        child: bool,
    ) -> Result<()> {
        let mut applied = self.applied.lock().await;
        if child {
            connection.mark_waiting_for_policy(session)?;
        }
        let dirty = std::mem::replace(&mut applied.dirty, true);
        let intercept = !lock(&self.routes).is_empty();
        let changes = Changes {
            offline: (dirty || applied.offline).then_some(applied.offline),
            intercept: (dirty || intercept).then_some(intercept),
        };
        if let Err(error) = changes.initialize(connection, session).await {
            if !child {
                return Err(error);
            }
            // A previous command can have applied despite a lost reply.
            // Repair the whole policy once before releasing a paused target.
            // Further failures stay dirty for the next reconciliation.
            Changes {
                offline: Some(applied.offline),
                intercept: Some(intercept),
            }
            .initialize(connection, session)
            .await?;
        }
        applied.dirty = dirty;
        Ok(())
    }

    /// Reconcile interrupted changes and failed child initialization before a live
    /// debugger is reused. A vanished child must not prevent repairs on its peers.
    pub(crate) async fn reconcile(&self, live: &LivePages) -> Result<()> {
        let mut applied = self.applied.lock().await;
        self.repair(live, &mut applied).await
    }

    async fn repair(&self, live: &LivePages, applied: &mut Applied) -> Result<()> {
        if !applied.dirty {
            return Ok(());
        }
        let prior = Changes {
            offline: Some(applied.offline),
            intercept: Some(!lock(&self.routes).is_empty()),
        };
        let mut result = Ok(());
        for view in live.values() {
            let page = &view.page;
            if !page.events().available() {
                continue;
            }
            for session in page.sessions() {
                let repair = prior.initialize(&page.connection, &session).await;
                result = result.and(repair);
            }
        }
        applied.dirty = result.is_err();
        result
    }

    pub(super) async fn change(
        &self,
        live: &LivePages,
        name: &str,
        args: &Value,
        admission: &super::Admission<'_>,
    ) -> Result<String> {
        let mut applied = admission.wait(self.applied.lock()).await?;
        self.repair(live, &mut applied).await?;
        admission.check()?;
        let new_route = (name == "browser_route")
            .then(|| Route::parse(args))
            .transpose()?;
        let pattern = args["pattern"]
            .as_str()
            .filter(|pattern| !pattern.is_empty());
        let keep = |route: &Route| pattern.is_some_and(|pattern| route.pattern != pattern);
        let (before, after, offline, reply) = {
            let routes = lock(&self.routes);
            let count = routes.len();
            match name {
                "browser_network_state_set" => {
                    let state = field(args, "state")?;
                    (
                        count,
                        count,
                        state == "offline",
                        format!("Network state set to {state}"),
                    )
                }
                "browser_route" => (
                    count,
                    count + 1,
                    applied.offline,
                    format!("Route added for pattern: {}", field(args, "pattern")?),
                ),
                "browser_unroute" => {
                    let left = routes.iter().filter(|route| keep(route)).count();
                    let removed = count - left;
                    let text = match pattern {
                        Some(pattern) => {
                            format!("Removed {removed} route(s) for pattern: {pattern}")
                        }
                        None => format!("Removed all {removed} route(s)"),
                    };
                    (count, left, applied.offline, text)
                }
                _ if routes.is_empty() => return Ok("No active routes".to_owned()),
                _ => {
                    return Ok(routes
                        .iter()
                        .enumerate()
                        .map(|(i, route)| route.description(i))
                        .collect::<Result<Vec<_>>>()?
                        .join("\n"));
                }
            }
        };
        let changes = Changes {
            offline: (offline != applied.offline).then_some(offline),
            intercept: ((before == 0) != (after == 0)).then_some(after != 0),
        };
        if changes.offline.is_some() || changes.intercept.is_some() {
            applied.dirty = true;
            let mut pending = Some(admission);
            for view in live.values() {
                let page = &view.page;
                for session in page.sessions() {
                    if let Err(error) = changes
                        .apply(&page.connection, &session, &mut pending)
                        .await
                    {
                        // Keep the original failure. A failed rollback remains dirty.
                        if let Err(failure) = self.repair(live, &mut applied).await {
                            tracing::debug!(
                                error = failure.as_ref(),
                                "Could not restore network settings on every frame"
                            );
                        }
                        return Err(error);
                    }
                }
            }
            applied.dirty = false;
        }
        // No observer sees the new rules until every current target accepted them.
        if let Some(route) = new_route {
            lock(&self.routes).push(route);
        } else if name == "browser_unroute" {
            lock(&self.routes).retain(keep);
        }
        applied.offline = offline;
        Ok(reply)
    }
}

struct Changes {
    offline: Option<bool>,
    intercept: Option<bool>,
}

impl Changes {
    async fn initialize(&self, connection: &Connection, session: &str) -> Result<()> {
        connection
            .call(Some(session), "Network.enable", json!({}))
            .await?;
        self.apply(connection, session, &mut None).await?;
        connection.resume_child(session).await
    }

    async fn apply(
        &self,
        connection: &Connection,
        session: &str,
        pending: &mut Option<&super::Admission<'_>>,
    ) -> Result<()> {
        // The first accepted command owns the whole change across live targets.
        let mut send = async |method: &str, params: Value| {
            connection
                .call_checked(Some(session), method, params, pending.take(), || Ok(()))
                .await
        };
        if let Some(enabled) = self.intercept {
            send("Network.setCacheDisabled", json!({"cacheDisabled":enabled})).await?;
            if enabled {
                send(
                    "Fetch.enable",
                    json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
                )
                .await?;
            } else {
                send("Fetch.disable", json!({})).await?;
            }
        }
        if let Some(offline) = self.offline {
            send(
                "Network.emulateNetworkConditions",
                json!({"offline":offline,
                "latency":0,"downloadThroughput":-1,"uploadThroughput":-1}),
            )
            .await?;
        }
        Ok(())
    }
}

pub(super) fn answer(
    settings: Option<&Arc<Settings>>,
    params: &Value,
) -> Result<(&'static str, Value)> {
    let request = field(params, "requestId")?;
    let url = field(&params["request"], "url")?;
    let Some(settings) = settings else {
        // The sole unbound interceptor is a utility tab for the origin carry.
        return Ok((
            "Fetch.fulfillRequest",
            json!({"requestId":request,"responseCode":200,
            "responseHeaders":[{"name":"Content-Type","value":"text/html"}],
            "body":BASE64_STANDARD.encode("<!doctype html>")}),
        ));
    };
    let routes = lock(&settings.routes);
    let Some(rule) = routes
        .iter()
        .rev()
        .find(|route| route.matcher.is_match(url))
    else {
        return Ok(("Fetch.continueRequest", json!({"requestId":request})));
    };
    if rule.status.is_some() || rule.body.is_some() {
        let body = rule.body.as_deref().unwrap_or_default();
        let mut headers = Vec::new();
        if let Some(value) = &rule.content_type
            && !value.is_empty()
        {
            headers.push(json!({"name":"content-type","value":value}));
        }
        if !body.is_empty() {
            headers.push(json!({"name":"content-length","value":body.len().to_string()}));
        }
        return Ok((
            "Fetch.fulfillRequest",
            json!({"requestId":request,"responseCode":rule.status.unwrap_or(200),
            "body":BASE64_STANDARD.encode(body),"responseHeaders":headers}),
        ));
    }
    let mut headers = BTreeMap::new();
    for (name, value) in params["request"]["headers"]
        .as_object()
        .into_iter()
        .flatten()
    {
        headers.insert(
            name.to_ascii_lowercase(),
            value.as_str().ok_or("Invalid request header.")?,
        );
    }
    for (name, value) in &rule.headers {
        headers.insert(name.to_ascii_lowercase(), value);
    }
    for name in &rule.remove {
        headers.remove(&name.to_ascii_lowercase());
    }
    let headers: Vec<_> = headers
        .into_iter()
        .map(|(name, value)| json!({"name":name,"value":value}))
        .collect();
    Ok((
        "Fetch.continueRequest",
        json!({"requestId":request,"headers":headers}),
    ))
}
