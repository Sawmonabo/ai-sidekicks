// The window's toast: a notice about the app or the machine that has no place of its own on the
// screen, at the window's bottom right, over the content and under any dialog, its words said once
// through the window's announcer as it appears, and never a place focus moves to. It leaves by its
// `×`, or, as a note that fades, once its time has run: that time holds while the pointer is on it
// and while the window is in the background. It joins the window's airspace, so a native page view
// under it yields. A caller mounts one per toast, keyed on it.

import { useId, useLayoutEffect, useRef, useState } from "react";
import { isHTMLElement } from "@floating-ui/utils/dom";

import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useAirspaceRegistration } from "#renderer/hooks/useAirspaceRegistration.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import type { Clock } from "#renderer/lib/clock.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { Glyph } from "../Glyph/Glyph.js";
import { TryAgainButton } from "../TryAgainButton/TryAgainButton.js";
import { useIsNoteFading } from "./hooks/useIsNoteFading.js";

import "./Toast.css";

/** What a toast says and how it leaves. */
export interface ToastContent {
  readonly title: string;
  /** The line under the title. */
  readonly detail?: string | undefined;
  /** Only a refused action needs the refusal ink. */
  readonly ink: "settled" | "refused";
  /** A lasting event leaves by its close button, a short receipt by fading. */
  readonly leaving: { readonly kind: "close" } | { readonly kind: "fade" };
  readonly act?: ToastAct | undefined;
}

/** Props for `Toast`. */
export interface ToastProps extends ToastContent {
  /** A result for another session opens it from anywhere on the notice except its close button. */
  readonly session?:
    | {
        readonly name: string;
        readonly onOpen: ((committed: () => void) => void) | undefined;
      }
    | undefined;
  /** Whether the window is in front; behind, a fading toast's time stops. */
  readonly isWindowFocused: boolean;
  readonly isStanding: boolean;
  readonly attempt: string | number;
  /** Keep one announcement across windows even when this screen draws its own line. */
  readonly isShownInline: boolean;
  /** The window's clock, so a fixture window's toast waits on the frozen one. */
  readonly clock: Clock;
  /** Called once the toast has faded out or its `×` was pressed. */
  readonly onGone: () => void;
}

/** One toast in the window's bottom-right stack. */
export function Toast(props: ToastProps): React.JSX.Element | null {
  const airspaceRef = useAirspaceRegistration();
  const wordsId = useId();
  const words = useRef<HTMLDivElement>(null);
  const priorFocus = useRef<HTMLElement | undefined>(undefined);
  const isBusy = props.act?.kind === "action" && props.act.isBusy;
  const [isPointerOn, setIsPointerOn] = useState(false);
  // A toast that leaves by its `×` is held from the start, so no time runs for it.
  const isFading = useIsNoteFading(
    props.clock,
    FADING_NOTE_DURATION_MS,
    props.leaving.kind === "close" || isPointerOn || !props.isWindowFocused,
    props.onGone,
  );
  const sentence = props.detail === undefined ? props.title : `${props.title} · ${props.detail}`;
  const announcement = props.session ? `${props.session.name} · ${sentence}` : sentence;
  useAnnounceWhenChanged(
    props.isWindowFocused ? announcement : undefined,
    props.ink === "refused" ? "assertive" : "polite",
    { isStanding: props.isStanding, attempt: props.attempt },
  );
  useLayoutEffect(() => {
    const toast = words.current?.parentElement;
    return () => {
      const origin = priorFocus.current;
      if (!origin || !toast?.ownerDocument.hasFocus()) return;
      if (toast.contains(toast.ownerDocument.activeElement) && isVisibleKeyTarget(origin)) {
        origin.focus({ preventScroll: true });
      }
    };
  }, [props.isShownInline]);
  if (props.isShownInline) return null;
  return (
    <div
      ref={airspaceRef}
      className="meridian-toast"
      role="group"
      aria-labelledby={wordsId}
      onFocusCapture={(event) => {
        const origin = event.relatedTarget;
        if (isHTMLElement(origin) && !event.currentTarget.contains(origin)) {
          priorFocus.current = origin;
        }
      }}
      data-ink={props.ink}
      data-fading={isFading ? "" : undefined}
      onPointerEnter={() => {
        setIsPointerOn(true);
      }}
      onPointerLeave={() => {
        setIsPointerOn(false);
      }}
    >
      <div className="meridian-toast__words" id={wordsId} ref={words}>
        <p className="meridian-toast__title">{props.title}</p>
        {props.detail === undefined ? null : (
          <p className="meridian-toast__detail">{props.detail}</p>
        )}
      </div>
      {props.session && !props.session.onOpen ? (
        <span className="meridian-toast__session">{props.session.name}</span>
      ) : props.session ? (
        <button
          type="button"
          className="meridian-toast__session"
          aria-label={`Open session ${props.session.name}`}
          onClick={() =>
            props.session?.onOpen?.(() => {
              priorFocus.current = undefined;
            })
          }
        >
          {props.session.name}
        </button>
      ) : props.act === undefined ? null : props.act.kind === "retry" ? (
        <TryAgainButton onPress={props.act.onAct} />
      ) : (
        <button
          type="button"
          className="meridian-action-button meridian-action-button--regular meridian-action-button--raised meridian-toast__act"
          aria-disabled={isBusy || undefined}
          onClick={isBusy ? undefined : props.act.onAct}
        >
          {props.act.label}
        </button>
      )}
      {props.leaving.kind === "close" ? (
        <button
          type="button"
          className="meridian-toast__close"
          aria-disabled={isBusy || undefined}
          onClick={isBusy ? undefined : props.onGone}
          aria-label="Dismiss this notice"
        >
          <Glyph name="close" size={GLYPH_SIZE_CHROME} />
        </button>
      ) : null}
    </div>
  );
}

/** The source withdraws its own notice once the action completes. */
type ToastAct =
  | { readonly kind: "retry"; readonly onAct: () => void }
  | {
      readonly kind: "action";
      readonly label: string;
      readonly isBusy?: boolean;
      readonly onAct: () => void;
    };

// Only time spent in an uncovered foreground window, away from the pointer, counts.
const FADING_NOTE_DURATION_MS = 5000;
