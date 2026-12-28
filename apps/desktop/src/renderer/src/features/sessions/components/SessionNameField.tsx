import { useLayoutEffect, useRef, useState } from "react";

import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useSessionActions, type SessionEdit } from "../hooks/useSessionActions.js";

/** One inline editor for the header, a session row or its group. An empty session name resets it. */
export function SessionNameField({
  edit,
  initialName,
}: {
  readonly edit: NameEdit;
  readonly initialName: string;
}): React.JSX.Element {
  const { bridge, frameStore, setEdit, canApplyEdit, isDirectoryCurrent } = useSessionActions();
  const input = useRef<HTMLInputElement>(null);
  const [isSaving, setSaving] = useState(false);
  const [invalid, setInvalid] = useState(false);
  const withdraw = useRef<(() => void) | undefined>(undefined);
  function dismiss(): void {
    setEdit((current) => (current === edit ? undefined : current));
  }
  useLayoutEffect(() => {
    input.current?.focus();
    input.current?.select();
  }, []);
  async function save(name: string): Promise<void> {
    if (isSaving || !canApplyEdit(edit) || (edit.kind !== "rename" && !name)) {
      return;
    }
    const sessionId =
      edit.kind === "rename"
        ? edit.sessionId
        : edit.kind === "newGroup"
          ? edit.row.sessionId
          : undefined;
    const groupId = edit.kind === "renameGroup" ? edit.groupId : undefined;
    const actions = frameStore.toasts.pendingActs(sessionId);
    const claim = actions.claim(frameStore, JSON.stringify([edit.kind, groupId]));
    if (!claim) return;
    const field = input.current;
    setSaving(true);
    const reply =
      edit.kind === "rename"
        ? await callDaemon(bridge, "session.rename", {
            sessionId: edit.sessionId,
            name: name || null,
          })
        : edit.kind === "newGroup"
          ? await callDaemon(bridge, "session.group.create", {
              sessionId: edit.row.sessionId,
              name,
            })
          : await callDaemon(bridge, "session.group.rename", { groupId: edit.groupId, name });
    if (!claim.isCurrent) return;
    claim.release();
    withdraw.current = frameStore.reportAct(
      NAME_ACTS[edit.kind],
      reply.status === "refused" ? reply.refusal : undefined,
      sessionId,
      groupId,
    );
    if (field && field === input.current) {
      setSaving(false);
      setInvalid(reply.status === "refused");
      if (reply.status === "served") dismiss();
    }
  }
  return (
    <input
      className="meridian-form__input"
      aria-invalid={invalid || undefined}
      aria-label={edit.kind === "rename" ? "Session name" : "Group name"}
      ref={input}
      readOnly={isSaving || !canApplyEdit(edit)}
      defaultValue={initialName}
      onBlur={() => {
        if (!isSaving && isDirectoryCurrent()) dismiss();
      }}
      onChange={() => {
        withdraw.current?.();
        withdraw.current = undefined;
        setInvalid(false);
      }}
      onKeyDown={(event) => {
        if (event.nativeEvent.isComposing || isSaving) return;
        if (event.key === "Escape" || event.key === "Enter") {
          event.preventDefault();
          event.stopPropagation();
          if (event.key === "Escape") dismiss();
          else void save(event.currentTarget.value.trim());
        }
      }}
    />
  );
}

type NameEdit = Exclude<SessionEdit, { kind: "convert" | "transfer" }>;

const NAME_ACTS: Readonly<Record<NameEdit["kind"], string>> = {
  rename: "rename session",
  renameGroup: "rename group",
  newGroup: "create group",
};
