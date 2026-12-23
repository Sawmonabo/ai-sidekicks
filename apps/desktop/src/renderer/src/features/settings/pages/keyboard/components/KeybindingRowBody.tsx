// One row of the keyboard map: what runs, the line saying what it does, on what keys, and the two
// controls that change it.
// The page composes rows, announces and owns the acts; this draws one row and reads one
// keystroke, and `readChordFromEvent` decides the recorder's grammar as a pure function.

import { Fragment, useState, type ReactNode } from "react";

import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { ChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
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

/**
 * One row: what runs, on what keys, and how to change it.
 *
 * Both controls carry the command's name in their accessible label, since a list of buttons all
 * called "Rebind" cannot be navigated by screen reader; the visible word stays inside it.
 */
export function KeybindingRowBody(props: KeybindingRowBodyProps): ReactNode {
  const { row, recording } = props;
  // The keys held while this recorder is armed. Local because it concerns one press in one
  // row; cleared by the page's `recording` flag, since no keys are held once recording stops.
  const [heldModifiers, setHeldModifiers] = useState<readonly string[]>([]);
  const heldChord = heldModifiers.join("+");
  return (
    <>
      <div className="meridian-keymap__head">
        <span className="meridian-keymap__title">{row.title}</span>
        {row.chords.length === 0 ? (
          <Nothing kind="empty" placement="inline" title="No chord" />
        ) : (
          <ChordChoices chords={row.chords} />
        )}
      </div>
      {row.description === undefined ? null : (
        <p className="meridian-settings-page__row-description">{row.description}</p>
      )}
      <div className="meridian-keymap__controls">
        <button
          type="button"
          className={
            "meridian-keymap__record meridian-action-button meridian-action-button--compact"
          }
          aria-pressed={recording}
          aria-label={recording ? `Press a chord for ${row.title}` : `Rebind ${row.title}`}
          onClick={() => {
            setHeldModifiers([]);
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
            // The press belongs to the recorder, not to the button's Space/Enter activation or
            // anything listening above.
            event.preventDefault();
            event.stopPropagation();
            const read = readChordFromEvent(event.nativeEvent);
            if (read.outcome === "incomplete") {
              // A chord in progress is drawn, so a person sees the app received `⌘` before
              // the completing key.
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
            // A release corrects the hint, or it would say "Holding ⇧" after the key is up.
            // Recomputed rather than cleared, since releasing ⇧ on the way to ⌥⇧J leaves ⌥
            // held, and read through the same function as the chord so both name modifiers alike.
            event.preventDefault();
            event.stopPropagation();
            setHeldModifiers(readHeldModifiersFromEvent(event.nativeEvent));
          }}
        >
          {recording ? "Press a chord" : "Rebind"}
        </button>
        {row.overridden ? (
          <button
            type="button"
            className={
              "meridian-keymap__reset meridian-action-button meridian-action-button--compact"
            }
            aria-label={
              `Reset ${row.title} to ${describeShippedChords(row.shippedChords)}, ` +
              "the chord the app ships"
            }
            onClick={props.onReset}
          >
            Reset
          </button>
        ) : null}
        {recording ? (
          <span className="meridian-keymap__recording-hint">
            {heldChord === "" ? (
              "Nothing held yet. Escape leaves it alone; Backspace clears it."
            ) : (
              <>
                Holding <ChordHint chord={heldChord} /> — the chord is not complete until a
                non-modifier key lands. Escape leaves it alone; Backspace clears it.
              </>
            )}
          </span>
        ) : null}
      </div>
      {row.unavailableReason === undefined ? null : (
        <p className="meridian-keymap__unavailable">{row.unavailableReason}</p>
      )}
      {props.message === undefined ? null : <p>{props.message}</p>}
      {props.refusal === undefined ? null : (
        <InlineRefusal {...props.refusal} isQuiet onTryAgain={props.onTryAgain} />
      )}
    </>
  );
}

/** Show all the ways of invoking a command on the same settings row. */
function ChordChoices({ chords }: { readonly chords: readonly string[] }): ReactNode {
  return chords.map((chord, index) => (
    <Fragment key={chord}>
      {index === 0 ? null : " or "}
      <ChordHint chord={chord} />
    </Fragment>
  ));
}
