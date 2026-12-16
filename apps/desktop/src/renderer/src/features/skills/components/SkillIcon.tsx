import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { CATALOG_ICONS as MARKS } from "#renderer/styles/catalog-icons.js";

/** The skill's tile, or the same set of marks as a picker on an editable folder. */
export function SkillIcon({
  icon,
  onPick,
}: {
  readonly icon: string | null;
  readonly onPick?: (icon: string | null) => void;
}): React.JSX.Element {
  const selected = MARKS.find(([name]) => name === icon) ?? MARKS[0];
  if (onPick === undefined) {
    return (
      <span className="meridian-skills-tile">
        <Glyph name={selected[0]} title={selected[1]} />
      </span>
    );
  }
  return (
    <div className="meridian-skills-inline" role="group" aria-label="Icon">
      {MARKS.map(([name, label]) => (
        <HoverLabel key={name} textRole="name" text={label}>
          <button
            type="button"
            className="meridian-skills-choice"
            aria-pressed={selected[0] === name}
            onClick={() => onPick(name === MARKS[0][0] ? null : name)}
          >
            <Glyph name={name} />
          </button>
        </HoverLabel>
      ))}
    </div>
  );
}
