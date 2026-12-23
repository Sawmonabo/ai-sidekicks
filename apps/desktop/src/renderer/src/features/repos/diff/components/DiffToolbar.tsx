import { type DiffViewControls } from "../hooks/useDiffViewControls.js";
import { DiffToggle } from "./DiffToggle.js";

/** What the toolbar is given: the view control it draws. */
export interface DiffToolbarProps {
  readonly controls: DiffViewControls;
  readonly showFiles: boolean;
  readonly toggleFiles: () => void;
  readonly folded: boolean;
  readonly toggleAll: () => void;
}

/** The diff's toolbar: the split/unified view toggle. */
export function DiffToolbar(props: DiffToolbarProps): React.JSX.Element {
  const { controls } = props;
  return (
    <div className="meridian-diff-pane__toolbar" role="toolbar" aria-label="Diff view controls">
      <DiffToggle label="Files" pressed={props.showFiles} onToggle={props.toggleFiles} />
      <DiffToggle
        label={controls.viewMode === "split" ? "Split view" : "Unified view"}
        pressed={controls.viewMode === "split"}
        onToggle={controls.toggleViewMode}
      />
      <DiffToggle
        label={props.folded ? "Unfold all" : "Fold all"}
        pressed={props.folded}
        onToggle={props.toggleAll}
      />
    </div>
  );
}
