import { refusedActWords } from "#renderer/lib/code-words.js";
import { useContext, useState } from "react";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { announceWorkflowSave } from "../../components/PackageWarnings.js";
import { WorkflowServiceReadyContext } from "../../service-ready.js";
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
  const announce = useAnnounce();
  const ready = useContext(WorkflowServiceReadyContext);
  const chooser = useReadScope(bridge, ready ? "chooser" : undefined);
  const { showOpenDialog, showSaveDialog } = bridge.native;
  function transfer(title: string, action: (isCurrent: () => boolean) => Promise<void>): void {
    if (!ready || busy || chooser.isAbandoned) return;
    const round = chooser.openRound();
    const connection = bridge.transportReconnect.connection;
    setBusy(true);
    setFailure(undefined);
    const isCurrent = () => round.isCurrent && connection === bridge.transportReconnect.connection;
    void action(isCurrent)
      .catch((error: unknown) => {
        if (!isCurrent()) return;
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
        transfer("import this workflow", async (isCurrent) => {
          const picked = await showOpenDialog({ purpose: "importFile" });
          const file = picked.refs[0];
          if (file === undefined || !isCurrent()) return;
          const created = unwrapDaemonReply(
            await callDaemon(bridge, "workflow.definition.import", { filePath: file.ref }),
          );
          if (!isCurrent()) return;
          announceWorkflowSave(announce, created);
          onImport(created.definitionId);
        });
      }),
    exportWorkflow:
      showSaveDialog &&
      ((definitionId, name, version) => {
        transfer("export this workflow", async (isCurrent) => {
          const chosen = await showSaveDialog({
            suggestedName: `${name.replaceAll(/[\\/]/gu, "-")}.json`,
          });
          if (chosen === null || !isCurrent()) return;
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
