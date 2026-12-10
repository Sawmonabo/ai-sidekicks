// The window's toast: a notice about the app or the machine that has no place of its own on the
// screen, at the window's bottom right, over the content and under any dialog, its words said once
// through the window's announcer as it appears, and never a place focus moves to. It leaves by its
// `×`, or, as a note that fades, once its time has run: that time holds while the pointer is on it
// and while the window is in the background. It joins the window's airspace, so a native page view
// under it yields. A caller mounts one per toast, keyed on it.

import { useState } from "react";

import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useAirspaceRegistration } from "#renderer/hooks/useAirspaceRegistration.js";
import type { Clock } from "#renderer/lib/clock.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { Glyph } from "../Glyph/Glyph.js";
import { useIsNoteFading } from "./hooks/useIsNoteFading.js";

import "./Toast.css";

/**
 * A toast's ink: `settled` where nothing is left to fix, its second line gray; `refused` for an
 * act that was not done, its title in a refused line's ink.
 */
export type ToastInk = "settled" | "refused";

/** How long a note that fades stays while nothing holds it, where its caller asks no other time. */
export const FADING_NOTE_DURATION_MS = 5000;

/**
 * How a toast leaves: by its `×`, or by fading once `durationMs` (by default
 * {@link FADING_NOTE_DURATION_MS}) has run while nothing holds it.
 */
export type ToastLeaving =
  | { readonly kind: "close" }
  | { readonly kind: "fade"; readonly durationMs?: number | undefined };

/** The one act a toast offers beside its `×`; its raiser takes the toast away once it is done. */
export interface ToastAct {
  readonly label: string;
  readonly onAct: () => void;
}

/** What a toast says and how it leaves. */
export interface ToastContent {
  readonly title: string;
  /** The line under the title. */
  readonly detail?: string | undefined;
  readonly ink: ToastInk;
  readonly leaving: ToastLeaving;
  readonly act?: ToastAct | undefined;
}

/** Props for `Toast`. */
export interface ToastProps extends ToastContent {
  /** Whether the window is in front; behind, a fading toast's time stops. */
  readonly isWindowFocused: boolean;
  /** The window's clock, so a fixture window's toast waits on the frozen one. */
  readonly clock: Clock;
  /** Called once the toast has faded out or its `×` was pressed. */
  readonly onGone: () => void;
}

/** One toast in the window's bottom-right stack. */
export function Toast(props: ToastProps): React.JSX.Element {
  const airspaceRef = useAirspaceRegistration();
  const [isPointerOn, setIsPointerOn] = useState(false);
  const fadeMs =
    props.leaving.kind === "fade" ? (props.leaving.durationMs ?? FADING_NOTE_DURATION_MS) : 0;
  // A toast that leaves by its `×` is held from the start, so no time runs for it.
  const isFading = useIsNoteFading(
    props.clock,
    fadeMs,
    props.leaving.kind === "close" || isPointerOn || !props.isWindowFocused,
    props.onGone,
  );
  useAnnounceWhenChanged(
    props.detail === undefined ? props.title : `${props.title} · ${props.detail}`,
    "polite",
  );
  return (
    <div
      ref={airspaceRef}
      className="meridian-toast"
      data-ink={props.ink}
      data-fading={isFading ? "" : undefined}
      onPointerEnter={() => {
        setIsPointerOn(true);
      }}
      onPointerLeave={() => {
        setIsPointerOn(false);
      }}
    >
      <div className="meridian-toast__words">
        <p className="meridian-toast__title">{props.title}</p>
        {props.detail === undefined ? null : (
          <p className="meridian-toast__detail">{props.detail}</p>
        )}
      </div>
      {props.act === undefined ? null : (
        <button
          type="button"
          className="meridian-action-button meridian-action-button--regular meridian-toast__act"
          onClick={props.act.onAct}
        >
          {props.act.label}
        </button>
      )}
      {props.leaving.kind === "close" ? (
        <button
          type="button"
          className="meridian-toast__close"
          onClick={props.onGone}
          aria-label="Dismiss this notice"
        >
          <Glyph name="close" size={GLYPH_SIZE_CHROME} />
        </button>
      ) : null}
    </div>
  );
}
