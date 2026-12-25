import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

/** Open one named file or the whole change set from the transcript's folded files. */
export function OpenInReview({
  onOpen,
  path,
  hasSeparator,
}: {
  readonly onOpen: () => void;
  readonly path?: string;
  readonly hasSeparator: boolean;
}): React.JSX.Element {
  const button = (
    <button type="button" className="meridian-link-button" onClick={onOpen}>
      Open in Review <span aria-hidden="true">→</span>
    </button>
  );
  return (
    <>
      {hasSeparator ? <span aria-hidden="true">·</span> : null}
      {path === undefined ? (
        button
      ) : (
        <HoverLabel text={path} textRole="description">
          {button}
        </HoverLabel>
      )}
    </>
  );
}
