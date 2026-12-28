import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { readPort } from "#renderer/lib/port.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useState } from "react";

import { useWorkflowListener } from "#renderer/services/daemon/hooks/useWorkflowListener.js";
import { useRuntimeSetting, type RuntimeConfig } from "./useRuntimeResource.js";

/** Keep the field's draft and refusal local. Read the actual bind after a successful save. */
export function useWorkflowPort(config: RuntimeConfig): {
  readonly status: ReturnType<typeof useWorkflowListener>;
  readonly disabled: boolean;
  readonly failure: Refusal | undefined;
  readonly retrySave: (() => void) | undefined;
  readonly isInvalid: boolean;
  readonly draft: string | undefined;
  readonly value: string | number;
  edit(value?: string): void;
  commit(field: HTMLInputElement): void;
} {
  const owner = useOwnerWindow();
  const [revision, setRevision] = useState(0);
  const [draft, setDraft] = useState<string>();
  const [isInvalid, setIsInvalid] = useState(false);
  const setting = useRuntimeSetting(config, "workflowListenerPort");
  const status = useWorkflowListener(revision);
  const disabled = !config.value || config.pending !== undefined || !status.listener;

  function edit(value?: string): void {
    setDraft(value);
    setIsInvalid(false);
    setting.discardRefusal?.();
  }

  async function save(port: number): Promise<void> {
    if (disabled) return;
    if (port === status.listener?.port && status.listener.state === "listening") {
      edit();
      return;
    }
    if (await pendingSaves.setting(setting.save({ workflowListenerPort: port }), Boolean, owner)) {
      setRevision((current) => current + 1);
      edit();
    }
  }

  function commit(field: HTMLInputElement): void {
    if (setting.failure) return;
    const port = readPort(field);
    if (port === undefined) {
      setIsInvalid(true);
      return;
    }
    void save(port);
  }

  const { failure } = setting;
  if (failure && draft !== undefined) setDraft(undefined);
  return {
    status,
    disabled,
    failure: failure?.refusal,
    retrySave:
      failure && !disabled ? () => void save(failure.change.workflowListenerPort) : undefined,
    isInvalid,
    draft,
    edit,
    commit,
    value: draft ?? status.listener?.port ?? config.value?.workflowListenerPort ?? "",
  };
}
