// The chrome every pane wears, drawn once so six features do not draw six frames.
//
// The control strip holds the kind's own actions, the full-width toggle and close. Close comes
// from an explicit prop or from `controls.ts`'s context (explicit wins), the toggle from the
// context alone; without them, each control is left out rather than drawn disabled. The head is
// also the drag handle, so selecting text in a body never starts a drag; the registration
// arrives through the same context, and a pane outside a pane layout is simply not draggable.
// The pane-level key claim is a prop for the same reason: the head is not inside the body, and
// wrapping the chrome from outside would put a box around the section.
import "./PaneFrame.css";

import { Menu } from "@base-ui/react/menu";
import { MoveMenuPopup } from "../OverlayPopups/MoveMenuPopup.js";
import { useContext, useId } from "react";

import { Glyph } from "../Glyph/Glyph.js";
import { RevealFocusContext } from "../LazyBody/reveal-focus-transfer.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { GLYPH_SIZE_CHROME, type GlyphName } from "#renderer/styles/glyphs.js";
import { usePaneControls } from "./usePaneControls.js";
import { type PaneKind } from "#renderer/routing/panes/kinds.js";

const GLYPH_BY_PANE_KIND: Readonly<Record<PaneKind, GlyphName>> = {
  transcript: "transcript",
  inspector: "inspector",
  diff: "diff",
  file: "artifact",
  browser: "browser",
  terminal: "terminal",
  agents: "agent",
};

/** The titles shared by pane headings, window titles and announcements. */
export const TITLE_BY_PANE_KIND: Readonly<Record<PaneKind, string>> = {
  transcript: "Transcript",
  inspector: "Inspector",
  diff: "Review",
  file: "File",
  browser: "Preview",
  terminal: "Terminal",
  agents: "Sidekicks",
};

/** A pane's kind, optional display heading, controls and body. */
export interface PaneFrameProps {
  readonly kind: PaneKind;
  /** A short heading for a pane whose subject has a display name. */
  readonly heading?: string | undefined;
  /** Return to the pane that opened this one. */
  readonly onBack?: (() => void) | undefined;
  /** The kind's own actions, rendered before the close control. */
  readonly actions?: React.ReactNode;
  /** Overrides the host's close, where the caller owns this pane's lifetime. */
  readonly onClose?: () => void;
  /**
   * A pane-level key claim, bound in the capture phase on the `<section>` so it covers the head
   * as well as the body and is decided before a focused input sees the key. The frame never
   * calls `preventDefault` or `stopPropagation` for the caller.
   */
  readonly onKeyDownCapture?: (event: React.KeyboardEvent<HTMLElement>) => void;
  readonly children?: React.ReactNode;
}

/** The part a failed pane names. The conversation has no visible pane title. */
export function paneRegionName(kind: PaneKind): string {
  return kind === "transcript" ? "conversation" : TITLE_BY_PANE_KIND[kind].toLowerCase();
}

/** The heading names the focusable pane and its resize handles. */
export function PaneFrame(props: PaneFrameProps): React.JSX.Element {
  const mintedHeadingId = useId();
  const handoff = useContext(RevealFocusContext);
  const hostControls = usePaneControls();
  const headingId = hostControls?.titleId ?? mintedHeadingId;
  const onClose = props.onClose ?? hostControls?.onClose;
  const registerDragHandle = hostControls?.registerDragHandle;
  const fullWidth = hostControls?.fullWidth;
  const title = props.heading ?? TITLE_BY_PANE_KIND[props.kind];
  const hasHeader =
    props.kind !== "transcript" ||
    hostControls !== undefined ||
    props.onBack !== undefined ||
    onClose !== undefined ||
    props.actions != null;
  const bodyScrollbarRef = useDrawOverlayScrollbar<HTMLDivElement>(undefined, {
    start: "on-first-interaction",
    isEnabled: props.kind !== "transcript",
  });

  return (
    <section
      ref={handoff?.frameRef}
      className={`meridian-pane meridian-pane--${props.kind} meridian-focus-inset`}
      aria-labelledby={headingId}
      tabIndex={-1}
      onFocusCapture={(event) => {
        if (event.target !== event.currentTarget) handoff?.onControlFocus?.();
      }}
      onPointerDownCapture={handoff?.onControlFocus}
      onKeyDownCapture={props.onKeyDownCapture}
    >
      {hasHeader ? (
        <header className="meridian-pane__head" ref={registerDragHandle}>
          {props.onBack ? (
            <HoverLabel text="Back" textRole="name">
              <button
                type="button"
                className="meridian-pane__control"
                data-reveal-control="back"
                onClick={props.onBack}
              >
                <Glyph name="chevron-left" size={GLYPH_SIZE_CHROME} />
              </button>
            </HoverLabel>
          ) : (
            <span className="meridian-pane__kind">
              <Glyph name={GLYPH_BY_PANE_KIND[props.kind]} />
            </span>
          )}
          <HoverLabel text={title} textRole="visible-text">
            <span id={headingId} className="meridian-pane__heading">
              {title}
            </span>
          </HoverLabel>
          <span className="meridian-pane__controls">
            {props.actions}
            {hostControls?.moves?.length ? (
              <Menu.Root>
                <Menu.Trigger className="meridian-clickable-word" aria-label="Move pane">
                  Move
                </Menu.Trigger>
                <MoveMenuPopup choices={hostControls.moves} />
              </Menu.Root>
            ) : null}
            {hostControls?.window ? (
              <HoverLabel text={hostControls.window.label} textRole="name">
                <button
                  type="button"
                  className="meridian-pane__control"
                  onClick={hostControls.window.toggle}
                  data-reveal-control="window"
                >
                  <Glyph name="copy" size={GLYPH_SIZE_CHROME} />
                </button>
              </HoverLabel>
            ) : null}
            {fullWidth === undefined ? null : (
              <HoverLabel
                text={fullWidth.isHeld ? "Back to the side (Esc)" : "Full width"}
                textRole="name"
              >
                <button
                  type="button"
                  className="meridian-pane__control"
                  data-reveal-control="width"
                  aria-pressed={fullWidth.isHeld}
                  onClick={fullWidth.toggle}
                >
                  <Glyph name="expand" size={GLYPH_SIZE_CHROME} />
                </button>
              </HoverLabel>
            )}
            {onClose === undefined ? null : (
              <HoverLabel text="Close this pane" textRole="name">
                <button
                  type="button"
                  className="meridian-pane__control"
                  onClick={onClose}
                  data-reveal-control="close"
                >
                  <Glyph name="close" size={GLYPH_SIZE_CHROME} />
                </button>
              </HoverLabel>
            )}
          </span>
        </header>
      ) : (
        <span className="meridian-visually-hidden" id={headingId}>
          {title}
        </span>
      )}
      <div className="meridian-pane__body" ref={bodyScrollbarRef}>
        {props.children}
      </div>
    </section>
  );
}
