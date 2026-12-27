import { refusedActWords } from "#renderer/lib/code-words.js";
import { useState } from "react";
import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** File operations always send the main process's chooser token. */
export interface WorkflowFiles {
  readonly busy: boolean;
  readonly failure: string | undefined;
  readonly importWorkflow: (() => void) | undefined;
  readonly exportWorkflow:
    | ((id: WorkflowDefinitionId, name: string, version?: number) => void)
    | undefined;
}

/** Import opens the newly saved workflow. Export always uses the saved version. */
export function useWorkflowFiles(
  bridge: PlatformBridge,
  onImport: (id: WorkflowDefinitionId) => void,
): WorkflowFiles {
  const [failure, setFailure] = useState<string>();
  const [busy, setBusy] = useState(false);
  const { showOpenDialog, showSaveDialog } = bridge.native;
  function transfer(title: string, action: () => Promise<void>): void {
    if (busy) return;
    setBusy(true);
    setFailure(undefined);
    void action()
      .catch((error: unknown) => {
        setFailure(refusedActWords(title, coerceToRefusal(error, "workflows")));
      })
      .finally(() => {
        setBusy(false);
      });
  }
  return {
    busy,
    failure,
    importWorkflow:
      showOpenDialog &&
      (() => {
        transfer("import this workflow", async () => {
          const picked = await showOpenDialog({ purpose: "importFile" });
          const file = picked.refs[0];
          if (file === undefined) return;
          const created = unwrapDaemonReply(
            await callDaemon(bridge, "workflow.definition.import", { filePath: file.ref }),
          );
          onImport(created.definitionId);
        });
      }),
    exportWorkflow:
      showSaveDialog &&
      ((definitionId, name, version) => {
        transfer("export this workflow", async () => {
          const chosen = await showSaveDialog({
            suggestedName: `${name.replaceAll(/[\\/]/gu, "-")}.json`,
          });
          if (chosen === null) return;
          unwrapDaemonReply(
            await callDaemon(bridge, "workflow.definition.export", {
              definitionId,
              ...(version === undefined ? {} : { version }),
              filePath: chosen.ref,
              includeLayout: true,
            }),
          );
        });
      }),
  };
}
