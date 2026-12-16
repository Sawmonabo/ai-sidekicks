import { refusedActWords } from "#renderer/lib/code-words.js";
import { useMemo, useState } from "react";
import type {
  WorkflowItem,
  WorkflowPinnedItem,
} from "@ai-sidekicks/contracts/workflow/definition/item";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { readWorkflowPin } from "#renderer/services/workflow-input.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import { useStepPayloadRead } from "../../runs/page/step/hooks/useStepPayloadRead.js";
import { PayloadJson } from "../../runs/page/step/components/StepPayload/PayloadJson.js";
import { PayloadTable } from "../../runs/page/step/components/StepPayload/PayloadTable.js";
import { usePayloadJsonCopy } from "../../runs/page/step/components/StepPayload/hooks/usePayloadJsonCopy.js";
import { pinnedItemsOf } from "../../runs/page/step/pin.js";
import { EXPRESSION_FORMAT, type Inspection } from "./context.js";

/** The selected execution's data and any manual test data pinned over it. */
export function NodeData(props: DataProps): React.JSX.Element {
  const pin = props.inspection.editing.document.pinData?.[props.inspection.node.id];
  if (props.which === "Output" && pin !== undefined) return <Items {...props} items={pin} pinned />;
  if (props.step === undefined)
    return props.which === "Output" ? (
      <Items {...props} items={[]} pinned={false} />
    ) : (
      <p>Run this node to see its data.</p>
    );
  return <Recorded {...props} step={props.step} />;
}

interface DataProps {
  readonly inspection: Inspection;
  readonly which: "Input" | "Output" | "Schema";
  readonly step: WorkflowStep | undefined;
  readonly canPin: boolean;
}

function Recorded(props: DataProps & { readonly step: WorkflowStep }): React.JSX.Element {
  const { bridge, clock } = props.inspection.location.sources;
  const { read, readAgain } = useStepPayloadRead(
    bridge,
    props.step,
    props.which === "Output" ? "output" : "input",
  );
  if (read.kind === "reading") return <LoadingNotice title="Loading…" clock={clock} />;
  if (read.kind === "failed")
    return (
      <div role="alert">
        {refusedActWords("read step data", read.refusal)}
        <TryAgainButton onPress={readAgain} />
      </div>
    );
  return <Items {...props} items={read.items} pinned={false} />;
}

const PAGE_SIZE = 50;
function Items(
  props: DataProps & { readonly items: readonly WorkflowItem[]; readonly pinned: boolean },
): React.JSX.Element {
  const { items, inspection, which, step } = props;
  const { editing, node } = inspection;
  const { document, saved } = editing;
  const [mode, setMode] = useState<"Table" | "JSON" | "Schema">(
    which === "Schema" ? "Schema" : "Table",
  );
  const [search, setSearch] = useState("");
  const [page, setPage] = useState(0);
  const [item, setItem] = useState(0);
  const [source, setSource] = useState<string>();
  const [failure, setFailure] = useState<string>();
  const filtered = useMemo(
    () =>
      search === ""
        ? items
        : items.filter((item) => JSON.stringify(item).toLowerCase().includes(search.toLowerCase())),
    [items, search],
  );
  const current = filtered.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
  const copy = usePayloadJsonCopy(items, `${which} of ${node.name}`);
  function apply(next: WorkflowPinnedItem[] | null): void {
    const pinData = { ...document.pinData };
    if (next === null) delete pinData[node.id];
    else pinData[node.id] = next;
    const announcement = next === null ? "Unpinned output" : "Pinned output";
    if (saved === undefined) editing.change({ ...document, pinData }, announcement);
    else editing.metadata({ pinData }, announcement);
    setSource(undefined);
    setFailure(undefined);
  }
  const write = useWorkflowCall(
    (next: WorkflowPinnedItem[] | null) =>
      callDaemon(inspection.location.sources.bridge, "workflow.pinData.update", {
        definitionId: saved!.id,
        nodeId: node.id,
        items: next,
      }),
    (_result, next) => {
      apply(next);
    },
  );
  function pin(next: WorkflowPinnedItem[] | null): void {
    if (
      saved === undefined ||
      (!saved.document.nodes.some((row) => row.id === node.id) &&
        saved.document.trigger.id !== node.id)
    )
      apply(next);
    else write.take(next);
  }
  function save(): void {
    try {
      if (source === undefined) return;
      pin(readWorkflowPin(source));
    } catch (error: unknown) {
      setFailure(error instanceof Error ? error.message : "Enter valid JSON.");
    }
  }
  const pinnable = props.canPin ? pinnedItemsOf(items) : undefined;
  return (
    <>
      {props.pinned && (
        <div>
          Pinned test data{" "}
          <ActionButton
            onClick={() => {
              pin(null);
            }}
          >
            Unpin
          </ActionButton>
        </div>
      )}
      {step?.advisories?.map((advice) => (
        <small key={advice}>{advice}</small>
      ))}
      <div className="meridian-workflow-line">
        {formatCount(filtered.length)} items{" "}
        <CopyButton clipboardCopy={copy} label="Copy as JSON" />
      </div>
      <input
        type="search"
        placeholder="Search items"
        aria-label="Search items"
        value={search}
        onChange={(event) => {
          setSearch(event.target.value);
          setPage(0);
        }}
      />
      <div className="meridian-workflow-line">
        {(["Table", "JSON", "Schema"] as const).map((tab) => (
          <ActionButton
            key={tab}
            aria-pressed={mode === tab}
            onClick={() => {
              setMode(tab);
            }}
          >
            {tab}
          </ActionButton>
        ))}
      </div>
      {mode === "Table" ? (
        <PayloadTable items={current} label={which} />
      ) : mode === "JSON" ? (
        <PayloadJson items={current} label={which} />
      ) : (
        <>
          {current.length > 1 && (
            <label>
              Item{" "}
              <select
                value={current[item] === undefined ? 0 : item}
                onChange={(event) => {
                  setItem(Number(event.target.value));
                }}
              >
                {current.map((_, index) => (
                  <option key={index} value={index}>
                    {formatCount(page * PAGE_SIZE + index + 1)}
                  </option>
                ))}
              </select>
            </label>
          )}
          {current.length > 0 && (
            <Schema value={(current[item] ?? current[0])?.json} path="$json" depth={0} />
          )}
        </>
      )}
      {filtered.length > PAGE_SIZE && (
        <div className="meridian-workflow-line">
          <ActionButton
            disabled={page === 0}
            onClick={() => {
              setPage(page - 1);
            }}
          >
            Previous
          </ActionButton>
          <span>
            Page {page + 1} of {Math.ceil(filtered.length / PAGE_SIZE)}
          </span>
          <ActionButton
            disabled={(page + 1) * PAGE_SIZE >= filtered.length}
            onClick={() => {
              setPage(page + 1);
            }}
          >
            Next
          </ActionButton>
        </div>
      )}
      {which === "Output" &&
        (pinnable === undefined ? (
          <small>Pinning requires one main output and no files.</small>
        ) : (
          <>
            {!props.pinned && items.length > 0 && (
              <ActionButton
                onClick={() => {
                  pin(pinnable);
                }}
              >
                Pin output
              </ActionButton>
            )}
            {source === undefined ? (
              <ActionButton
                onClick={() => {
                  setSource(JSON.stringify(pinnable, null, 2));
                }}
              >
                Edit JSON
              </ActionButton>
            ) : (
              <>
                <textarea
                  className="meridian-workflow-code"
                  aria-label="Edit test data"
                  value={source}
                  onChange={(event) => {
                    setSource(event.target.value);
                    setFailure(undefined);
                  }}
                />
                <div className="meridian-workflow-line">
                  <ActionButton
                    onClick={() => {
                      setSource(undefined);
                      setFailure(undefined);
                    }}
                  >
                    Cancel
                  </ActionButton>
                  <ActionButton onClick={save}>Save and pin</ActionButton>
                </div>
              </>
            )}
          </>
        ))}
      {failure !== undefined && <small role="alert">{failure}</small>}
      {write.state.kind === "refused" && (
        <small role="alert">{refusedActWords("save test data", write.state.refusal)}</small>
      )}
    </>
  );
}

function Schema({
  value,
  path,
  depth,
}: {
  readonly value: unknown;
  readonly path: string;
  readonly depth: number;
}): React.JSX.Element {
  const [expanded, setExpanded] = useState(depth === 0);
  const [visible, setVisible] = useState(PAGE_SIZE);
  const branch = value !== null && typeof value === "object";
  const entries = branch && expanded ? Object.entries(value) : [];
  return (
    <div className="meridian-workflow-schema">
      <button
        type="button"
        draggable
        onDragStart={(event) => {
          const expression = `={{ ${path} }}`;
          event.dataTransfer.setData(EXPRESSION_FORMAT, expression);
          event.dataTransfer.setData("text/plain", expression);
        }}
        aria-expanded={branch ? expanded : undefined}
        onClick={() => {
          setExpanded(!expanded);
        }}
      >
        {branch ? (expanded ? "− " : "+ ") : ""}
        {path} · {Array.isArray(value) ? "array" : value === null ? "null" : typeof value}
      </button>
      {entries.slice(0, visible).map(([key, child]) => (
        <Schema
          key={key}
          depth={depth + 1}
          path={`${path}[${Array.isArray(value) ? key : JSON.stringify(key)}]`}
          value={child}
        />
      ))}
      {entries.length > visible && (
        <ActionButton
          onClick={() => {
            setVisible(visible + PAGE_SIZE);
          }}
        >
          More fields
        </ActionButton>
      )}
    </div>
  );
}
