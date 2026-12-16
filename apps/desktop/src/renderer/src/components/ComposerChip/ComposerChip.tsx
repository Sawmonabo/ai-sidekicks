import { useContext, type ReactNode } from "react";
import { createPortal } from "react-dom";

import { ComposerChipOverflow } from "./context.js";

/** Give a value its control name in overflow, keeping its natural width in the measured strip. */
export function ComposerChip(props: {
  readonly name: string;
  readonly value: ReactNode;
  readonly children: (content: ReactNode) => React.JSX.Element;
}): React.JSX.Element {
  const overflow = useContext(ComposerChipOverflow);
  if (overflow === null) {
    return props.children(props.value);
  }
  return (
    <>
      <span className="meridian-composer-chip">{props.value}</span>
      {createPortal(
        props.children(
          <>
            <span className="meridian-composer-chip__name">{props.name}</span>
            <span className="meridian-composer-chip__value">{props.value}</span>
          </>,
        ),
        overflow,
      )}
    </>
  );
}
