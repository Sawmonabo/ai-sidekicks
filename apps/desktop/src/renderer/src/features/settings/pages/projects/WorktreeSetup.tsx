import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import type { ActiveProjectControls } from "./controls.js";
import type { SettingsControl } from "../../types.js";
import { useState, type ReactNode } from "react";

import type { ProjectListEntry, ProjectSetup } from "@ai-sidekicks/contracts/project";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";

/** Only Save writes the draft, so an arriving project list cannot overwrite an unfinished edit. */
export function WorktreeSetup(props: {
  readonly controls: ActiveProjectControls;
  readonly isCurrent: () => boolean;
  readonly bridge: PlatformBridge;
  readonly project: ProjectListEntry;
}): ReactNode {
  const { setup: control, files, commands, timeout } = props.controls;
  const { setup, projectId } = props.project;
  const { submit, pending, refusal, clear } = useRowEdit();
  const [draft, setDraft] = useState<{ original: ProjectSetup; edit: ProjectSetup }>();
  const current = draft?.edit ?? setup;
  if (draft && sameSetup(draft.edit, setup)) setDraft(undefined);
  const changed = draft !== undefined;
  const conflict = changed && !sameSetup(draft.original, setup);
  const change = (next: ProjectSetup): void => {
    clear();
    setDraft(
      sameSetup(next, setup) ? undefined : { original: draft?.original ?? setup, edit: next },
    );
  };
  const canSave =
    changed &&
    props.isCurrent() &&
    !pending &&
    (current.timeLimitSeconds === undefined ||
      (current.timeLimitSeconds > 0 && Number.isInteger(current.timeLimitSeconds)));
  return (
    <section className="meridian-settings-projects__fields" {...settingsControlAnchor(control)}>
      <div>
        <h4 className="meridian-settings-page__section-head">{control.label}</h4>
        <p className="meridian-settings-page__row-description">{control.hint}</p>
      </div>
      <Steps
        control={files}
        prompt="Add a file to copy"
        items={current.filesToCopy}
        pending={pending}
        onChange={(filesToCopy) => change({ ...current, filesToCopy })}
      />
      <Steps
        control={commands}
        prompt="Add a command"
        items={current.commands}
        pending={pending}
        onChange={(commands) => change({ ...current, commands })}
      />
      <label className="meridian-settings-projects__line" {...settingsControlAnchor(timeout)}>
        {timeout.label}
        <input
          type="number"
          min={1}
          step={1}
          className="meridian-form__input"
          value={current.timeLimitSeconds ?? ""}
          disabled={pending}
          onChange={(event) => {
            const { value, valueAsNumber } = event.currentTarget;
            const { filesToCopy, commands } = current;
            change(
              value === ""
                ? { filesToCopy, commands }
                : { ...current, timeLimitSeconds: valueAsNumber },
            );
          }}
        />
        seconds
      </label>
      {!changed ? null : (
        <span className="meridian-settings-page__aside">
          {conflict ? "Setup changed elsewhere · Revert to load it" : "Unsaved changes"}
        </span>
      )}
      <div className="meridian-settings-page__actions">
        <button
          type="button"
          className="meridian-action-button meridian-settings-page__action"
          disabled={!canSave}
          onClick={() => {
            if (!canSave || !props.isCurrent()) return;
            submit(
              () => callDaemon(props.bridge, "project.setup.update", { projectId, setup: current }),
              () => setDraft(undefined),
            );
          }}
        >
          {conflict ? "Replace setup" : "Save"}
        </button>
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending || !changed}
          onClick={() => {
            clear();
            setDraft(undefined);
          }}
        >
          Revert
        </button>
      </div>
      {refusal === undefined ? null : (
        <InlineRefusal code={refusal.code} detail={refusal.detail} isQuiet attempt={refusal} />
      )}
    </section>
  );
}

function sameSetup(left: ProjectSetup, right: ProjectSetup): boolean {
  return (
    left.timeLimitSeconds === right.timeLimitSeconds &&
    JSON.stringify(left.filesToCopy) === JSON.stringify(right.filesToCopy) &&
    JSON.stringify(left.commands) === JSON.stringify(right.commands)
  );
}

function Steps(props: {
  readonly control: SettingsControl;
  readonly items: readonly string[];
  readonly prompt: string;
  readonly pending: boolean;
  readonly onChange: (next: string[]) => void;
}): ReactNode {
  const [value, setValue] = useState("");
  const { control, items, prompt, pending, onChange } = props;
  return (
    <div className="meridian-settings-projects__fields" {...settingsControlAnchor(control)}>
      <span>{control.label}</span>
      {items.length === 0 ? (
        <span className="meridian-settings-page__aside">Nothing yet.</span>
      ) : null}
      {items.map((item, index) => (
        <div className="meridian-settings-projects__line" key={index}>
          <WireFigure value={item} />
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => onChange(items.filter((_item, position) => position !== index))}
          >
            Remove
          </button>
        </div>
      ))}
      <form
        className="meridian-settings-projects__line"
        onSubmit={(event) => {
          event.preventDefault();
          if (pending || value === "") return;
          onChange([...items, value]);
          setValue("");
        }}
      >
        <input
          className="meridian-form__input meridian-form__input--wire"
          aria-label={prompt}
          placeholder={prompt}
          value={value}
          disabled={pending}
          onChange={(event) => setValue(event.currentTarget.value)}
        />
        <button
          type="submit"
          className="meridian-clickable-word"
          disabled={pending || value === ""}
        >
          Add
        </button>
      </form>
    </div>
  );
}
