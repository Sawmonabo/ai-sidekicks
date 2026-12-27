import { useContext, useState } from "react";
import { WorkflowServiceReadyContext } from "../../service-ready.js";
import { Menu } from "@base-ui/react/menu";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { codeWords } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { workflowKindGlyph } from "../../canvas/kinds.js";

/** Only a catalog key crosses the drag boundary. */
export const KIND_DRAG_TYPE = "application/x-sidekicks-workflow-kind";

/** The docked catalog and its matching kinds at either end of a drag or on an edge. */
export function Palette(props: {
  readonly kinds: readonly WorkflowNodeKindSpec[];
  readonly choose: (spec: WorkflowNodeKindSpec) => void;
  readonly menu:
    | {
        readonly anchor: NonNullable<Menu.Positioner.Props["anchor"]>;
        readonly kinds: readonly WorkflowNodeKindSpec[];
        readonly choose: (spec: WorkflowNodeKindSpec) => void;
        readonly dismiss: () => void;
      }
    | undefined;
}): React.JSX.Element {
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const menuScroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const menu = useContext(WorkflowServiceReadyContext) ? props.menu : undefined;
  const [query, setQuery] = useState("");
  const found = props.kinds.filter((kind) =>
    [kind.displayName, kind.description, ...(kind.aliases ?? [])].some((word) =>
      word.toLowerCase().includes(query.toLowerCase().trim()),
    ),
  );
  const groups = Map.groupBy(found, (kind) => kind.category);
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
      <div ref={scroll} className="meridian-workflow-scroll">
        {found.length === 0 && <p>No matching nodes</p>}
        {[...groups].map(([category, entries]) => (
          <details key={category} data-workflow-category={category} open>
            <summary>
              {category === "agent"
                ? "Sidekicks"
                : category === "trigger"
                  ? "Triggers"
                  : codeWords(category)}
              <span>{formatCount(entries.length)}</span>
            </summary>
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
                <KindLabel spec={spec} />
              </button>
            ))}
          </details>
        ))}
      </div>
      <Menu.Root
        open={menu !== undefined}
        onOpenChange={(open) => {
          if (!open) menu?.dismiss();
        }}
      >
        <OverlayMenuPopup className="meridian-workflow-popup" anchor={menu?.anchor}>
          <div className="meridian-workflow-popup__content" ref={menuScroll}>
            {menu?.kinds.length === 0 && <p>No matching nodes</p>}
            {menu?.kinds.map((spec) => (
              <Menu.Item
                key={spec.kind}
                label={spec.displayName}
                className="meridian-workflow-kind"
                data-workflow-category={spec.category}
                onClick={() => menu.choose(spec)}
              >
                <KindLabel spec={spec} />
              </Menu.Item>
            ))}
          </div>
        </OverlayMenuPopup>
      </Menu.Root>
    </aside>
  );
}

/** One catalog entry for the dock, connection menu and initial trigger cards. */
export function KindLabel({ spec }: { readonly spec: WorkflowNodeKindSpec }): React.JSX.Element {
  return (
    <>
      <Glyph name={workflowKindGlyph(spec)} />
      <strong>{spec.displayName}</strong>
      <HoverLabel text={spec.description} textRole="visible-text">
        <small>{spec.description}</small>
      </HoverLabel>
    </>
  );
}
