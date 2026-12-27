//! Rules for a workflow call from an agent or trigger. A person's own starts bypass these checks.

use std::collections::HashSet;
use std::fmt;

use serde::Serialize;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::id::UserId;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::secret::WorkflowSecretReference;

use crate::authorizer::{Authorizer, PolicyDecision, PolicyRequest, PolicyResource};

/// The workflow being acted on and the references in the specific body the action selected.
#[derive(Clone)]
pub struct WorkflowTarget {
    /// The resource the rule checks, including the new id for a create or duplicate.
    pub definition_id: WorkflowDefinitionId,
    /// Scoped names from the selected version or proposed document, never credential values.
    pub secret_references: HashSet<WorkflowSecretReference>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowContext<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    posture: Option<&'a ExecutionPosture>,
    #[serde(skip_serializing_if = "Option::is_none")]
    secret_references: Option<&'a HashSet<WorkflowSecretReference>>,
}

/// The action requested by the caller and the precise resource it affects.
#[derive(Clone, Debug)]
pub enum WorkflowAction {
    /// Change a workflow or share its results.
    Author(WorkflowTarget),
    /// Start a run or a node run.
    Start(WorkflowTarget),
    /// Cancel one run.
    Cancel(WorkflowRunId),
    /// Resume one run.
    Resume(WorkflowRunId),
}

impl WorkflowAction {
    /// Checks the action against the owner's rules. A missing owner or invalid context denies it.
    pub fn check(
        &self,
        authorizer: &Authorizer,
        owner: Option<&UserId>,
        posture: Option<&ExecutionPosture>,
    ) -> PolicyDecision {
        let (action, entity_type, id, secret_references) = match self {
            Self::Start(target) => (
                "workflow::start",
                "Workflow",
                target.definition_id.text(),
                Some(&target.secret_references),
            ),
            Self::Author(target) => (
                "workflow::author",
                "Workflow",
                target.definition_id.text(),
                Some(&target.secret_references),
            ),
            Self::Cancel(id) => ("workflow::cancel", "WorkflowRun", id.text(), None),
            Self::Resume(id) => ("workflow::resume", "WorkflowRun", id.text(), None),
        };
        let Some(owner) = owner else {
            return PolicyDecision::Deny {
                errors: vec!["the machine's owning user did not resolve".to_owned()],
            };
        };
        let context = match serde_json::to_value(WorkflowContext {
            posture,
            secret_references,
        }) {
            Ok(context) => context,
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

// A refusal may be logged with its action. Keep the reference names out of that record.
impl fmt::Debug for WorkflowTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.definition_id, formatter)
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::provider::driver::capabilities::CredentialPolicyRef;

    use super::*;

    fn start() -> WorkflowAction {
        WorkflowAction::Start(WorkflowTarget {
            definition_id: WorkflowDefinitionId::new("0190c8a0-0000-7000-8000-000000000002")
                .expect("the text is a version 7 UUID"),
            secret_references: HashSet::new(),
        })
    }

    #[test]
    fn the_owner_may_start_with_or_without_a_posture() {
        let authorizer = Authorizer::load_built_in().expect("the built-in rules load");
        let owner = UserId::new("0190c8a0-0000-7000-8000-000000000001")
            .expect("the text is a version 7 UUID");
        let ask = ExecutionPosture::Ask {
            credential_policy_ref: CredentialPolicyRef::new("credentials".to_owned())
                .expect("a short name is a valid reference"),
            writable_roots: Vec::new(),
        };

        for posture in [None, Some(&ask)] {
            assert_eq!(
                start().check(&authorizer, Some(&owner), posture),
                PolicyDecision::Allow
            );
        }
    }

    #[test]
    fn a_start_whose_owner_did_not_resolve_is_denied_unevaluated() {
        // The built-in rules allow every start, so the deny comes before them.
        let authorizer = Authorizer::load_built_in().expect("the built-in rules load");
        let decision = start().check(&authorizer, None, None);

        assert_eq!(
            decision,
            PolicyDecision::Deny {
                errors: vec!["the machine's owning user did not resolve".to_owned()],
            }
        );
    }
}
