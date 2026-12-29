import "./DispatchGroup.css";
import { useContext } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { WorkingIndicator } from "#renderer/components/WorkingIndicator/WorkingIndicator.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import {
  ChildNavigationContext,
  type ChildDispatchProps,
} from "#renderer/registries/transcript/child.js";
import { openAgentsPane } from "../navigation.js";
import { useChildRows } from "../hooks/useChildRows.js";
import { useDispatchBranches } from "../hooks/useDispatchBranches.js";
import { ChildRunList } from "./ChildRunList.js";

/** A dispatch folds with its conversation. Its count includes every nested child. */
export function DispatchGroup(props: ChildDispatchProps): React.JSX.Element | null {
  const branches = useDispatchBranches(props);
  const { tree } = branches;
  if (tree.length === 0) return null;
  if (!props.disclosure) return <DispatchRows dispatch={props} branches={branches} />;
  const { isOpen, onToggle } = props.disclosure;
  let running = 0;
  for (const row of tree) {
    if (!isRunSettled(row.link.state)) running += 1;
  }
  return (
    <div className="meridian-dispatch">
      <button
        type="button"
        className="meridian-clickable-word meridian-dispatch__heading"
        aria-expanded={isOpen}
        onClick={onToggle}
      >
        <Glyph name={isOpen ? "chevron-down" : "chevron-right"} />
        <span>Sidekick {formatCount(tree.length)}</span>
        {running > 0 && (
          <>
            {" · "}
            <WorkingIndicator />
            <span>{formatCount(running)} running</span>
          </>
        )}
      </button>
      {isOpen && <DispatchRows dispatch={props} branches={branches} />}
    </div>
  );
}

function DispatchRows(props: {
  readonly dispatch: ChildDispatchProps;
  readonly branches: ReturnType<typeof useDispatchBranches>;
}): React.JSX.Element {
  const { bridge, frameStore, sessionStore } = props.dispatch;
  const canOpen = useContext(ChildNavigationContext);
  const { tree, folded, toggle } = props.branches;
  const { rows, markOf } = useChildRows(bridge, sessionStore.sessionId, tree);
  return (
    <ChildRunList
      sessionStore={sessionStore}
      rows={rows}
      markOf={markOf}
      folded={folded}
      onToggle={toggle}
      onOpen={
        canOpen
          ? (link) =>
              openAgentsPane(frameStore, sessionStore.sessionId, {
                kind: "run",
                id: link.childRunId,
              })
          : undefined
      }
    />
  );
}
