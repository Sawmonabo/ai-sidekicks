import { useState } from "react";

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useWorkflowListener } from "#renderer/services/daemon/hooks/useWorkflowListener.js";
import type { RuntimeConfig } from "./useRuntimeResource.js";

/** Keep the field's draft and refusal local. Read the actual bind after a successful save. */
export function useWorkflowPort(config: RuntimeConfig) {
  const [revision, setRevision] = useState(0);
  const [draft, setDraft] = useState<string>();
  const [isInvalid, setIsInvalid] = useState(false);
  const [failure, setFailure] = useState<{ refusal: Refusal; port: number }>();
  const status = useWorkflowListener(revision);
  const disabled = !config.value || config.pending !== undefined || !status.listener;

  function edit(value?: string): void {
    setDraft(value);
    setIsInvalid(false);
    setFailure(undefined);
  }

  async function save(port: number): Promise<void> {
    if (disabled) return;
    if (port === status.listener?.port && status.listener.state === "listening") {
      edit();
      return;
    }
    setFailure(undefined);
    const saved = await config.save({ workflowListenerPort: port }, (refusal) => {
      setDraft(undefined);
      setFailure({ refusal, port });
    });
    if (saved) {
      setRevision((current) => current + 1);
      edit();
    }
  }

  function commit(field: HTMLInputElement): void {
    if (!field.validity.valid || !/^\d+$/.test(field.value)) {
      setIsInvalid(true);
      return;
    }
    void save(field.valueAsNumber);
  }

  return {
    status,
    disabled,
    failure: failure?.refusal,
    retrySave: failure && !disabled ? () => void save(failure.port) : undefined,
    isInvalid,
    draft,
    edit,
    commit,
    value: draft ?? status.listener?.port ?? config.value?.workflowListenerPort ?? "",
  };
}
