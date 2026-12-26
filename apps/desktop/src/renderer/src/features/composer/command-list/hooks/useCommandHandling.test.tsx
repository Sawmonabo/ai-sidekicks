// The executor outlives every re-render while its handlers close over the addressed session, so a
// composer re-addressed from no session to a session must run the handler against that session.
// The workflow root is registered here because the hook does not register it and the executor
// sends an unlisted name as typed before any handler runs.

import { render } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { DEFAULT_ROUTE } from "#renderer/routing/routes.js";
import type { CommandExecutor } from "../../types.js";
import { ProviderCommandEnumeration } from "../provider/enumeration.js";
import { useCommandHandling } from "./useCommandHandling.js";
import type { WorkflowStartOperations } from "../workflow/start-from-line.js";
import { composerLineHandlers } from "../line-handlers.js";
import { WORKFLOW_START_COMMAND_GROUP } from "../workflow/hooks/useWorkflowStartPrefill.js";
import { WORKFLOW_COMMAND_ROOT, WORKFLOW_RUN_COMMAND_PREFILL } from "../workflow/grammar.js";
import {
  fixtureWorkflowStartOperations,
  recordedWorkflowCalls,
  WORKFLOW_TEST_SESSION_ID,
  type WorkflowCalls,
} from "../workflow/start-from-line.test-support.js";

/** Stub calls holding the one workflow the line names, recording which session each start named. */
function operationsRecording(calls: WorkflowCalls): WorkflowStartOperations {
  return fixtureWorkflowStartOperations({ calls, definitions: [{ name: "nightly-review" }] });
}

function ComposerCommandZoneHarness(props: {
  readonly sessionId: string | undefined;
  readonly operations: WorkflowStartOperations;
  readonly executor: { current: CommandExecutor | undefined };
}): React.JSX.Element {
  const zone = useCommandHandling({
    route: DEFAULT_ROUTE,
    readTarget: () =>
      props.sessionId === undefined ? undefined : { kind: "session", sessionId: props.sessionId },
    commandEnumeration: new ProviderCommandEnumeration(),
    commandLineHandlers: composerLineHandlers({
      operations: props.operations,
      sessionId: props.sessionId,
    }),
  });
  props.executor.current = zone.commandExecutor;
  return <span />;
}

const START_LINE = {
  commandName: WORKFLOW_COMMAND_ROOT,
  text: `${WORKFLOW_RUN_COMMAND_PREFILL}nightly-review`,
} as const;

describe("the composer command zone reads the committed render's handlers", () => {
  afterEach(() => {
    commandRegistry.unregister(WORKFLOW_COMMAND_ROOT);
  });

  function registerWorkflowRoot(): void {
    commandRegistry.register({
      id: WORKFLOW_COMMAND_ROOT,
      title: "Run a workflow",
      group: WORKFLOW_START_COMMAND_GROUP,
      run: () => {},
    });
  }

  it("runs the accelerator against the session the composer is addressed at now", async () => {
    registerWorkflowRoot();
    const calls = recordedWorkflowCalls();
    const operations = operationsRecording(calls);
    const executor: { current: CommandExecutor | undefined } = { current: undefined };
    const { rerender } = render(
      <ComposerCommandZoneHarness
        sessionId={undefined}
        operations={operations}
        executor={executor}
      />,
    );
    // Re-addressed after the executor was built; the memoized executor does not change, only what
    // its handlers close over.
    const builtInFirstRender = executor.current;
    rerender(
      <ComposerCommandZoneHarness
        sessionId={WORKFLOW_TEST_SESSION_ID}
        operations={operations}
        executor={executor}
      />,
    );
    expect(executor.current).toBe(builtInFirstRender);

    await executor.current?.(START_LINE);

    expect(calls.started.map((request) => request.sessionId)).toStrictEqual([
      WORKFLOW_TEST_SESSION_ID,
    ]);
  });
});
