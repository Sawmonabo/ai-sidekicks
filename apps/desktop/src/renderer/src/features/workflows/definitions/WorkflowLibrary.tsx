import { Fragment, useMemo, useState } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { ActionButton } from "../components/ActionButton.js";
import type { WorkflowsScreenHold } from "../hooks/useWorkflowsScreen.js";
import { DefinitionListItem } from "./components/DefinitionListItem.js";
import { useDefinitionWindow } from "./hooks/useDefinitionWindow.js";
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
  const { definitions = [], sources, refreshDefinitions, namingRefusal } = screen;
  const [search, setSearch] = useState("");
  const [enabled, setEnabled] = useState(false);
  const [scheduled, setScheduled] = useState(false);
  const [failed, setFailed] = useState(false);
  const [selectedTag, setSelectedTag] = useState<string>();
  const [column, setColumn] = useState<(typeof WORKFLOW_COLUMNS)[number]>("Updated");
  const [ascending, setAscending] = useState(false);
  const allTags = useMemo(
    () => [...new Set(definitions.flatMap((row) => row.tags))].sort(),
    [definitions],
  );
  const term = search.trim().toLowerCase();
  const shown = useMemo(
    () =>
      definitions
        .filter(
          (row) =>
            (!enabled || row.enabled) &&
            (!scheduled || row.schedule !== undefined) &&
            (!failed || row.lastTerminalRunFailed) &&
            (selectedTag === undefined || row.tags.includes(selectedTag)) &&
            (term === "" ||
              row.name.toLowerCase().includes(term) ||
              row.tags.some((tag) => tag.toLowerCase().includes(term))),
        )
        .sort(
          (a, b) =>
            compareDefinitions(a, b, column) * (ascending ? 1 : -1) || a.name.localeCompare(b.name),
        ),
    [definitions, enabled, scheduled, failed, selectedTag, term, column, ascending],
  );
  const { scrollbar, rows, now, hold, measure } = useDefinitionWindow(shown, sources.clock);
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
  if (namingRefusal.definitions !== undefined)
    return <InlineRefusal {...namingRefusal.definitions} />;
  if (screen.definitions === undefined)
    return <LoadingNotice clock={sources.clock} title="Loading workflows…" />;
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
    ...(selectedTag === undefined ? [] : [selectedTag]),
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
            aria-pressed={selectedTag === tag}
            onClick={() => {
              setSelectedTag(selectedTag === tag ? undefined : tag);
            }}
          >
            {tag}
          </ActionButton>
        ))}
        <span className="meridian-workflow-spacer" />
        {files.importWorkflow && (
          <ActionButton disabled={files.busy} onClick={files.importWorkflow}>
            Import…
          </ActionButton>
        )}
        {create}
      </div>
      {shown.length === 0 ? (
        <section className="meridian-workflow-empty">
          <p>
            No workflow matches{term.length > 0 ? ` “${search.trim()}”` : ""}
            {filters.length > 0 ? ` with ${filters.join(", ")}` : ""}
          </p>
          <ActionButton
            onClick={() => {
              setSearch("");
              setSelectedTag(undefined);
              setEnabled(false);
              setScheduled(false);
              setFailed(false);
            }}
          >
            Clear filters
          </ActionButton>
        </section>
      ) : (
        <div ref={scrollbar} className="meridian-workflow-library">
          <table
            aria-label="Saved workflows"
            className="meridian-workflow-table"
            aria-rowcount={shown.length + 1}
          >
            <thead>
              <tr ref={measure} {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: 0 }} aria-rowindex={1}>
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
              {rows.map(({ definition, index, gap }) => (
                <Fragment key={definition.id}>
                  {gap > 0 && (
                    <tr aria-hidden="true">
                      <td colSpan={WORKFLOW_COLUMNS.length + 1} style={{ blockSize: gap }} />
                    </tr>
                  )}
                  <StandingContent>
                    <DefinitionListItem
                      index={index}
                      measure={measure}
                      hold={hold}
                      definition={definition}
                      definitions={definitions}
                      bridge={sources.bridge}
                      now={now}
                      openRun={screen.openRun}
                      refresh={refreshDefinitions}
                      edit={edit}
                      files={files}
                    />
                  </StandingContent>
                </Fragment>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </>
  );
}
