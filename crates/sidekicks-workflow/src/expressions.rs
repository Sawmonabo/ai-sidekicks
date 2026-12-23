//! Workflow expressions: the one thread that evaluates them, the bindings they can name, the walk
//! back through item lineage that answers `$item('<label>')`, and the save check for each expression.

pub(crate) mod bindings;
pub(crate) mod evaluator;
pub(crate) mod lineage;
pub(crate) mod save_check;
