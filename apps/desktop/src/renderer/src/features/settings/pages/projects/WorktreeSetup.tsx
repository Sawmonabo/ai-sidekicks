import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { projectSetupControl } from "./controls.js";
import { useState, type ReactNode } from "react";

import type { ProjectListEntry, ProjectSetup } from "@ai-sidekicks/contracts/project";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useRowEdit } from "../../hooks/useRowEdit.js";

/** Only Save writes the draft, so an arriving project list cannot overwrite an unfinished edit. */
export function WorktreeSetup(props: {
  readonly bridge: PlatformBridge;
  readonly project: ProjectListEntry;
}): ReactNode {
  const control = projectSetupControl(props.project);
  const { setup, projectId } = props.project;
  const { submit, pending, refusal, clear } = useRowEdit();
  const [draft, setDraft] = useState<ProjectSetup>();
  const current = draft ?? setup;
  const change = (next: ProjectSetup): void => {
    clear();
    setDraft(
      next.timeLimitSeconds === setup.timeLimitSeconds &&
        JSON.stringify(next.filesToCopy) === JSON.stringify(setup.filesToCopy) &&
        JSON.stringify(next.commands) === JSON.stringify(setup.commands)
        ? undefined
        : next,
    );
  };
  const canSave =
    draft !== undefined &&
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
        title="Files to copy"
        prompt="Add a file to copy"
        items={current.filesToCopy}
        pending={pending}
        onChange={(filesToCopy) => change({ ...current, filesToCopy })}
      />
      <Steps
        title="Commands to run, in order"
        prompt="Add a command"
        items={current.commands}
        pending={pending}
        onChange={(commands) => change({ ...current, commands })}
      />
      <label className="meridian-settings-projects__line">
        Give up after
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
      {draft === undefined ? null : (
        <span className="meridian-settings-page__aside">
          Unsaved changes. Nothing is written until Save is pressed.
        </span>
      )}
      <div className="meridian-settings-page__actions">
        <button
          type="button"
          className="meridian-action-button meridian-settings-page__action"
          disabled={!canSave}
          onClick={() =>
            submit(
              () => callDaemon(props.bridge, "project.setup.update", { projectId, setup: current }),
              () => setDraft(undefined),
            )
          }
        >
          Save
        </button>
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending || draft === undefined}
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

function Steps(props: {
  readonly title: string;
  readonly items: readonly string[];
  readonly prompt: string;
  readonly pending: boolean;
  readonly onChange: (next: string[]) => void;
}): ReactNode {
  const [value, setValue] = useState("");
  const { title, items, prompt, pending, onChange } = props;
  return (
    <div className="meridian-settings-projects__fields">
      <span>{title}</span>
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
