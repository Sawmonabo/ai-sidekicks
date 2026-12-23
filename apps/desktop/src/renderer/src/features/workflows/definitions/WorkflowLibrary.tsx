import { refusedActWords } from "#renderer/lib/code-words.js";
import { useState } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import { ActionButton } from "../components/ActionButton.js";
import type { WorkflowsScreenHold } from "../hooks/useWorkflowsScreen.js";
import { DefinitionListItem } from "./components/DefinitionListItem.js";
import type { WorkflowFiles } from "./hooks/useWorkflowFiles.js";
import { WORKFLOW_COLUMNS, compareDefinitions } from "./rows.js";

/** All saved definitions. Filtering and sorting apply over the entire cursor-paged answer. */
export function WorkflowLibrary(props: {
  readonly screen: WorkflowsScreenHold;
  readonly edit: (id?: string) => void;
  readonly ask: (() => void) | undefined;
  readonly files: WorkflowFiles;
}): React.JSX.Element {
  const { screen, files, edit } = props;
  const { definitionsState: state, definitions, sources, refreshDefinitions } = screen;
  const [search, setSearch] = useState("");
  const [enabled, setEnabled] = useState(false);
  const [scheduled, setScheduled] = useState(false);
  const [failed, setFailed] = useState(false);
  const [tags, setTags] = useState<string[]>([]);
  const [column, setColumn] = useState<(typeof WORKFLOW_COLUMNS)[number]>("Updated");
  const [ascending, setAscending] = useState(false);
  const allTags = [...new Set(definitions.flatMap((row) => row.tags))].sort();
  const term = search.trim().toLowerCase();
  const shown = definitions
    .filter(
      (row) =>
        (!enabled || row.enabled) &&
        (!scheduled || row.schedule !== undefined) &&
        (!failed || row.lastRun?.status === "failed" || row.lastRun?.status === "crashed") &&
        tags.every((tag) => row.tags.includes(tag)) &&
        [row.name, ...row.tags].some((text) => text.toLowerCase().includes(term)),
    )
    .sort(
      (a, b) =>
        compareDefinitions(a, b, column) * (ascending ? 1 : -1) || a.name.localeCompare(b.name),
    );
  const now = useRelativeTimesNow(
    sources.clock,
    shown.flatMap((row) =>
      row.lastRun === undefined ? [row.updatedAt] : [row.updatedAt, row.lastRun.startedAt],
    ),
  );
  const create = (
    <ActionButton
      className="meridian-workflow-create"
      tone="primary"
      size={definitions.length === 0 ? "regular" : "small"}
      onClick={() => {
        edit();
      }}
    >
      New workflow
    </ActionButton>
  );
  if (state.kind === "not-loaded")
    return <LoadingNotice clock={sources.clock} title="Loading workflows…" />;
  if (state.kind === "failed")
    return (
      <div role="alert">
        {refusedActWords("load workflows", state.refusal)}{" "}
        <TryAgainButton onPress={refreshDefinitions} />
      </div>
    );
  if (definitions.length === 0)
    return (
      <section className="meridian-workflow-empty">
        <h2>No workflows yet</h2>
        <p>A workflow is a set of steps that runs on a schedule, a webhook or a command</p>
        <div className="meridian-workflow-line">
          {create}
          {props.ask !== undefined && (
            <ActionButton size="regular" onClick={props.ask}>
              Ask a sidekick to build one
            </ActionButton>
          )}
        </div>
      </section>
    );
  const filters = [
    ...(enabled ? ["Enabled on"] : []),
    ...(scheduled ? ["Has schedule on"] : []),
    ...(failed ? ["Failed last run on"] : []),
    ...tags,
  ];
  return (
    <>
      <div className="meridian-workflow-line">
        <input
          type="search"
          placeholder="Search workflows"
          aria-label="Search workflows"
          value={search}
          onChange={(event) => {
            setSearch(event.target.value);
          }}
        />
        <ActionButton
          aria-pressed={enabled}
          onClick={() => {
            setEnabled(!enabled);
          }}
        >
          Enabled
        </ActionButton>
        <ActionButton
          aria-pressed={scheduled}
          onClick={() => {
            setScheduled(!scheduled);
          }}
        >
          Has schedule
        </ActionButton>
        <ActionButton
          aria-pressed={failed}
          onClick={() => {
            setFailed(!failed);
          }}
        >
          Failed last run
        </ActionButton>
        {allTags.map((tag) => (
          <ActionButton
            key={tag}
            aria-pressed={tags.includes(tag)}
            onClick={() => {
              setTags(tags.includes(tag) ? tags.filter((value) => value !== tag) : [...tags, tag]);
            }}
          >
            {tag}
          </ActionButton>
        ))}
        <span className="meridian-workflow-spacer" />
        <ActionButton disabled={files.busy} onClick={files.importWorkflow}>
          Import…
        </ActionButton>
        {create}
      </div>
      {shown.length === 0 ? (
        <section className="meridian-workflow-empty">
          <p>
            No workflow matches{term.length > 0 ? ` “${search.trim()}”` : ""}
            {filters.length > 0 ? ` with ${filters.join(", ")}` : ""}.
          </p>
          <ActionButton
            onClick={() => {
              setSearch("");
              setTags([]);
              setEnabled(false);
              setScheduled(false);
              setFailed(false);
            }}
          >
            Clear filters
          </ActionButton>
        </section>
      ) : (
        <table aria-label="Saved workflows" className="meridian-workflow-table">
          <thead>
            <tr>
              {WORKFLOW_COLUMNS.map((label) => (
                <th
                  key={label}
                  scope="col"
                  aria-sort={label !== column ? "none" : ascending ? "ascending" : "descending"}
                >
                  <button
                    className="meridian-definition-row__open"
                    type="button"
                    onClick={() => {
                      setAscending(label !== column || !ascending);
                      setColumn(label);
                    }}
                  >
                    {label}
                    {column !== label ? "" : ascending ? " ↑" : " ↓"}
                  </button>
                </th>
              ))}
              <th scope="col">Actions</th>
            </tr>
          </thead>
          <tbody>
            {shown.map((row) => (
              <DefinitionListItem
                key={row.id}
                definition={row}
                definitions={definitions}
                bridge={sources.bridge}
                now={now}
                openRun={screen.openRun}
                refresh={refreshDefinitions}
                edit={edit}
                files={files}
              />
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}
