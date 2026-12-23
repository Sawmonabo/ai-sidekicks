import { useLayoutEffect, useRef, useState } from "react";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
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
  const { bridge, frameStore, setEdit } = useSessionActions();
  const input = useRef<HTMLInputElement>(null);
  const [isSaving, setSaving] = useState(false);
  const [refusal, setRefusal] = useState<ExtendedRefusal>();
  function dismiss(): void {
    setEdit((current) => (current === edit ? undefined : current));
  }
  useLayoutEffect(() => {
    input.current?.focus();
    input.current?.select();
  }, []);
  async function save(name: string): Promise<void> {
    if (isSaving || (edit.kind !== "rename" && !name)) {
      return;
    }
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
    setSaving(false);
    if (reply.status === "refused") {
      if (input.current === null) frameStore.raiseRefusalBanner(reply.refusal);
      else setRefusal(reply.refusal);
      return;
    }
    dismiss();
  }
  return (
    <>
      <input
        className="meridian-form__input"
        aria-label={edit.kind === "rename" ? "Session name" : "Group name"}
        ref={input}
        readOnly={isSaving}
        defaultValue={initialName}
        onBlur={() => {
          if (!isSaving) dismiss();
        }}
        onChange={() => setRefusal(undefined)}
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
      {refusal === undefined ? null : <InlineRefusal {...refusal} isQuiet />}
    </>
  );
}

type NameEdit = Exclude<SessionEdit, { kind: "convert" }>;
