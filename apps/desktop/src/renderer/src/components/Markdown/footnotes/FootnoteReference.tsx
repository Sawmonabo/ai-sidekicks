import { createContext, useContext } from "react";

interface FootnoteLinks {
  readonly numbers: ReadonlyMap<string, number>;
  readonly reveal: (number: number) => void;
}

/** The ordered notes of one message and the reader's way to reach one. */
export const FootnoteNavigation: React.Context<FootnoteLinks | undefined> = createContext<
  FootnoteLinks | undefined
>(undefined);

/** What one footnote marker shows and whether its definition has arrived. */
export interface FootnoteReferenceProps {
  readonly identifier: string;
  readonly label: string;
  readonly isDefined: boolean;
  readonly isInert: boolean;
}

/** A bracketed reference, pressable only where this same body draws its definition. */
export function FootnoteReference(props: FootnoteReferenceProps): React.JSX.Element {
  const navigation = useContext(FootnoteNavigation);
  const number = navigation?.numbers.get(props.identifier);
  const marker = number ?? props.label;
  return (
    <sup
      className="meridian-markdown__footnote"
      data-defined={props.isDefined ? "true" : "false"}
      data-identifier={props.identifier}
      data-label={props.label}
      aria-label={`Footnote ${String(marker)}`}
    >
      {navigation === undefined || number === undefined || props.isInert ? (
        props.label
      ) : (
        <button
          type="button"
          className="meridian-markdown__reference"
          aria-label={`Go to footnote ${String(number)}`}
          onClick={() => navigation.reveal(number)}
        >
          [{number}]
        </button>
      )}
    </sup>
  );
}
