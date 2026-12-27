import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useEffect, useId, useMemo, useState } from "react";
import type { WorkflowItem } from "@ai-sidekicks/contracts/workflow/definition/item";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { WorkflowRefusal } from "../../components/WorkflowRefusal.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { itemCountWords } from "../../words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { readWorkflowPin } from "#renderer/services/workflow-input.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useStepPayloadRead } from "../../runs/page/step/hooks/useStepPayloadRead.js";
import { PayloadJson } from "../../runs/page/step/components/StepPayload/PayloadJson.js";
import { PayloadTable } from "../../runs/page/step/components/StepPayload/PayloadTable.js";
import { usePayloadJsonCopy } from "../../runs/page/step/components/StepPayload/hooks/usePayloadJsonCopy.js";
import { pinnedItemsOf } from "../../runs/page/step/pin.js";
import {
  EXPRESSION_FORMAT,
  inputExpression,
  type InputFieldChoice,
  type Inspection,
} from "./context.js";

/** The selected execution's data and any manual test data pinned over it. */
export function NodeData(props: DataProps): React.JSX.Element {
  const { inspection, which, step } = props;
  const { editing, node } = inspection;
  const [showPin, setShowPin] = useState(false);
  if (which !== "Output") {
    return step === undefined ? (
      <p>Run this node to see its data.</p>
    ) : (
      <Recorded {...props} step={step} />
    );
  }
  const source = editing.unfinished.get(pinDraftPath(node.id));
  if (source !== undefined) return <PinEditor {...props} source={source} />;
  const pin = editing.document.pinData?.[node.id];
  const pinned = pin !== undefined && (showPin || step === undefined);
  return (
    <>
      {pin !== undefined && step !== undefined && (
        <div className="meridian-workflow-line">
          <ActionButton aria-pressed={!pinned} onClick={() => setShowPin(false)}>
            Recorded output
          </ActionButton>
          <ActionButton aria-pressed={pinned} onClick={() => setShowPin(true)}>
            Pinned test data
          </ActionButton>
        </div>
      )}
      {pinned ? (
        <Items {...props} items={pin} pinned />
      ) : step !== undefined ? (
        <Recorded {...props} step={step} />
      ) : (
        <Items {...props} items={[]} pinned={false} />
      )}
    </>
  );
}

/** An unfinished pin belongs to the node, independent of tabs, passes and recorded output. */
export function pinDraftPath(nodeId: string): string {
  return `${nodeId}/output/pin`;
}

function PinEditor({
  inspection,
  canPin,
  source,
}: DataProps & { readonly source: string }): React.JSX.Element {
  const { editing, node } = inspection;
  const [failure, setFailure] = useState<{ words: string }>();
  const failureId = useId();
  const path = pinDraftPath(node.id);
  function save(): void {
    try {
      const items = readWorkflowPin(source);
      void editing.pin(node.id, items).then((applied) => {
        if (applied) editing.holdInput(path, undefined, source);
      });
    } catch (error: unknown) {
      setFailure({
        words:
          error instanceof Error && !(error instanceof SyntaxError)
            ? error.message
            : "Enter valid JSON",
      });
    }
  }
  return (
    <>
      <textarea
        className="meridian-workflow-code"
        aria-label="Edit test data"
        aria-invalid={failure !== undefined}
        aria-describedby={failure !== undefined ? failureId : undefined}
        value={source}
        onChange={(event) => {
          editing.holdInput(path, event.target.value);
          setFailure(undefined);
        }}
      />
      {failure !== undefined && (
        <small className="meridian-workflow-field-failure">
          <AnnouncedLine
            id={failureId}
            element="span"
            words={failure.words}
            attempt={failure}
            politeness="assertive"
          />
        </small>
      )}
      {!canPin && <small>This node can’t use pinned data.</small>}
      <div className="meridian-workflow-line">
        <ActionButton disabled={editing.saving} onClick={() => editing.holdInput(path, undefined)}>
          Cancel
        </ActionButton>
        <ActionButton disabled={!canPin || editing.saving} onClick={save}>
          Save and pin
        </ActionButton>
      </div>
    </>
  );
}

interface DataProps {
  readonly inspection: Inspection;
  readonly which: "Input" | "Output" | "Schema";
  readonly step: WorkflowStep | undefined;
  readonly canPin: boolean;
}

function Recorded(props: DataProps & { readonly step: WorkflowStep }): React.JSX.Element {
  const { bridge, clock } = props.inspection.location.sources;
  const { step } = props;
  const which = props.which === "Output" ? "output" : "input";
  const { read, readAgain } = useStepPayloadRead(bridge, step, which);
  const { setFieldSample } = props.inspection.editing;
  useEffect(() => {
    if (read.kind !== "read" || read.storage.kind !== "artifact") return;
    setFieldSample({ step, which, items: read.items });
    return () => setFieldSample(undefined);
  }, [read, step, which, setFieldSample]);
  if (read.kind === "reading") return <LoadingNotice title="Loading…" clock={clock} />;
  if (read.kind === "failed")
    return (
      <WorkflowRefusal action="read step data" refusal={read.refusal} onTryAgain={readAgain} />
    );
  return <Items {...props} items={read.items} pinned={false} />;
}

const PAGE_SIZE = 50;
function Items(
  props: DataProps & { readonly items: readonly WorkflowItem[]; readonly pinned: boolean },
): React.JSX.Element {
  const { items, inspection, which, step } = props;
  const { editing, node } = inspection;
  const [mode, setMode] = useState<"Table" | "JSON" | "Schema">(
    which === "Schema" ? "Schema" : "Table",
  );
  const [search, setSearch] = useState("");
  const [page, setPage] = useState(0);
  const [item, setItem] = useState(0);
  const [fieldsOpen, setFieldsOpen] = useState(false);
  const filtered = useMemo(
    () =>
      search === ""
        ? items
        : items.filter((item) => JSON.stringify(item).toLowerCase().includes(search.toLowerCase())),
    [items, search],
  );
  const current = filtered.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE);
  const copy = usePayloadJsonCopy(items, `${which} of ${node.name}`);
  const fields = (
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
        <>
          {inspection.inputField && (
            <small>
              Choose a field, then press Use field on a parameter. You can also drag the field
              there.
            </small>
          )}
          <Schema
            value={(current[item] ?? current[0])?.json}
            path="$json"
            depth={0}
            input={inspection.inputField}
          />
        </>
      )}
    </>
  );
  const pinnable = props.canPin ? pinnedItemsOf(items) : undefined;
  return (
    <>
      {props.pinned && (
        <div>
          Pinned test data{" "}
          <ActionButton
            disabled={editing.saving}
            onClick={() => {
              void editing.pin(node.id, null);
            }}
          >
            Unpin
          </ActionButton>
        </div>
      )}
      {!props.pinned && step?.advisories?.map((advice) => <small key={advice}>{advice}</small>)}
      <div className="meridian-workflow-line">
        <FigureSentence parts={itemCountWords(filtered.length)} />{" "}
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
        fields
      )}
      {which === "Input" && mode !== "Schema" && current.length > 0 && (
        <details onToggle={(event) => setFieldsOpen(event.currentTarget.open)}>
          <summary>Input fields</summary>
          {fieldsOpen && fields}
        </details>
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
            Page {formatCount(page + 1)} of {formatCount(Math.ceil(filtered.length / PAGE_SIZE))}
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
                disabled={editing.saving}
                onClick={() => {
                  void editing.pin(node.id, pinnable);
                }}
              >
                Pin output
              </ActionButton>
            )}
            <ActionButton
              disabled={editing.saving}
              onClick={() => {
                editing.holdInput(pinDraftPath(node.id), JSON.stringify(pinnable, null, 2));
              }}
            >
              Edit JSON
            </ActionButton>
          </>
        ))}
    </>
  );
}

function Schema({
  value,
  path,
  depth,
  input,
}: {
  readonly input: InputFieldChoice | undefined;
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
      {branch && input && (
        <button
          type="button"
          aria-label={`Fields in ${path}`}
          aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}
        >
          {expanded ? "−" : "+"}
        </button>
      )}
      <button
        type="button"
        draggable
        onDragStart={(event) => {
          const expression = inputExpression(path);
          event.dataTransfer.setData(EXPRESSION_FORMAT, expression);
          event.dataTransfer.setData("text/plain", expression);
        }}
        aria-expanded={!input && branch ? expanded : undefined}
        aria-pressed={input && input.path === path}
        onClick={() => {
          if (input) input.choose(input.path === path ? undefined : path);
          else setExpanded(!expanded);
        }}
      >
        {branch && !input ? (expanded ? "− " : "+ ") : ""}
        {path} · {Array.isArray(value) ? "array" : value === null ? "null" : typeof value}
      </button>
      {entries.slice(0, visible).map(([key, child]) => (
        <Schema
          key={key}
          input={input}
          depth={depth + 1}
          path={
            Array.isArray(value) ? `${path}[${key}]` : `$lookup(${path}, ${JSON.stringify(key)})`
          }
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
