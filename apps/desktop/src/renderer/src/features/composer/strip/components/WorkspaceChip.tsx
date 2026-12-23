import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";

/** A draft and the session it opens name their working folder the same way. */
export function WorkspaceChip(props: {
  readonly projectName?: string | undefined;
}): React.JSX.Element {
  const { projectName } = props;
  return (
    <span className="meridian-composer-chip meridian-composer-strip__workspace">
      <Glyph name="workspace" size={GLYPH_SIZE_ROW} />
      {projectName === undefined ? (
        "Session workspace"
      ) : (
        <WireFigure value={projectName} hoverLabel={projectName} truncate />
      )}
    </span>
  );
}
