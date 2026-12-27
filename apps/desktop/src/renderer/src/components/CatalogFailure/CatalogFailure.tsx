import "./CatalogFailure.css";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";

/** A folder, list or field refusal, answered at the control it belongs to. */
export function CatalogFailure(props: {
  readonly words: string;
  readonly attempt?: unknown;
  readonly retry?: (() => void) | undefined;
}): React.JSX.Element {
  return (
    <AnnouncedLine
      element="div"
      politeness="assertive"
      className="meridian-catalog-failure"
      words={props.words}
      attempt={props.attempt}
    >
      <span>{props.words}</span>
      {props.retry && <TryAgainButton onPress={props.retry} />}
    </AnnouncedLine>
  );
}
