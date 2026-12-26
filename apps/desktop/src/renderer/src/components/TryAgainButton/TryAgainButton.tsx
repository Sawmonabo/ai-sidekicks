// The one shape every try-again takes: a faint clickable word at the end of the line it belongs
// to, with no box, no border and no icon. A reading asked again on a person's press takes it too.

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

/** The words a try-again reads, as the line it ends names it. */
export type TryAgainWord = "Try again" | "Retry" | "Check again" | "Sign in again";

/** Props for `TryAgainButton`. */
export interface TryAgainButtonProps {
  readonly ref?: React.Ref<HTMLButtonElement>;
  /** `Try again` unless the line's own words name another. */
  readonly word?: TryAgainWord;
  readonly disabled?: boolean;
  /** Keep the button focusable and show this reason on hover or press while it waits. */
  readonly waitReason?: string | undefined;
  readonly onPress: () => void;
}

/** A faint word that asks again for what its line failed or read. */
export function TryAgainButton(props: TryAgainButtonProps): React.JSX.Element {
  const button = (
    <button
      ref={props.ref}
      type="button"
      className="meridian-clickable-word"
      disabled={props.disabled}
      aria-disabled={props.waitReason === undefined ? undefined : true}
      onClick={props.waitReason === undefined ? props.onPress : undefined}
    >
      {props.word ?? "Try again"}
    </button>
  );
  return props.waitReason === undefined ? (
    button
  ) : (
    <HoverLabel text={props.waitReason} textRole="description">
      {button}
    </HoverLabel>
  );
}
