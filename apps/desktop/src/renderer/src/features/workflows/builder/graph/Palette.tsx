import { useState } from "react";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { codeWords } from "#renderer/lib/code-words.js";
import { workflowKindGlyph } from "../../canvas/kinds.js";
import { ActionButton } from "../../components/ActionButton.js";

/** Only a catalog key crosses the drag boundary. */
export const KIND_DRAG_TYPE = "application/x-sidekicks-workflow-kind";

/** The searchable catalog, narrowed to matching handles for an unfinished connection. */
export function Palette(props: {
  readonly kinds: readonly WorkflowNodeKindSpec[];
  readonly choose: (spec: WorkflowNodeKindSpec) => void;
  readonly cancel: (() => void) | undefined;
}): React.JSX.Element {
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const [query, setQuery] = useState("");
  const found = props.kinds.filter((kind) =>
    [kind.displayName, kind.description, ...(kind.aliases ?? [])].some((word) =>
      word.toLowerCase().includes(query.toLowerCase().trim()),
    ),
  );
  const groups = new Map<string, WorkflowNodeKindSpec[]>();
  for (const spec of found) {
    const group = groups.get(spec.category) ?? [];
    group.push(spec);
    groups.set(spec.category, group);
  }
  return (
    <aside className="meridian-workflow-palette">
      <input
        type="search"
        aria-label="Find a node"
        placeholder="Find a node"
        value={query}
        onKeyDown={(event) => {
          if (event.key === "Escape" && query !== "") {
            event.preventDefault();
            setQuery("");
          }
        }}
        onChange={(event) => {
          setQuery(event.target.value);
        }}
      />
      {props.cancel !== undefined && (
        <div className="meridian-workflow-line">
          Choose a matching node <ActionButton onClick={props.cancel}>Cancel</ActionButton>
        </div>
      )}
      <div ref={scroll} className="meridian-workflow-scroll">
        {found.length === 0 && <p>No matching nodes</p>}
        {[...groups].map(([category, entries]) => (
          <details key={category} open>
            <summary>{category === "agent" ? "Sidekicks" : codeWords(category)}</summary>
            {entries.map((spec) => (
              <button
                key={spec.kind}
                type="button"
                className="meridian-workflow-kind"
                draggable
                onDragStart={(event) => {
                  event.dataTransfer.setData(KIND_DRAG_TYPE, spec.kind);
                  event.dataTransfer.effectAllowed = "copy";
                }}
                onClick={() => {
                  props.choose(spec);
                }}
              >
                <Glyph name={workflowKindGlyph(spec)} />
                <strong>{spec.displayName}</strong>
                <small>{spec.description}</small>
              </button>
            ))}
          </details>
        ))}
      </div>
    </aside>
  );
}
