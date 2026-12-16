// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The `workflow_run` tool an agent calls from a session: the one definition the desktop lists on an agent definition's tool allowlist and the daemon's callback tool registry serves.

/**
 * The `workflow_run` input: a workflow named by its name, which the library holds once, and the
 * project whose repository the run works in, named as `session_options` lists it; the daemon
 * resolves the name to the project. Its members are `snake_case`, as the model reads and writes
 * them.
 */
export interface WorkflowRunToolInput {
  /**
   * The workflow's name: at least one character.
   */
  definition_name: string;
  /**
   * The project whose repository the run works in, named from session_options, for a workflow with a step that needs a repository; named only from a chat, since a project session's run works in its own repository. Leave it out to run in this session's folder. 1 to 256 characters, not only whitespace, with no NUL character.
   */
  project?: string;
}
