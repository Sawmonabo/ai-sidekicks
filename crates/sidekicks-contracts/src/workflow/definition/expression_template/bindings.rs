//! Resolve literal node readers by label when authored and by their saved id thereafter.

use std::collections::{BTreeMap, HashMap};

use jsonata_core::ast::AstNode;

use super::syntax_tree::find_in_syntax_tree;
use crate::workflow::definition::document::{WorkflowExpressionBindings, WorkflowNodeId};

/// The binding that answers a labeled node's params, `$params('<label>')`.
pub const PARAMS_BINDING: &str = "params";

/// Every item reader, in the order they are registered.
pub const ITEM_PICKS: [ItemPick; 4] = [
    ItemPick::All,
    ItemPick::First,
    ItemPick::Last,
    ItemPick::Linked,
];

/// Which items an item reader answers.
#[derive(Clone, Copy)]
pub enum ItemPick {
    /// Every item, `$all`.
    All,
    /// The first item, `$first`.
    First,
    /// The last item, `$last`.
    Last,
    /// The current item, or the item it came from, `$item`.
    Linked,
}

impl ItemPick {
    /// The binding's name.
    pub fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::First => "first",
            Self::Last => "last",
            Self::Linked => "item",
        }
    }
}

/// Whether `name` is an item reader's, which a node's label argument names a node to: `all`,
/// `first`, `last` or `item`.
pub fn is_item_reader_name(name: &str) -> bool {
    ITEM_PICKS.iter().any(|pick| pick.name() == name)
}

/// Whether the binding `name`, called with a string, reads that string as a node's label: an item
/// reader or `params`.
fn reads_a_label(name: &str) -> bool {
    is_item_reader_name(name) || name == PARAMS_BINDING
}

/// Visit only literal label arguments, leaving computed labels to the evaluator. The key
/// identifies one expression part and label without duplicating the source in the document.
pub fn visit_node_references<T>(
    text: &str,
    tree: &mut AstNode,
    mut visit: impl FnMut(String, &mut String) -> Option<T>,
) -> Option<T> {
    let mut fingerprint = None;
    find_in_syntax_tree(tree, &mut |node| {
        if let AstNode::Function {
            name,
            args,
            is_builtin: true,
        } = node
            && reads_a_label(name)
            && let Some(AstNode::String(label)) = args.first_mut()
        {
            let part = fingerprint.get_or_insert_with(|| blake3::hash(text.as_bytes()).to_hex());
            return visit(format!("{part}:{label}"), label);
        }
        None
    })
}

/// The literal references found so far across one node's parameters.
#[derive(Default)]
pub struct NodeReferences(BTreeMap<String, WorkflowNodeId>);

impl NodeReferences {
    /// Collects the references of one parsed part. A removed target keeps its id so a different
    /// node taking its name cannot silently replace it. Returns false for any unbound label.
    pub fn bind<S: std::hash::BuildHasher>(
        &mut self,
        text: &str,
        tree: &mut AstNode,
        previous: Option<&WorkflowExpressionBindings>,
        labels: &HashMap<&str, &WorkflowNodeId, S>,
    ) -> bool {
        self.bind_and_visit(text, tree, previous, labels, |_, _| {})
    }

    /// Report the actual id chosen for each label while binding a single part.
    pub(crate) fn bind_and_visit<S: std::hash::BuildHasher>(
        &mut self,
        text: &str,
        tree: &mut AstNode,
        previous: Option<&WorkflowExpressionBindings>,
        labels: &HashMap<&str, &WorkflowNodeId, S>,
        mut visit: impl FnMut(&str, &WorkflowNodeId),
    ) -> bool {
        let mut known = true;
        visit_node_references(text, tree, |key, label| {
            let id = previous
                .and_then(|saved| saved.as_map().get(&key))
                .or_else(|| labels.get(label.as_str()).copied());
            if let Some(id) = id {
                visit(label, id);
                self.0.insert(key, id.clone());
            } else {
                known = false;
            }
            None::<()>
        });
        known
    }

    /// The bindings to persist, omitting the member on a node without references.
    pub fn into_bindings(self) -> Option<WorkflowExpressionBindings> {
        (!self.0.is_empty()).then(|| {
            WorkflowExpressionBindings::new(self.0).expect("every key begins with a part hash")
        })
    }
}
