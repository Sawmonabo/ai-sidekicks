//! A session's routes and network emulation apply to its own current and future tabs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use regex::Regex;
use serde_json::{Value, json};
use sidekicks_std::mutex_lock::lock;

use crate::cdp::{Commands, Page, Result, field};
use crate::host::LivePages;

/// Network emulation and routes last requested by the agent for one session.
#[derive(Default)]
pub(crate) struct Settings {
    routes: Mutex<Vec<Route>>,
    offline: AtomicBool,
}

struct Route {
    pattern: String,
    matcher: Regex,
    status: Option<u64>,
    body: Option<String>,
    remove: Vec<String>,
    headers: Vec<(String, String)>,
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
        let mut headers = Vec::new();
        for header in args["headers"].as_array().into_iter().flatten() {
            let (name, value) = header
                .as_str()
                .and_then(|line| line.split_once(':'))
                .ok_or("Expected Name: Value.")?;
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
        if let Some(content_type) = args["contentType"].as_str() {
            headers.push(("Content-Type".to_owned(), content_type.to_owned()));
        }
        let remove = args["removeHeaders"]
            .as_str()
            .into_iter()
            .flat_map(|names| names.split(','))
            .map(|name| name.trim().to_owned())
            .collect();
        Ok(Self {
            pattern,
            matcher,
            headers,
            remove,
            status: args["status"].as_u64(),
            body: args["body"].as_str().map(ToOwned::to_owned),
        })
    }
}

impl Settings {
    pub(super) async fn initialize(&self, page: &Page) -> Result<()> {
        let has_rules = !lock(&self.routes).is_empty();
        if has_rules {
            intercept(page, true).await?;
        }
        if self.offline.load(Ordering::Acquire) {
            connect(&page.commands(None), true).await?;
        }
        Ok(())
    }

    pub(super) async fn change(
        &self,
        live: &LivePages,
        name: &str,
        args: &Value,
        admission: &super::Admission<'_>,
    ) -> Result<String> {
        if name == "browser_network_state_set" {
            let offline = args["state"] == "offline";
            // The first admitted command owns applying the same setting to
            // every page. Without a live tab, the setting itself is the effect.
            let mut pending = Some(admission);
            for view in live.values() {
                connect(&view.page.commands(pending.take()), offline).await?;
            }
            if let Some(admission) = pending {
                admission.check()?;
            }
            self.offline.store(offline, Ordering::Release);
            return Ok(format!("Network state set to {}", field(args, "state")?));
        }
        let new_route = (name == "browser_route")
            .then(|| Route::parse(args))
            .transpose()?;
        let (before, after) = {
            let mut routes = lock(&self.routes);
            admission.check()?;
            let before = !routes.is_empty();
            match new_route {
                Some(route) => routes.push(route),
                None if name == "browser_unroute" => routes.retain(|route| {
                    args["pattern"]
                        .as_str()
                        .is_some_and(|pattern| route.pattern != pattern)
                }),
                _ => {
                    return Ok(routes
                        .iter()
                        .map(|route| route.pattern.clone())
                        .collect::<Vec<_>>()
                        .join("\n"));
                }
            }
            (before, !routes.is_empty())
        };
        if before != after {
            for view in live.values() {
                intercept(&view.page, after).await?;
            }
        }
        Ok("Routes updated.".to_owned())
    }
}

async fn connect(page: &Commands<'_>, offline: bool) -> Result<()> {
    page.send(
        "Network.emulateNetworkConditions",
        json!({"offline":offline,
        "latency":0,"downloadThroughput":-1,"uploadThroughput":-1}),
    )
    .await?;
    Ok(())
}

async fn intercept(page: &Page, enabled: bool) -> Result<()> {
    if enabled {
        page.send("Network.setCacheDisabled", json!({"cacheDisabled":true}))
            .await?;
        page.send(
            "Fetch.enable",
            json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
        )
        .await?;
    } else {
        page.send("Fetch.disable", json!({})).await?;
        page.send("Network.setCacheDisabled", json!({"cacheDisabled":false}))
            .await?;
    }
    Ok(())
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
    let mut headers: Vec<_> = rule
        .headers
        .iter()
        .map(|(name, value)| json!({"name":name,"value":value}))
        .collect();
    if rule.status.is_some() || rule.body.is_some() || rule.remove.is_empty() && headers.is_empty()
    {
        return Ok((
            "Fetch.fulfillRequest",
            json!({"requestId":request,"responseCode":rule.status.unwrap_or(200),
            "body":BASE64_STANDARD.encode(rule.body.as_deref().unwrap_or_default()),"responseHeaders":headers}),
        ));
    }
    for (name, value) in params["request"]["headers"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if !rule
            .remove
            .iter()
            .any(|item| item.eq_ignore_ascii_case(name))
            && !rule
                .headers
                .iter()
                .any(|(item, _)| item.eq_ignore_ascii_case(name))
        {
            headers.push(json!({"name":name,"value":value}));
        }
    }
    Ok((
        "Fetch.continueRequest",
        json!({"requestId":request,"headers":headers}),
    ))
}
