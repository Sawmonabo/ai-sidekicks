//! Rules for a workflow call from an agent or trigger. A person's own starts bypass these checks.

use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;

use sidekicks_contracts::workflow::run::id::WorkflowRunId;

use crate::authorizer::{Authorizer, PolicyDecision, PolicyRequest, PolicyResource};

/// One start to check: the machine's owning user as the daemon resolved it, the workflow, and the
/// asking run's posture, which a trigger's start has none of.
#[derive(Debug, Clone, Copy)]
pub struct WorkflowStart<'a> {
    /// The machine's owning user; `None` when it did not resolve.
    pub owner: Option<&'a UserId>,
    /// The workflow the run starts.
    pub workflow_id: &'a WorkflowDefinitionId,
    /// The asking run's posture, which the rules read.
    pub posture: Option<&'a ExecutionPosture>,
}

/// Decides whether a start an agent made through its workflow tools, or a run a trigger fired, may
/// begin under the `workflow::start` rules. Each start is evaluated afresh, so a rule changed after
/// a trigger was armed still stops its next run; a start whose owner did not resolve is denied
/// without evaluation, and a posture that does not convert to the rules' context is a deny.
pub fn check_workflow_start(authorizer: &Authorizer, start: WorkflowStart<'_>) -> PolicyDecision {
    WorkflowAction::Start(*start.workflow_id).check(authorizer, start.owner, start.posture)
}

/// Checks each arming against the owning user's authoring policy.
pub fn check_workflow_author(authorizer: &Authorizer, start: WorkflowStart<'_>) -> PolicyDecision {
    WorkflowAction::Author(*start.workflow_id).check(authorizer, start.owner, start.posture)
}

/// The action requested by the caller and the precise resource it affects.
#[derive(Clone, Copy, Debug)]
pub enum WorkflowAction {
    /// Change a workflow or share its results.
    Author(WorkflowDefinitionId),
    /// Start a run or a node run.
    Start(WorkflowDefinitionId),
    /// Cancel one run.
    Cancel(WorkflowRunId),
    /// Resume one run.
    Resume(WorkflowRunId),
}

impl WorkflowAction {
    /// Checks the action against the owner's rules. A missing owner or invalid context denies it.
    pub fn check(
        self,
        authorizer: &Authorizer,
        owner: Option<&UserId>,
        posture: Option<&ExecutionPosture>,
    ) -> PolicyDecision {
        let (action, entity_type, id) = match self {
            Self::Start(id) => ("workflow::start", "Workflow", id.text()),
            Self::Author(id) => ("workflow::author", "Workflow", id.text()),
            Self::Cancel(id) => ("workflow::cancel", "WorkflowRun", id.text()),
            Self::Resume(id) => ("workflow::resume", "WorkflowRun", id.text()),
        };
        let Some(owner) = owner else {
            return PolicyDecision::Deny {
                errors: vec!["the machine's owning user did not resolve".to_owned()],
            };
        };
        // The posture's wire form is the rules' `Posture` type.
        let context = match posture.map(serde_json::to_value).transpose() {
            Ok(Some(posture)) => Value::Object(Map::from_iter([("posture".to_owned(), posture)])),
            Ok(None) => Value::Object(Map::new()),
            Err(error) => {
                return PolicyDecision::Deny {
                    errors: vec![error.to_string()],
                };
            }
        };
        authorizer.decide(PolicyRequest {
            principal: owner,
            action,
            resource: PolicyResource {
                entity_type,
                id: id.as_str(),
            },
            context,
        })
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::provider::driver::capabilities::CredentialPolicyRef;

    use super::*;

    fn workflow_id() -> WorkflowDefinitionId {
        WorkflowDefinitionId::new("0190c8a0-0000-7000-8000-000000000002")
            .expect("the text is a version 7 UUID")
    }

    #[test]
    fn the_owner_may_start_with_or_without_a_posture() {
        let authorizer = Authorizer::load_built_in().expect("the built-in rules load");
        let owner = UserId::new("0190c8a0-0000-7000-8000-000000000001")
            .expect("the text is a version 7 UUID");
        let workflow_id = workflow_id();
        let ask = ExecutionPosture::Ask {
            credential_policy_ref: CredentialPolicyRef::new("credentials".to_owned())
                .expect("a short name is a valid reference"),
            writable_roots: Vec::new(),
        };

        for posture in [None, Some(&ask)] {
            let start = WorkflowStart {
                owner: Some(&owner),
                workflow_id: &workflow_id,
                posture,
            };
            assert_eq!(
                check_workflow_start(&authorizer, start),
                PolicyDecision::Allow
            );
        }
    }

    #[test]
    fn a_start_whose_owner_did_not_resolve_is_denied_unevaluated() {
        // The built-in rules allow every start, so the deny comes before them.
        let authorizer = Authorizer::load_built_in().expect("the built-in rules load");
        let workflow_id = workflow_id();

        let decision = check_workflow_start(
            &authorizer,
            WorkflowStart {
                owner: None,
                workflow_id: &workflow_id,
                posture: None,
            },
        );

        assert_eq!(
            decision,
            PolicyDecision::Deny {
                errors: vec!["the machine's owning user did not resolve".to_owned()],
            }
        );
    }
}
