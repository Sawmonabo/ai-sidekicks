use garde::Validate;
use serde_json::json;

use super::{
    NODE_ID_DUPLICATE_MESSAGE, NOTIFY_NOTICE_MAX_LEN, NOTIFY_NOTICE_MESSAGE, WorkflowDocument, node,
};

// A Notify step's notice past its bound is refused at its own place, and one at the bound is
// kept, so a saved definition never holds a notice the web address's receivers cut. Mutation:
// the notice check dropped from the document's validation.
#[test]
fn a_notify_notice_past_its_bound_is_refused() {
    let document_with = |length: usize| -> WorkflowDocument {
        let mut notify = node("n", "output.notify");
        notify["params"] = json!({ "title": "A", "body": "\u{e9}".repeat(length - 2) });
        serde_json::from_value(json!({
            "schemaVersion": "2",
            "name": "Deploy",
            "trigger": node("t", "trigger.manual"),
            "nodes": [node("a", "agent.run"), notify],
            "edges": [],
        }))
        .expect("the document reads")
    };
    let report = document_with(NOTIFY_NOTICE_MAX_LEN + 1)
        .validate()
        .expect_err("a notice past its bound is refused");
    let issues: Vec<(String, &str)> = report
        .iter()
        .map(|(path, error)| (path.to_string(), error.message()))
        .collect();
    assert_eq!(
        issues,
        vec![(
            "nodes[1].params.body".to_owned(),
            NOTIFY_NOTICE_MESSAGE.as_str()
        )]
    );
    document_with(NOTIFY_NOTICE_MAX_LEN)
        .validate()
        .expect("a notice at its bound is kept");
}

#[test]
fn each_repeated_node_id_is_refused_at_its_own_place() {
    let document: WorkflowDocument = serde_json::from_value(json!({
        "schemaVersion": "2",
        "name": "Repeats",
        "trigger": node("t", "trigger.manual"),
        "nodes": [node("a", "agent.run"), node("t", "agent.run"), node("a", "agent.run")],
        "edges": [],
    }))
    .expect("the document reads");
    let report = document
        .validate()
        .expect_err("a repeated node id is refused");
    let issues: Vec<(String, &str)> = report
        .iter()
        .map(|(path, error)| (path.to_string(), error.message()))
        .collect();
    assert_eq!(
        issues,
        vec![
            ("nodes[1].id".to_owned(), NODE_ID_DUPLICATE_MESSAGE),
            ("nodes[2].id".to_owned(), NODE_ID_DUPLICATE_MESSAGE),
        ]
    );
}
