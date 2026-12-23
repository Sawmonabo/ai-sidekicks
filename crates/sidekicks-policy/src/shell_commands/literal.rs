//! The limited shell form for which a provider's command prefix can answer the whole call.

use tree_sitter::Node;

use super::ShellLineReading;
use super::words::{WordText, node_text};

/// Checks the original syntax before the reader discards redirects and statement boundaries.
pub(super) fn is_simple_command(root: Node<'_>, line: &str) -> bool {
    root.child_count() == 1
        && root.child(0).is_some_and(|node| {
            node.kind() == "command"
                && node.child_by_field_name("redirect").is_none()
                && node.child_by_field_name("name").is_some()
                && !node
                    .named_children(&mut node.walk())
                    .any(|child| node_text(child, line).starts_with('~'))
        })
}

impl ShellLineReading {
    /// Returns the original arguments only for one simple command with literal words. A prefix
    /// grant cannot authorize another command, a redirect, an assignment or an expansion.
    pub fn plain_command_words(&self) -> Option<Vec<String>> {
        if !self.is_whole || !self.is_simple_command || self.commands.len() != 1 {
            return None;
        }
        let command = self.commands().next()?;
        if command.has_leading_assignments() || command.is_program_undecided() {
            return None;
        }
        let words = shlex::split(&self.line)?;
        let mut parsed = command
            .wrapper_words()
            .chain([command.written_program()])
            .chain(command.argument_words());
        for word in &words {
            let token = parsed.next()?;
            if !token.is_decided() || !token.is(word) {
                return None;
            }
        }
        parsed.next().is_none().then_some(words)
    }
}
