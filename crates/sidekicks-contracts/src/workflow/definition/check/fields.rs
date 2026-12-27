//! Field reads in the same parsed parts that bind named nodes. No expression is evaluated here.

use std::collections::HashMap;

use jsonata_core::ast::{AstNode, BinaryOp, Stage};

use crate::workflow::definition::document::{WorkflowExpressionField, WorkflowNodeId};
use crate::workflow::definition::expression_template::bindings::is_item_reader_name;
use crate::workflow::definition::expression_template::syntax_tree::find_in_syntax_tree;

// The field tree describes the item's JSON, not the item envelope around it.
struct Read<'a> {
    source: Option<&'a WorkflowNodeId>,
    envelope: bool,
    path: Vec<String>,
}

/// Collect literal paths from a bound part, leaving computed paths and local names alone.
pub(super) fn collect(
    mut tree: AstNode,
    param: &str,
    sources: &HashMap<String, WorkflowNodeId>,
    fields: &mut Vec<WorkflowExpressionField>,
) {
    let start = fields.len();
    let shadowed = find_in_syntax_tree(&mut tree, &mut |node| {
        match node {
            AstNode::Binary {
                op: BinaryOp::ColonEqual,
                ..
            }
            | AstNode::Lambda { .. } => {
                return Some(());
            }
            AstNode::Path { steps } if steps.iter().any(|step| step.is_tuple) => {
                return Some(());
            }
            _ => {}
        }
        if let Some(read) = literal_read(node, sources)
            && !read.path.is_empty()
        {
            fields.push(WorkflowExpressionField {
                param: param.to_owned(),
                source_id: read.source.cloned(),
                path: read.path,
            });
            // This owned tree is finished. A nested $lookup is one read, not one per prefix.
            *node = AstNode::Undefined;
        }
        None
    });
    if shadowed.is_some() {
        fields.truncate(start);
    }
}

fn literal_read<'a>(
    node: &AstNode,
    sources: &'a HashMap<String, WorkflowNodeId>,
) -> Option<Read<'a>> {
    match node {
        AstNode::Variable(name) if name == "json" => Some(Read {
            source: None,
            envelope: false,
            path: Vec::new(),
        }),
        AstNode::Function {
            name,
            args,
            is_builtin: true,
        } if is_item_reader_name(name) => {
            let source = match args.as_slice() {
                [] => None,
                [AstNode::String(label)] => Some(sources.get(label)?),
                _ => return None,
            };
            Some(Read {
                source,
                envelope: true,
                path: Vec::new(),
            })
        }
        AstNode::Function {
            name,
            args,
            is_builtin: true,
        } if name == "lookup" => {
            let [object, AstNode::String(key)] = args.as_slice() else {
                return None;
            };
            let mut read = literal_read(object, sources)?;
            read.member(key)?;
            Some(read)
        }
        AstNode::Path { steps } => {
            let (root, members) = steps.split_first()?;
            // A numeric selector still reads the same fields. A computed filter can
            // change which data is in scope, so leave that expression to the preview.
            if steps.iter().any(|step| {
                step.is_tuple
                    || step.stages.iter().any(|stage| match stage {
                        Stage::Filter(filter) => !matches!(**filter, AstNode::Number(_)),
                        Stage::Index(_) => true,
                        Stage::KeepArray => false,
                    })
            }) {
                return None;
            }
            let mut read = literal_read(&root.node, sources)?;
            for step in members {
                let AstNode::Name(key) = &step.node else {
                    return None;
                };
                read.member(key)?;
            }
            Some(read)
        }
        _ => None,
    }
}

impl Read<'_> {
    fn member(&mut self, key: &str) -> Option<()> {
        if self.envelope {
            self.envelope = false;
            return (key == "json").then_some(());
        }
        self.path.push(key.to_owned());
        Some(())
    }
}
