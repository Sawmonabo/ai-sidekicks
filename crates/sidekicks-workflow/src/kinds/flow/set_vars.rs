//! Variable assignments commit through the same step records as the output items.

use serde_json::{Map, Value, json};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;

use super::{StepContext, StepFailure, fail, required, text};

/// Repeating assignments and their scope switches.
pub(super) fn params() -> Value {
    json!([
        {"id":"assignments","label":"Assignments","type":"collection","required":true,
         "multiple":true,"fields":[
             {"id":"name","label":"Name","type":"string","required":true},
             {"id":"value","label":"Value","type":"expression","required":true}
         ]},
        {"id":"keepOther","label":"Keep the other fields","type":"boolean","default":true},
        {"id":"keepForLater","label":"Keep for later runs","type":"boolean","default":false}
    ])
}

/// Assigns a whole item atomically. A later successful item can replace a name in the step records.
pub(super) fn assign(
    context: &StepContext,
    params: &Map<String, Value>,
    item: &mut WorkflowItem,
) -> Result<(), StepFailure> {
    let assignments = required(params, "assignments")?
        .as_array()
        .filter(|values| !values.is_empty())
        .ok_or_else(|| fail("Add at least one assignment."))?;
    let mut values = Map::new();
    for assignment in assignments {
        let assignment = assignment
            .as_object()
            .ok_or_else(|| fail("Each assignment needs a name and value."))?;
        let name = text(assignment, "name")?;
        if name == "__proto__" {
            return Err(fail("Choose a different variable name than __proto__."));
        }
        values.insert(name.to_owned(), required(assignment, "value")?.clone());
    }
    if params.get("keepOther") == Some(&Value::Bool(false)) {
        item.json.0 = Value::Object(values.clone());
    } else {
        item.json
            .0
            .as_object_mut()
            .ok_or_else(|| fail("Keeping the other fields needs an object."))?
            .extend(values.clone());
    }
    context.set_run_variables(
        values,
        params.get("keepForLater") == Some(&Value::Bool(true)),
    );
    Ok(())
}
