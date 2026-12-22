import { useState, type ReactNode } from "react";

import type { EnvironmentRow } from "@ai-sidekicks/contracts/machine/settings";
import { ChangedFromDefaultMark } from "../../components/ChangedFromDefaultMark.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { PROJECT_CONTROLS } from "./controls.js";

/** Machine and project rows share the same editor. Only the service decides which names it accepts. */
export function EnvironmentRows(props: {
  readonly rows: readonly EnvironmentRow[];
  readonly inherited?: readonly EnvironmentRow[];
  readonly pending: boolean;
  readonly onChange: (rows: EnvironmentRow[]) => void;
}): ReactNode {
  const { inherited, rows, pending, onChange } = props;
  const { environment } = PROJECT_CONTROLS;
  return (
    <div
      className="meridian-settings-projects__fields"
      {...(inherited === undefined ? settingsControlAnchor(environment) : {})}
    >
      <div>
        {environment.label}{" "}
        {rows.length === 0 ? null : (
          <ChangedFromDefaultMark defaultDescription="No rows by default" />
        )}
        <p className="meridian-settings-page__row-description">
          {inherited === undefined
            ? environment.hint
            : "Passed to every process this project’s sessions start. A name here wins over the same name in Every project."}
        </p>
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
          key={JSON.stringify([index, row.name, row.value, pending])}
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
        key={pending ? "adding" : "new"}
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
  const [name, setName] = useState(row?.name ?? "");
  const [value, setValue] = useState(row?.value ?? "");
  const apply = (): void => {
    if (!pending && (row?.name !== name || row.value !== value)) onChange({ name, value });
  };
  return (
    <form
      className="meridian-settings-projects__line"
      onSubmit={(event) => {
        event.preventDefault();
        apply();
      }}
      onBlur={(event) => {
        if (row !== undefined && !event.currentTarget.contains(event.relatedTarget)) apply();
      }}
    >
      <input
        className="meridian-form__input meridian-form__input--wire"
        aria-label="Name"
        placeholder="Name"
        value={name}
        disabled={pending}
        onChange={(event) => setName(event.currentTarget.value)}
      />
      <input
        className="meridian-form__input meridian-form__input--wire"
        aria-label="Value"
        placeholder="Value"
        value={value}
        disabled={pending}
        onChange={(event) => setValue(event.currentTarget.value)}
      />
      {props.overrides === true ? (
        <span className="meridian-settings-page__aside">Overrides Every project</span>
      ) : null}
      {row === undefined ? (
        <button type="submit" className="meridian-clickable-word" disabled={pending || name === ""}>
          Add
        </button>
      ) : (
        <>
          <button type="submit" hidden>
            Apply
          </button>
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => onChange(undefined)}
          >
            Remove
          </button>
        </>
      )}
    </form>
  );
}
