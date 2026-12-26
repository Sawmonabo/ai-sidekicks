import { useContext, useRef } from "react";

import { RevealFocusContext } from "../LazyBody/reveal-focus-transfer.js";
import { TryAgainButton } from "../TryAgainButton/TryAgainButton.js";
import { AnnouncedLine } from "../AnnouncedLine/AnnouncedLine.js";

/** A failed part can be retried, while one item in a larger view simply names what failed. */
export interface RenderFailureCardProps {
  readonly regionName: string;
  readonly isFramed?: boolean;
  readonly onRetry: (() => void) | undefined;
}

/** Names the part that failed in its own place. Only the failure is announced. */
export function RenderFailureCard(props: RenderFailureCardProps): React.JSX.Element {
  const handoff = useContext(RevealFocusContext);
  const button = useRef<HTMLButtonElement>(null);
  const words =
    props.onRetry === undefined
      ? `Couldn't show this ${props.regionName}`
      : `Couldn't load ${props.regionName}`;
  return (
    <AnnouncedLine
      element="p"
      className="meridian-render-failure"
      words={words}
      politeness="assertive"
    >
      {words}
      {props.onRetry === undefined ? null : (
        <TryAgainButton
          ref={button}
          onPress={() => {
            if (props.isFramed) handoff?.focusBeforeRetry(button.current);
            props.onRetry?.();
          }}
        />
      )}
    </AnnouncedLine>
  );
}
