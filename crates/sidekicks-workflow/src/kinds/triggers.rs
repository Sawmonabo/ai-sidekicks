//! Entry points use the items the run prepared, including any declared inputs.

use serde_json::{Value, json};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowTriggerNode;
use sidekicks_contracts::workflow::definition::expression_template::{TemplateText, read_template};
use sidekicks_contracts::workflow::run::trigger::{WorkflowMissedFirePolicy, WorkflowTriggerKind};

use super::{NodeKind, PassThroughExecutor};

const CHAT_ARGUMENT_HINT: &str = "question";

/// The literal hint a person can read before the run has any values to evaluate.
pub(crate) fn chat_argument_hint(trigger: &WorkflowTriggerNode) -> Option<NonEmptyText> {
    if trigger.kind.0.as_str() != "trigger.chat" {
        return None;
    }
    let hint = match trigger.params.as_map().get("argumentHint") {
        None => CHAT_ARGUMENT_HINT,
        Some(value) => match read_template(value.0.as_str()?) {
            Ok(TemplateText::Literal(text)) => text,
            Ok(TemplateText::Expression(_)) | Err(_) => return None,
        },
    };
    NonEmptyText::new(hint.trim().to_owned())
}

/// The catalog and editor fields of all the ways a run starts.
pub(super) fn kinds() -> [NodeKind; 8] {
    use WorkflowTriggerKind::{
        Chat, Error, FileWatch, Manual, Schedule, SessionEvent, SubWorkflow, Webhook,
    };
    [
        trigger(
            Manual,
            "Run manually",
            "Starts when you press Run now, or from chat.",
            "play",
            vec![json!({"id":"note","type":"string","label":"Note","help":"Shown on the node."})],
        ),
        trigger(
            Schedule,
            "On a schedule",
            "Cron or every-N, in the trigger's timezone.",
            "clock",
            vec![
                json!({"id":"mode","type":"select","label":"Mode","required":true,"default":"cron",
                    "options":[{"value":"cron","label":"cron"},{"value":"every","label":"every"}]}),
                json!({"id":"cron","type":"cron","label":"Cron","required":true,
                    "help":"Six fields, seconds first.","showWhen":{"mode":["cron"]}}),
                json!({"id":"every","type":"number","label":"Every","default":2,
                    "showWhen":{"mode":["every"]}}),
                json!({"id":"unit","type":"select","label":"Unit","default":"hours",
                    "showWhen":{"mode":["every"]},
                    "options":[{"value":"minutes","label":"minutes"},
                        {"value":"hours","label":"hours"},
                        {"value":"days","label":"days"}]}),
                json!({"id":"timeZone","type":"string","label":"Timezone"}),
                json!({"id":"missedFire","type":"select","label":"Missed fire",
                    "default":WorkflowMissedFirePolicy::default(),
                    "options":[{"value":WorkflowMissedFirePolicy::Skip,"label":"skip"},
                        {"value":WorkflowMissedFirePolicy::CatchUpOnce,"label":"catch up once"}],
                    "help":"What happens when the background service was off at the fire instant."
                }),
                overlap(),
            ],
        ),
        trigger(
            FileWatch,
            "On a file change",
            "Watches a path, filtered by globs, debounced.",
            "folder",
            vec![
                json!({"id":"path","type":"path","label":"Path","required":true}),
                json!({"id":"globs","type":"glob","label":"Globs","default":"**/*.md"}),
                json!({"id":"events","type":"multiselect","label":"Events",
                    "default":["add","change"],
                    "options":[{"value":"add","label":"add"},{"value":"change","label":"change"},
                        {"value":"unlink","label":"unlink"}]}),
            ],
        ),
        trigger(
            Webhook,
            "On a webhook",
            "Loopback listener with a per-workflow bearer token.",
            "webhook",
            vec![
                json!({"id":"respond","type":"select","label":"Respond","default":"immediate",
                    "options":[{"value":"immediate","label":"immediately"},
                        {"value":"onFinish","label":"when the run finishes"}]}),
                overlap(),
            ],
        ),
        trigger(
            SessionEvent,
            "On a session event",
            "An event-type filter over the session log.",
            "bell",
            vec![
                json!({"id":"eventTypes","type":"multiselect","label":"Event types",
                    "default":["runFinished"],
                "options":[{"value":"runFinished","label":"run finished"},
                    {"value":"approvalResolved","label":"approval resolved"},
                    {"value":"artifactPublished","label":"artifact published"}]}),
            ],
        ),
        trigger(
            Chat,
            "From chat",
            "Started from a message with /workflow run.",
            "message-square",
            vec![
                json!({"id":"argumentHint","type":"string","label":"Argument hint",
                    "default":CHAT_ARGUMENT_HINT}),
            ],
        ),
        trigger(
            SubWorkflow,
            "Called by a workflow",
            "The entry point an Execute workflow node calls.",
            "workflow",
            vec![json!({"id":"inputSchema","type":"json","label":"Input schema"})],
        ),
        trigger(
            Error,
            "When a workflow fails",
            "Fires with the failed run id, error and last node.",
            "triangle-alert",
            vec![
                json!({"id":"scope","type":"select","label":"Scope","default":"everyWorkflow",
                    "options":[{"value":"everyWorkflow","label":"every workflow"},
                        {"value":"oneWorkflow","label":"one workflow"}]}),
                json!({"id":"definitionId","type":"workflow","label":"Workflow","required":true,
                    "showWhen":{"scope":["oneWorkflow"]}}),
            ],
        ),
    ]
}

fn overlap() -> Value {
    json!({"id":"overlap","type":"select","label":"While a run is going","default":"skip",
        "options":[{"value":"skip","label":"Skip"},{"value":"wait","label":"Wait, then run once"},
            {"value":"alongside","label":"Run alongside"}],
        "help":"A fire that arrives while a run of this workflow is still going. \
                A start you or a sidekick asked for always starts."})
}

fn trigger(
    kind: WorkflowTriggerKind,
    name: &str,
    description: &str,
    icon: &str,
    mut params: Vec<Value>,
) -> NodeKind {
    if !matches!(
        kind,
        WorkflowTriggerKind::Chat | WorkflowTriggerKind::SubWorkflow
    ) {
        params.push(json!({"id":"project","type":"project","label":"Repository",
            "help":"Where a run nobody started from a session works. \
                None is for a workflow that touches no code."}));
    }
    NodeKind {
        spec: serde_json::from_value(json!({
            "kind":kind,"version":1,"category":"trigger","displayName":name,
            "description":description,"icon":icon,"params":params,
            "inputs":[{"type":"main","id":"inputs/main/0","label":"Input"}],
            "outputs":[{"type":"main","id":"outputs/main/0","label":"Out"}],
            "outputsDeriveFromParams":false,
        }))
        .expect("a trigger declares one input and one output"),
        shell_line_param: None,
        loop_output: None,
        executor: Box::new(PassThroughExecutor),
    }
}
