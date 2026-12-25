// A keyboard chord as keycaps in the platform's spelling; glyphs are shown, words are spoken.

import "./ChordHint.css";

import { createContext, useContext } from "react";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { renderChordForPlatform } from "#renderer/lib/chord/format.js";

type BoundChordReader = (commandId: string) => string | undefined;

/** The host keyboard shared by shortcut hints and modified clicks. */
export const KeyboardConventionContext: React.Context<KeyboardConvention | undefined> =
  createContext<KeyboardConvention | undefined>(undefined);

/** The current window's effective shortcuts, including deliberate unbindings. */
export const BoundChordContext: React.Context<BoundChordReader | null> =
  createContext<BoundChordReader | null>(null);

/** Props for `ChordHint`. */
export interface ChordHintProps {
  /** A `tinykeys` chord, e.g. `"$mod+KeyK"`, or a sequence, e.g. `"g s"`. */
  readonly chord: string;
  /** Which system's keyboard to print in. Defaults to the host's. */
  readonly convention?: KeyboardConvention;
}

/** Show a command's live keycaps only while it has a binding. */
export function BoundChordHint(props: { readonly commandId: string }): React.JSX.Element | null {
  const chord = useContext(BoundChordContext)?.(props.commandId);
  return chord ? <ChordHint chord={chord} /> : null;
}

/**
 * Draws `chord` as keycaps hidden from assistive technology, plus a visually hidden spoken
 * label built from the same tokens.
 */
export function ChordHint(props: ChordHintProps): React.JSX.Element {
  const host = useContext(KeyboardConventionContext);
  const convention = props.convention ?? host;
  if (!convention) throw new Error("ChordHint needs a keyboard convention.");
  const presses = renderChordForPlatform(props.chord, convention);
  const keysPerPress = presses.map((press) => [...press.modifiers, press.key]);

  const spokenLabel = keysPerPress
    .map((keys) => keys.map((key) => key.spoken).join(" "))
    .join(", then ");

  return (
    <span className="meridian-chord">
      {/* Hidden text, not `aria-label`: that is prohibited on a role-less span (axe flags it). */}
      <span className="meridian-visually-hidden">{spokenLabel}</span>
      {keysPerPress.map((keys, pressIndex) => (
        <span
          key={`${String(pressIndex)}:${keys.map((key) => key.glyph).join("+")}`}
          className="meridian-chord__group"
          aria-hidden="true"
        >
          {pressIndex > 0 ? <span className="meridian-chord__then">then</span> : null}
          {keys.map((key, keyIndex) => (
            <kbd key={`${String(keyIndex)}:${key.glyph}`} className="meridian-chord__key">
              {key.glyph}
            </kbd>
          ))}
        </span>
      ))}
    </span>
  );
}
