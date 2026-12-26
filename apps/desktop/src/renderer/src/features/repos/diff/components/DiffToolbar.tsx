import { createPortal } from "react-dom";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { type DiffViewControls } from "../hooks/useDiffViewControls.js";
import { DiffToggle } from "./DiffToggle.js";

/** What the toolbar is given: the view control it draws. */
export interface DiffToolbarProps {
  readonly controls: DiffViewControls;
  readonly showFiles: boolean;
  readonly toggleFiles: () => void;
  readonly folded: boolean | undefined;
  readonly toggleAll: () => void;
  readonly foldSlot: HTMLSpanElement | null | undefined;
}

/** The diff's toolbar: the split/unified view toggle. */
export function DiffToolbar(props: DiffToolbarProps): React.JSX.Element {
  const { controls } = props;
  const label = props.folded ? "Unfold all" : "Fold all";
  const fold = (
    <HoverLabel textRole="description" text={label}>
      <button
        type="button"
        className="meridian-diff-pane__toggle"
        aria-label={label}
        aria-pressed={props.folded}
        disabled={props.folded === undefined}
        aria-busy={props.folded === undefined}
        onClick={props.toggleAll}
      >
        <Glyph name="fold" size={GLYPH_SIZE_ROW} />
      </button>
    </HoverLabel>
  );
  return (
    <div className="meridian-diff-pane__toolbar" role="toolbar" aria-label="Diff view controls">
      <DiffToggle label="Files" pressed={props.showFiles} onToggle={props.toggleFiles} />
      <DiffToggle
        label={controls.viewMode === "split" ? "Split view" : "Unified view"}
        pressed={controls.viewMode === "split"}
        onToggle={controls.toggleViewMode}
      />
      {props.foldSlot ? createPortal(fold, props.foldSlot) : fold}
    </div>
  );
}
