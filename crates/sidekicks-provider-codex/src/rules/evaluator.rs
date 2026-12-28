//! Locate rule calls and their literal arguments without executing the file.
//! Only Codex decides whether a file loads. Source spans point into the original
//! bytes, including comments, quoting, computed patterns and new keywords.

use std::ops::Range;

use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_policy::ask_rule::ProviderAskRule;
use starlark::syntax::ast::{Argument, AstArgument, AstExpr, AstLiteral, Expr, Stmt};
use starlark::syntax::{AstModule, Dialect};

use super::CodexRulesError;

/// A call's location for settings and, for a direct literal, its identity for
/// removal by a project approval. Never expand alternatives or run user code.
pub(super) struct RuleCall {
    pub(super) span: Range<usize>,
    pub(super) decision: String,
    pub(super) grant: Option<ProviderAskRule>,
}

/// A parser that cannot locate calls gives no spans. The provider's verdict is
/// independent, so newer syntax never becomes a provider refusal here.
pub(super) async fn rule_calls(text: &str) -> Result<Option<Vec<RuleCall>>, CodexRulesError> {
    let source = text.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut dialect = Dialect::Extended.clone();
        dialect.enable_f_strings = true;
        let module = AstModule::parse("policy.rules", source, &dialect).ok()?;
        let mut calls = Vec::new();
        let mut statements = vec![module.statement()];
        while let Some(statement) = statements.pop() {
            match &statement.node {
                Stmt::Statements(items) => statements.extend(items.iter().rev()),
                Stmt::For(body) => statements.push(&body.body),
                Stmt::If(_, body) => statements.push(body),
                Stmt::IfElse(_, branches) => {
                    statements.push(&branches.1);
                    statements.push(&branches.0);
                }
                Stmt::Expression(expr) => {
                    if let Some(call) = rule_call(expr) {
                        calls.push(call);
                    }
                }
                // Do not treat a function definition as an invocation.
                Stmt::Break
                | Stmt::Continue
                | Stmt::Pass
                | Stmt::Return(_)
                | Stmt::Assign(_)
                | Stmt::AssignModify(..)
                | Stmt::Def(_)
                | Stmt::Load(_) => {}
            }
        }
        Some(calls)
    })
    .await
    .map_err(CodexRulesError::WorkerStopped)
}

fn rule_call(expr: &AstExpr) -> Option<RuleCall> {
    let Expr::Call(function, args) = &expr.node else {
        return None;
    };
    let Expr::Identifier(name) = &function.node else {
        return None;
    };
    let (action, position) = match name.node.ident.as_str() {
        "prefix_rule" => (ToolCallActionKind::Command, 1),
        "network_rule" => (ToolCallActionKind::Network, 2),
        _ => return None,
    };
    let args = &args.args;
    let expanded = args
        .iter()
        .any(|a| matches!(&a.node, Argument::Args(_) | Argument::KwArgs(_)));
    let decision = match argument(args, "decision", position) {
        Some(value) => literal(value).unwrap_or("computed"),
        None if !expanded && action == ToolCallActionKind::Command => "allow",
        None => "computed",
    };
    let grant = if expanded {
        None
    } else {
        literal_grant(action, args, decision)
    };
    Some(RuleCall {
        decision: decision.to_owned(),
        span: expr.span.begin().get() as usize..expr.span.end().get() as usize,
        grant,
    })
}

fn argument<'a>(args: &'a [AstArgument], name: &str, position: usize) -> Option<&'a AstExpr> {
    args.iter()
        .enumerate()
        .find_map(|(index, arg)| match &arg.node {
            Argument::Named(key, value) => (key.node == name).then_some(value),
            Argument::Positional(value) => (index == position).then_some(value),
            Argument::Args(_) | Argument::KwArgs(_) => None,
        })
}

fn literal(expr: &AstExpr) -> Option<&str> {
    let Expr::Literal(AstLiteral::String(text)) = &expr.node else {
        return None;
    };
    Some(&text.node)
}

fn literal_grant(
    action: ToolCallActionKind,
    args: &[AstArgument],
    decision: &str,
) -> Option<ProviderAskRule> {
    let sense = match decision {
        "allow" => RememberedRuleSense::Allow,
        "forbidden" | "deny" => RememberedRuleSense::Block,
        _ => return None,
    };
    let subject = if action == ToolCallActionKind::Command {
        let Expr::List(pattern) = &argument(args, "pattern", 0)?.node else {
            return None;
        };
        let words = pattern.iter().map(literal).collect::<Option<Vec<_>>>()?;
        shlex::try_join(words).ok()?
    } else {
        literal(argument(args, "host", 0)?)?.to_owned()
    };
    Some(ProviderAskRule {
        kind: RememberedScopeKind::Project,
        sense,
        action,
        subject,
        command_patterns: Vec::new(),
    })
}
