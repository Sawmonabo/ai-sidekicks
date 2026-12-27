import { useEffect, useState } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { CALL_REJECTED_FALLBACK } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { CommandListPopover } from "../../components/CommandListPopover.js";
import { matchWorkflowDefinition, workflowDefinitionCandidates } from "../definition/match.js";
import {
  readWorkflowDefinitions,
  type WorkflowDefinitionEnumeration,
} from "../definition/enumeration.js";
import { WORKFLOW_COMMAND_ROOT, type WorkflowCommandVerb } from "../grammar.js";
import { workflowStartOperationsOver } from "../start-from-line.js";
import "./WorkflowStartCandidates.css";

/** Read saved definitions once per open picker, then match locally as the name is typed. */
export function WorkflowStartCandidates(
  props: Omit<React.ComponentProps<typeof CommandListPopover>, "entries" | "children"> & {
    readonly bridge: PlatformBridge;
    readonly verb: WorkflowCommandVerb;
    readonly typedPrefix: string | undefined;
  },
): React.JSX.Element {
  const { bridge, verb, typedPrefix, ...navigation } = props;
  const [listing, setListing] = useState<WorkflowDefinitionEnumeration | { refusal: Refusal }>();
  useEffect(() => {
    let live = true;
    const operations = workflowStartOperationsOver(bridge);
    void readWorkflowDefinitions(operations.readDefinitionPage, () => live).then(
      (reading) => {
        if (live) setListing(reading);
      },
      (error: unknown) => {
        if (live)
          setListing({
            refusal: normalizeWireRejection(
              "composer-command-discovery",
              error,
              CALL_REJECTED_FALLBACK,
            ),
          });
      },
    );
    return () => {
      live = false;
    };
  }, [bridge]);
  const served = listing !== undefined && "definitions" in listing ? listing : undefined;
  const definitions = served?.definitions ?? [];
  const candidates = workflowDefinitionCandidates(definitions, typedPrefix);
  // Finish the name before treating the rest as arguments. A longer name may still match.
  const match =
    typedPrefix && (candidates.length === 0 || /\s$/u.test(typedPrefix))
      ? matchWorkflowDefinition(definitions, typedPrefix)
      : undefined;
  if (match !== undefined && (candidates.length === 0 || match.tail === "")) {
    const hint = verb === "run" ? match.definition.argumentHint : undefined;
    return (
      <CommandListPopover {...navigation} entries={[]}>
        {hint === undefined ? null : (
          <div className="meridian-workflow-start__candidates">{hint}</div>
        )}
      </CommandListPopover>
    );
  }
  const entries = candidates.map((definition) => {
    const hint = verb === "run" ? definition.argumentHint : undefined;
    const takesArguments = hint !== undefined || ["edit", "fix", "schedule"].includes(verb);
    return {
      source: "argument" as const,
      key: definition.id,
      name: definition.name,
      description: hint,
      text: `/${WORKFLOW_COMMAND_ROOT} ${verb} ${definition.name}${takesArguments ? " " : ""}`,
    };
  });
  return (
    <CommandListPopover {...navigation} entries={entries}>
      {listing !== undefined && "refusal" in listing ? (
        <InlineRefusal {...listing.refusal} />
      ) : served?.complete === true && entries.length === 0 ? (
        <div className="meridian-workflow-start__candidates">
          {served.definitions.length === 0 ? (
            <Nothing kind="empty" title="No workflows yet" />
          ) : (
            <Nothing
              kind="empty"
              title={"No workflow matches “" + (typedPrefix ?? "") + "”"}
              detail="Clear the name to see every workflow"
            />
          )}
        </div>
      ) : null}
    </CommandListPopover>
  );
}
