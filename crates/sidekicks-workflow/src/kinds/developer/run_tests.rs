//! A runner can return failed tests on a nonzero exit. Without those results, preserve the
//! launcher’s failure and its process details.

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepProcessExit;
use tokio_util::sync::CancellationToken;

use super::{
    BoxFuture, NodeExecutor, NodeKind, StepContext, StepFailure, StepOutcome, WorkflowItem,
    WorkflowNodeSideEffects, failed, repository_kind,
};
use crate::kinds::items::{Items, data_item};
use crate::kinds::rows::Rows;
use crate::kinds::{COMMAND_PARAM, shell};

const DEFAULT_COMMAND: &str = "pnpm test";

struct RunTests;

/// Runs the configured command once per input, with the same expression handling as a shell step.
pub(super) fn kind() -> NodeKind {
    let mut node = repository_kind(
        "developer.runTests",
        "Run a test command and return one item per result.",
        "check",
        json!([
            {"id":COMMAND_PARAM,"label":"Command","type":"text","required":true,
                "default":DEFAULT_COMMAND,
                "help":"Use a JSON or TAP reporter for individual tests. A successful command without test results returns its output."},
            shell::working_directory_parameter(),
        ]),
        WorkflowNodeSideEffects::Local,
        RunTests,
    );
    node.shell_line_param = Some(COMMAND_PARAM);
    node
}

impl NodeExecutor for RunTests {
    fn execute<'step>(
        &'step self,
        context: &'step StepContext,
        _inputs: Vec<Vec<WorkflowItem>>,
    ) -> BoxFuture<'step, Result<StepOutcome, StepFailure>> {
        Box::pin(async move {
            let result = shell::run(context, DEFAULT_COMMAND).await?;
            let cancel = context.cancel.clone();
            let (result, mut items) = tokio::task::spawn_blocking(move || {
                let items = match &result.exit {
                    WorkflowStepProcessExit::Code(code) => parse(
                        [&result.stdout, &result.stderr],
                        code.exit_code.get(),
                        &cancel,
                    )?,
                    WorkflowStepProcessExit::Signal(_) => Vec::new(),
                };
                Ok::<_, StepFailure>((result, items))
            })
            .await
            .map_err(failed)??;
            if items.is_empty() {
                let success = context.require_success(result)?;
                items.push(data_item(shell::process_output(context, &success)));
            } else {
                let has_failed = items.iter().any(|item| item.json.0["status"] == "failed");
                let result = if has_failed {
                    result
                } else {
                    context.require_success(result)?
                };
                for line in String::from_utf8_lossy(&result.stdout).lines() {
                    context.write_log(line);
                }
            }
            Ok(StepOutcome::Outputs(vec![items]))
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestReport {
    test_results: Vec<Suite>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Suite {
    name: Option<String>,
    assertion_results: Vec<Test>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Test {
    name: Option<String>,
    full_name: Option<String>,
    title: Option<String>,
    #[serde(alias = "event")]
    status: String,
    duration: Option<f64>,
    failure_messages: Option<Vec<String>>,
}

impl TestReport {
    fn append(self, rows: &mut Rows, exit_code: i64) -> Result<(), StepFailure> {
        for suite in self.test_results {
            for test in suite.assertion_results {
                test.append(rows, suite.name.as_deref(), exit_code)?;
            }
        }
        Ok(())
    }
}

fn parse(streams: [&[u8]; 2], exit_code: i64, cancel: &CancellationToken) -> Items {
    let mut rows = Rows::new(cancel.clone());
    for stream in streams {
        let text = String::from_utf8_lossy(stream);
        let plain = console::strip_ansi_codes(&text);
        let text = plain.trim();
        if text.starts_with('{')
            && let Ok(report) = serde_json::from_str::<TestReport>(text)
        {
            report.append(&mut rows, exit_code)?;
            continue;
        }
        if text.starts_with('[')
            && let Ok(tests) = serde_json::from_str::<Vec<Test>>(text)
        {
            for test in tests {
                test.append(&mut rows, None, exit_code)?;
            }
            continue;
        }
        for line in text.lines().map(str::trim) {
            if cancel.is_cancelled() {
                return Err(failed("Parsing was canceled."));
            }
            if line.starts_with('{') {
                if let Ok(report) = serde_json::from_str::<TestReport>(line) {
                    report.append(&mut rows, exit_code)?;
                } else if let Ok(test) = serde_json::from_str::<Test>(line) {
                    test.append(&mut rows, None, exit_code)?;
                }
            } else if let Some((name, status)) = terminal_result(line) {
                rows.push(json!({"name":name, "status":status, "exitCode":exit_code}))
                    .map_err(failed)?;
            }
        }
    }
    Ok(rows.into_items())
}

impl Test {
    fn append(
        self,
        rows: &mut Rows,
        suite: Option<&str>,
        exit_code: i64,
    ) -> Result<(), StepFailure> {
        let Some(name) = self.full_name.or(self.name).or(self.title) else {
            return Ok(());
        };
        let Some(status) = status(&self.status) else {
            return Ok(());
        };
        let mut item = json!({"status":status,"exitCode":exit_code});
        item["name"] = Value::String(name);
        if let Some(path) = suite {
            item["file"] = json!(path);
        }
        if let Some(duration) = self.duration {
            item["durationMs"] = json!(duration);
        }
        if let Some(messages) = self.failure_messages.filter(|list| !list.is_empty()) {
            item["failureMessages"] =
                Value::Array(messages.into_iter().map(Value::String).collect());
        }
        rows.push(item).map_err(failed)
    }
}

fn status(label: &str) -> Option<&'static str> {
    match label {
        "ok" | "passed" | "pass" | "PASS" | "✓" | "✔" => Some("passed"),
        "failed" | "fail" | "FAIL" | "FAILED" | "✗" | "×" | "✖" => Some("failed"),
        "ignored" | "skipped" | "pending" | "todo" | "SKIP" | "↓" => Some("skipped"),
        _ => None,
    }
}

fn terminal_result(line: &str) -> Option<(&str, &'static str)> {
    if let Some(rest) = line.strip_prefix("test ") {
        let (name, result) = rest.rsplit_once(" ... ")?;
        return Some((name, status(result.split([',', ' ']).next()?)?));
    }
    if let Some(rest) = line
        .strip_prefix("not ok ")
        .or_else(|| line.strip_prefix("ok "))
    {
        let mut result = if line.starts_with("not ") {
            "failed"
        } else {
            "passed"
        };
        let name = rest
            .split_once(' ')
            .filter(|(position, _)| position.parse::<u64>().is_ok())
            .map_or(rest, |(_, title)| title.trim_start_matches("- "));
        let name = if let Some((name, directive)) = name.split_once(" # ")
            && let Some(word) = directive.split_whitespace().next()
            && (word.eq_ignore_ascii_case("skip") || word.eq_ignore_ascii_case("todo"))
        {
            result = "skipped";
            name
        } else {
            name
        };
        return Some((name, result));
    }
    let (label, name) = line.split_once(' ')?;
    match label {
        "✓" | "✔" | "✗" | "×" | "✖" | "↓" | "PASS" | "FAIL" | "SKIP" => {
            Some((name.trim(), status(label)?))
        }
        _ => None,
    }
}
