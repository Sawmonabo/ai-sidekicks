import { useId, useState, type ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { DaemonConnection } from "#shared/daemon/status-topic.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { RUNTIME_CONTROLS } from "./controls.js";
import { useWorkflowPort } from "./hooks/useWorkflowPort.js";

/** Edits the loopback port shared by webhook triggers and reports the actual bind result. */
export function WorkflowPort({ connection }: { readonly connection: DaemonConnection }): ReactNode {
  const { listener, refusal, isSaving, save, refresh } = useWorkflowPort(connection);
  const [draft, setDraft] = useState<string>();
  const [isInvalid, setIsInvalid] = useState(false);
  const help = useId();
  const control = RUNTIME_CONTROLS.workflowPort;
  const message = isInvalid
    ? "That is not a port number."
    : listener?.state === "portTaken"
      ? `Port ${listener.port} is already taken, so nothing is listening. Pick another port.`
      : undefined;

  return (
    <section className="meridian-settings-page__block" {...settingsControlAnchor(control)}>
      <label className="meridian-form__field">
        <span className="meridian-form__label">{control.label}</span>
        <span id={help} className="meridian-settings-page__aside">
          A workflow started by a web request listens here. Changing the port changes every one of
          those addresses.
        </span>
        <input
          className="meridian-form__input"
          type="number"
          inputMode="numeric"
          aria-describedby={help}
          aria-invalid={isInvalid}
          min={1}
          max={65535}
          step={1}
          required
          disabled={listener === undefined || isSaving}
          value={draft ?? listener?.port ?? ""}
          onChange={(event) => {
            setDraft(event.currentTarget.value);
            setIsInvalid(false);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter") {
              event.preventDefault();
              event.currentTarget.blur();
            } else if (event.key === "Escape") {
              event.preventDefault();
              setDraft(undefined);
              setIsInvalid(false);
            }
          }}
          onBlur={(event) => {
            if (draft === undefined || isSaving) return;
            const field = event.currentTarget;
            if (!field.validity.valid) {
              setIsInvalid(true);
              return;
            }
            if (field.valueAsNumber !== listener?.port) void save(field.valueAsNumber);
            setDraft(undefined);
          }}
        />
      </label>
      {message === undefined ? null : (
        <AnnouncedLine element="p" words={message} politeness="assertive" />
      )}
      {refusal === undefined ? null : (
        <InlineRefusal
          code={refusal.code}
          detail={refusal.detail}
          onTryAgain={listener === undefined ? refresh : undefined}
        />
      )}
    </section>
  );
}
