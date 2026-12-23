//! Step results that can arrive in several reports before the step ends.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::wire::text::ComposedText;

/// A run variable a step set: its value, and whether later runs keep it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StepRunVariable {
    /// The value.
    pub(crate) value: Value,
    /// Whether later runs of the workflow read it too.
    pub(crate) is_kept: bool,
}

/// Applies a step's assignments to the run snapshot. Only the original completion writes kept
/// values, so replaying a step never overwrites a later run's changes.
pub(crate) fn apply_run_variables(
    variables: &mut Arc<Map<String, Value>>,
    assignments: BTreeMap<String, StepRunVariable>,
) {
    if !assignments.is_empty() {
        Arc::make_mut(variables).extend(
            assignments
                .into_iter()
                .map(|(name, variable)| (name, variable.value)),
        );
    }
}

/// What a step recorded since the step's driver last took its records, which it takes when woken
/// and when the step ends.
#[derive(Debug, Default)]
pub(crate) struct StepRecords {
    /// The log lines, each scrubbed of the run's secrets.
    pub(crate) log_lines: Vec<String>,
    /// Whether the step reported progress.
    pub(crate) has_progressed: bool,
    /// The run variables the step set, by name, the latest value of each.
    pub(crate) run_variables: BTreeMap<String, StepRunVariable>,
    /// The total number of items from array responses, including an empty split.
    pub(crate) split_items: Option<usize>,
}

impl StepRecords {
    /// Folds the next progress report into the step's records in item order.
    pub(crate) fn extend(&mut self, next: Self) {
        self.log_lines.extend(next.log_lines);
        self.run_variables.extend(next.run_variables);
        if let Some(count) = next.split_items {
            *self.split_items.get_or_insert(0) += count;
        }
    }

    /// Summarizes repeated observations once so a step record stays bounded.
    pub(crate) fn advisories(&self) -> Option<Vec<ComposedText>> {
        self.split_items.map(|count| {
            let noun = if count == 1 { "item" } else { "items" };
            vec![
                ComposedText::new(format!("Split into {count} {noun}."))
                    .expect("an advisory has words"),
            ]
        })
    }
}
