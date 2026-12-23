//! Each saved expression must parse, reference existing nodes, and use supported patterns.
//! A command step’s fills must each land where a reference to it expands as one value.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;

use jsonata_core::ast::AstNode;
use jsonata_core::functions::string::build_regex;
use jsonata_core::parser::parse;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDocument, WorkflowDocumentHashedBody, WorkflowExpressionBindings, WorkflowNode,
    WorkflowNodeId, pick_workflow_document_hashed_body,
};
use sidekicks_contracts::workflow::definition::expression_template::bindings::{
    CODE_KIND, NodeReferences, is_item_reader_name, is_literal_param,
};
use sidekicks_contracts::workflow::definition::expression_template::param_strings::walk_param_strings;
use sidekicks_contracts::workflow::definition::expression_template::syntax_tree::find_in_syntax_tree;
use sidekicks_contracts::workflow::definition::expression_template::{
    TemplateError, TemplatePart, TemplateText, read_template,
};
use sidekicks_contracts::workflow::definition::refusals::WorkflowDefinitionFinding;
use sidekicks_policy::shell_commands::fills::{CommandLineFills, RefusedFill};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use tokio::task::JoinError;

/// The literal references the save found, scoped to their owning nodes.
#[derive(Default)]
pub(crate) struct DocumentReferences(HashMap<WorkflowNodeId, WorkflowExpressionBindings>);

impl DocumentReferences {
    /// The body to hash and store, with bindings only for the expressions still present.
    pub(crate) fn bind(mut self, document: &WorkflowDocument) -> WorkflowDocumentHashedBody {
        let mut body = pick_workflow_document_hashed_body(document);
        body.trigger.expression_bindings = self.0.remove(&body.trigger.id);
        for node in &mut body.nodes {
            node.expression_bindings = self.0.remove(&node.id);
        }
        body
    }
}

/// The expression findings of `trigger` and then `nodes`, in that order, at most one per node and
/// rule: a template that does not parse or calls a reader as a method, with why its first such
/// expression fails, a label no node is named, a pattern the evaluator cannot build, and, on a node
/// whose kind holds its shell line in the param `shell_line_param` answers, a fill that would not
/// reach the command as one value. Each command line is read inside `bound`; fails only when that
/// read panics.
pub(crate) async fn check_expressions(
    trigger: Option<&WorkflowNode>,
    nodes: &[WorkflowNode],
    shell_line_param: impl Fn(&WorkflowNode) -> Option<&'static str>,
    bound: &ShellLineReadingBound,
) -> Result<(Vec<WorkflowDefinitionFinding>, DocumentReferences), JoinError> {
    let labels: HashMap<_, _> = trigger
        .into_iter()
        .chain(nodes)
        .map(|node| (node.name.as_str(), &node.id))
        .collect();
    let ids: HashSet<_> = trigger
        .into_iter()
        .chain(nodes)
        .map(|node| &node.id)
        .collect();
    let mut references = DocumentReferences::default();
    let mut findings = Vec::new();
    for node in trigger.into_iter().chain(nodes) {
        let mut check = NodeExpressions::default();
        check.read_params(node, shell_line_param(node), &labels);
        if let Some(bindings) = check.references.into_bindings() {
            check.names_an_unknown_node |= bindings.as_map().values().any(|id| !ids.contains(id));
            references.0.insert(node.id.clone(), bindings);
        }
        let node_ids = || vec![node.id.clone()];
        if let Some(reason) = check.unparsable_reason {
            findings.push(WorkflowDefinitionFinding::ExpressionUnparsable {
                node_ids: node_ids(),
                detail: NonEmptyText::new(reason).expect("an unparsable reason is never empty"),
            });
        }
        if check.names_an_unknown_node {
            findings.push(WorkflowDefinitionFinding::ExpressionUnknownNode {
                node_ids: node_ids(),
            });
        }
        if check.holds_an_unbuilt_pattern {
            findings.push(WorkflowDefinitionFinding::ExpressionRegexUnsupported {
                node_ids: node_ids(),
            });
        }
        if let Some(fills) = check.command_line
            && let Some(refused) = first_refused_fill(fills, bound).await?
        {
            findings.push(WorkflowDefinitionFinding::ExpressionNotExpanded {
                node_ids: node_ids(),
                detail: NonEmptyText::new(refused.to_string())
                    .expect("a refused fill's reason is never empty"),
            });
        }
    }
    Ok((findings, references))
}

/// The reason a reader called as a method is refused: the spellings that read a node instead.
const METHOD_CALL_REASON: &str = "A node is read as $all('<label>'), $first('<label>'), \
     $last('<label>') or $item('<label>'), and the node's own input as $all(), never as a method \
     such as $('<label>').first() or $input.all().";

/// What one node's params hold: which rules its expressions break, with why the first of them
/// does not parse, and its command line's fills.
#[derive(Default)]
struct NodeExpressions {
    references: NodeReferences,
    unparsable_reason: Option<String>,
    names_an_unknown_node: bool,
    holds_an_unbuilt_pattern: bool,
    command_line: Option<CommandLineFills>,
}

impl NodeExpressions {
    /// Reads each string except literal program source. The value of the param
    /// `line_param` names, at its top level, is the node's command line.
    fn read_params(
        &mut self,
        node: &WorkflowNode,
        line_param: Option<&str>,
        labels: &HashMap<&str, &WorkflowNodeId>,
    ) {
        let Ok(()) = walk_param_strings(&node.params, |path, text| {
            if node.kind.0.as_str() == CODE_KIND && is_literal_param(&path.param) {
                return Ok(());
            }
            match read_template(text) {
                Ok(TemplateText::Literal(_)) => {}
                Ok(TemplateText::Expression(template)) => {
                    for part in template.parts() {
                        if let TemplatePart::Expression(expression) = part {
                            self.read_expression(
                                expression,
                                node.expression_bindings.as_ref(),
                                labels,
                            );
                        }
                    }
                    if path.segments.is_empty() && line_param == Some(path.param.as_str()) {
                        self.command_line = Some(CommandLineFills::new(&template));
                    }
                }
                Err(TemplateError::Unclosed { .. }) => {
                    self.note_unparsable(|| "A template opens {{ and never closes it.".to_owned());
                }
            }
            Ok::<(), Infallible>(())
        });
    }

    /// Notes the node's expressions as unparsable, keeping the first reason given.
    fn note_unparsable(&mut self, reason: impl FnOnce() -> String) {
        self.unparsable_reason.get_or_insert_with(reason);
    }

    /// Parses one part once and notes each rule it breaks.
    fn read_expression(
        &mut self,
        expression: &str,
        previous: Option<&WorkflowExpressionBindings>,
        labels: &HashMap<&str, &WorkflowNodeId>,
    ) {
        let mut tree = match parse(expression) {
            Ok(tree) => tree,
            Err(error) => {
                self.note_unparsable(|| format!("An expression does not parse: {error}"));
                return;
            }
        };
        if find_in_syntax_tree(&mut tree, &mut |node| {
            is_method_call_spelling(node).then_some(())
        })
        .is_some()
        {
            self.note_unparsable(|| METHOD_CALL_REASON.to_owned());
        }
        self.names_an_unknown_node |= !self
            .references
            .bind(expression, &mut tree, previous, labels);
        self.holds_an_unbuilt_pattern |= find_in_syntax_tree(&mut tree, &mut |node| {
            let AstNode::Regex { pattern, flags } = node else {
                return None;
            };
            build_regex(pattern, flags).err()
        })
        .is_some();
    }
}

/// Whether `node` is a reader called the way no workflow expression calls one: bare `$` called
/// with a label, as in `$('Fetch')`, or a method spelling of an item reader, as in `$input.all()`.
fn is_method_call_spelling(node: &AstNode) -> bool {
    let AstNode::Function {
        name, is_builtin, ..
    } = node
    else {
        return false;
    };
    if *is_builtin {
        name.is_empty()
    } else {
        is_item_reader_name(name)
    }
}

/// The first of `fills` the save's reading refuses, read inside `bound`.
async fn first_refused_fill(
    fills: CommandLineFills,
    bound: &ShellLineReadingBound,
) -> Result<Option<RefusedFill>, JoinError> {
    let verdicts = bound
        .read(fills.line_length(), move |reader| {
            fills.check_for_save(reader)
        })
        .await?;
    Ok(verdicts
        .into_iter()
        .enumerate()
        .find_map(|(index, verdict)| {
            verdict.err().map(|refusal| RefusedFill {
                number: index + 1,
                refusal,
            })
        }))
}
