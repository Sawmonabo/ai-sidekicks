import "./FilePathLabel.css";

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";

/** Keep the file name visible when a path must lose its leading folders. */
export function FilePathLabel({
  path,
  rowHasLabel = false,
  nameOnly = false,
}: {
  readonly path: string;
  readonly rowHasLabel?: boolean;
  readonly nameOnly?: boolean;
}): React.JSX.Element {
  const split = path.lastIndexOf("/") + 1;
  const label = (
    <span className="meridian-file-path">
      {split > 0 && (
        <span
          className={nameOnly ? "meridian-visually-hidden" : "meridian-file-path__folder"}
          data-hover-label-overflow=""
        >
          <bdi>{path.slice(0, split)}</bdi>
        </span>
      )}
      <span className="meridian-file-path__name" data-hover-label-overflow="">
        <bdi>{path.slice(split)}</bdi>
      </span>
    </span>
  );
  return rowHasLabel ? (
    label
  ) : (
    <HoverLabel text={path} textRole="visible-text">
      {label}
    </HoverLabel>
  );
}
