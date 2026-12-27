import { useState, type KeyboardEvent, type ReactNode } from "react";

import type { EnvironmentRow } from "@ai-sidekicks/contracts/machine/settings";
import { ChangedFromDefaultMark } from "../../components/ChangedFromDefaultMark.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import type { SettingsControl } from "../../types.js";

/** Machine and project rows share the same editor. Only the service decides which names it accepts. */
export function EnvironmentRows(props: {
  readonly control: SettingsControl;
  readonly rows: readonly EnvironmentRow[];
  readonly inherited?: readonly EnvironmentRow[];
  readonly pending: boolean;
  readonly onChange: (rows: EnvironmentRow[]) => void;
}): ReactNode {
  const { control, inherited, rows, pending, onChange } = props;
  return (
    <div className="meridian-settings-projects__fields" {...settingsControlAnchor(control)}>
      <div>
        {control.label}{" "}
        {rows.length === 0 ? null : (
          <ChangedFromDefaultMark defaultDescription="No rows by default" />
        )}
        <p className="meridian-settings-page__row-description">{control.hint}</p>
      </div>
      {rows.length === 0 ? (
        <span className="meridian-settings-page__aside">
          {inherited === undefined
            ? "Nothing yet. Rows here are passed to every process the app starts."
            : "Nothing yet. Rows here are passed to every process this project’s sessions start."}
        </span>
      ) : null}
      {rows.map((row, index) => (
        <Variable
          key={JSON.stringify([index, row.name, row.value])}
          row={row}
          pending={pending}
          overrides={inherited?.some((entry) => entry.name === row.name) === true}
          onChange={(changed) => {
            const next = rows.slice();
            if (changed === undefined) next.splice(index, 1);
            else next[index] = changed;
            onChange(next);
          }}
        />
      ))}
      <Variable
        key="new"
        pending={pending}
        onChange={(entry) => {
          if (entry !== undefined) onChange([...rows, entry]);
        }}
      />
    </div>
  );
}

function Variable(props: {
  readonly row?: EnvironmentRow;
  readonly overrides?: boolean;
  readonly pending: boolean;
  readonly onChange: (entry: EnvironmentRow | undefined) => void;
}): ReactNode {
  const { row, pending, onChange } = props;
  const [draft, setDraft] = useState<EnvironmentRow>();
  const { name, value } = draft ?? row ?? { name: "", value: "" };
  const apply = (): void => {
    if (pending || !draft || (!row && name === "")) return;
    setDraft(undefined);
    if (row?.name !== name || row.value !== value) onChange(draft);
  };
  const onKeyDown = (event: KeyboardEvent<HTMLInputElement>): void => {
    if (event.nativeEvent.isComposing) return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      setDraft(undefined);
    } else if (event.key === "Enter") {
      event.preventDefault();
      apply();
    }
  };
  return (
    <form
      className="meridian-settings-projects__line"
      onSubmit={(event) => {
        event.preventDefault();
        apply();
      }}
      onBlur={(event) => {
        // Moving from name to value or to the row's own button is still the same edit.
        if (!event.currentTarget.contains(event.relatedTarget)) apply();
      }}
    >
      <input
        className="meridian-form__input meridian-form__input--wire"
        aria-label="Name"
        placeholder="Name"
        value={name}
        disabled={pending}
        onChange={(event) => setDraft({ name: event.currentTarget.value, value })}
        onKeyDown={onKeyDown}
      />
      <input
        className="meridian-form__input meridian-form__input--wire"
        aria-label="Value"
        placeholder="Value"
        value={value}
        disabled={pending}
        onChange={(event) => setDraft({ name, value: event.currentTarget.value })}
        onKeyDown={onKeyDown}
      />
      {props.overrides === true ? (
        <span className="meridian-settings-page__aside">Overrides Every project</span>
      ) : null}
      {row === undefined ? (
        <button type="submit" className="meridian-clickable-word" disabled={pending || name === ""}>
          Add
        </button>
      ) : (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={pending}
          onClick={() => {
            setDraft(undefined);
            onChange(undefined);
          }}
        >
          Remove
        </button>
      )}
    </form>
  );
}
