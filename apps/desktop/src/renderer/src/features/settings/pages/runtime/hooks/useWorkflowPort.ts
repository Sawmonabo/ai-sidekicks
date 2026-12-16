import { useState } from "react";
import type { WorkflowWebhookListenerReadResponse } from "@ai-sidekicks/contracts/workflow/definition/builder";

import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { DaemonConnection } from "#shared/daemon/status-topic.js";

/** The editor reads the actual listener and keeps a failed change alongside it. */
export interface WorkflowPortView {
  readonly listener: WorkflowWebhookListenerReadResponse | undefined;
  readonly refusal: Refusal | undefined;
  readonly isSaving: boolean;
  readonly save: (port: number) => Promise<void>;
  readonly refresh: () => void;
}

/** The saved webhook port and the outcome of binding it, refreshed after a change or reconnect. */
export function useWorkflowPort(connection: DaemonConnection): WorkflowPortView {
  const bridge = usePlatformBridge();
  const [revision, setRevision] = useState(0);
  const [isSaving, setIsSaving] = useState(false);
  const [failure, setFailure] = useState<Refusal>();
  const { value } = useSubjectRead<
    DaemonReply<WorkflowWebhookListenerReadResponse>,
    DaemonReply<WorkflowWebhookListenerReadResponse> | undefined
  >(
    bridge,
    connection.kind,
    (_, signal) => callDaemon(bridge, "workflow.webhookListener.read", {}, { signal }),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );

  function refresh(): void {
    setRevision((current) => current + 1);
  }

  async function save(port: number): Promise<void> {
    setIsSaving(true);
    const answer = await callDaemon(bridge, "daemon.config.update", { workflowListenerPort: port });
    setIsSaving(false);
    if (answer.status === "refused") {
      setFailure(answer.refusal);
    } else {
      setFailure(undefined);
      refresh();
    }
  }

  return {
    listener: value?.status === "served" ? value.value : undefined,
    refusal: failure ?? (value?.status === "refused" ? value.refusal : undefined),
    isSaving,
    save,
    refresh,
  };
}
