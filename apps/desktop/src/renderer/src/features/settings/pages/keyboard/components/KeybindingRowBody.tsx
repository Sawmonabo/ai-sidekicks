import { Fragment, useRef, useState, type ReactNode } from "react";

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { ChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { formatChordForPlatform } from "#renderer/lib/chord/format.js";
import {
  readChordFromEvent,
  readHeldModifiersFromEvent,
  type CompletedChordRecording,
  type KeybindingRow,
} from "../keybinding-map.js";

/** Props for {@link KeybindingRowBody}. */
export interface KeybindingRowBodyProps {
  readonly row: KeybindingRow;
  readonly canEdit: boolean;
  readonly recording: boolean;
  readonly refusal: Refusal | undefined;
  readonly message: string | undefined;
  readonly onTryAgain: (() => void) | undefined;
  readonly onStartRecording: () => void;
  readonly onRecorded: (recording: CompletedChordRecording, event?: KeyboardEvent) => void;
  readonly onReset: () => void;
}

/** What a reset control restores, including every alternative for one command. */
export function describeShippedChords(chords: readonly string[]): string {
  return chords.length === 0
    ? "no chord"
    : chords.map((chord) => formatChordForPlatform(chord, HOST_KEYBOARD_CONVENTION)).join(" or ");
}

/** Each control names the command it changes so it can be found in a screen reader's button list. */
export function KeybindingRowBody(props: KeybindingRowBodyProps): ReactNode {
  const { row, recording } = props;
  const recorder = useRef<HTMLButtonElement>(null);
  const [heldModifiers, setHeldModifiers] = useState<readonly string[]>([]);
  return (
    <>
      <div className="meridian-keymap__head">
        <div className="meridian-keymap__text">
          <span className="meridian-keymap__title">{row.title}</span>
          {row.description === undefined ? null : (
            <p className="meridian-settings-page__row-description">{row.description}</p>
          )}
        </div>
        <div className="meridian-keymap__keys">
          {recording ? (
            <span className="meridian-keymap__recording-hint">
              {heldModifiers.length === 0 ? (
                "Press the chord to use…"
              ) : (
                <ChordHint chord={`${heldModifiers.join("+")}+…`} />
              )}
            </span>
          ) : (
            <ChordChoices chords={row.chords} />
          )}
          <div className="meridian-keymap__controls">
            <button
              ref={recorder}
              disabled={!props.canEdit}
              type="button"
              className={
                "meridian-keymap__record meridian-action-button meridian-action-button--small " +
                "meridian-action-button--outline"
              }
              aria-pressed={recording}
              aria-label={`Rebind ${row.title}`}
              onClick={(event) => {
                setHeldModifiers([]);
                if (recording) {
                  props.onRecorded({ outcome: "canceled" });
                  return;
                }
                event.currentTarget.focus();
                props.onStartRecording();
              }}
              onBlur={() => {
                if (recording) {
                  setHeldModifiers([]);
                  props.onRecorded({ outcome: "canceled" });
                }
              }}
              onKeyDown={(event) => {
                if (!recording) {
                  return;
                }
                // Keep Space and Enter from activating the button during capture.
                event.preventDefault();
                event.stopPropagation();
                const read = readChordFromEvent(event.nativeEvent);
                if (read.outcome === "incomplete") {
                  setHeldModifiers(read.heldModifiers);
                  return;
                }
                setHeldModifiers([]);
                props.onRecorded(read, event.nativeEvent);
              }}
              onKeyUp={(event) => {
                if (!recording) {
                  return;
                }
                // Releasing Shift can leave other modifiers held.
                event.preventDefault();
                event.stopPropagation();
                setHeldModifiers(readHeldModifiersFromEvent(event.nativeEvent));
              }}
            >
              Rebind
            </button>
            {row.overridden ? (
              <button
                type="button"
                className="meridian-keymap__reset meridian-action-button meridian-action-button--small"
                disabled={!props.canEdit}
                aria-label={
                  `Reset ${row.title} to ${describeShippedChords(row.shippedChords)}, ` +
                  "the chord the app ships"
                }
                onClick={() => {
                  // Reset disappears when the shipped chord is restored.
                  recorder.current?.focus();
                  props.onReset();
                }}
              >
                Reset
              </button>
            ) : null}
          </div>
        </div>
      </div>
      {row.unavailableReason === undefined ? null : (
        <p className="meridian-keymap__unavailable">{row.unavailableReason}</p>
      )}
      {props.message === undefined ? null : (
        <p className="meridian-keymap__message">{props.message}</p>
      )}
      {props.refusal === undefined ? null : (
        <InlineRefusal {...props.refusal} isQuiet onTryAgain={props.onTryAgain} />
      )}
    </>
  );
}

function ChordChoices({ chords }: { readonly chords: readonly string[] }): ReactNode {
  if (chords.length === 0) {
    return <span className="meridian-keymap__unbound">No chord</span>;
  }
  return chords.map((chord, index) => (
    <Fragment key={chord}>
      {index === 0 ? null : " or "}
      <ChordHint chord={chord} />
    </Fragment>
  ));
}
