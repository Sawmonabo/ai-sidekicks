import type { ArtifactListEntry } from "@ai-sidekicks/contracts/artifacts/operations";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatClockTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import "./ArtifactRow.css";

/** Open the stored plan or the chat's latest file in the session that listed it. */
export function ArtifactRow({
  row,
  open,
}: {
  readonly row: ArtifactListEntry;
  readonly open: (row: ArtifactListEntry) => void;
}): React.JSX.Element {
  const locale = useClockLocale();
  const { createdAt } = row.manifest;
  const name = row.kind === "plan" ? row.title : row.path;
  return (
    <button type="button" className="meridian-inspector-artifact" onClick={() => open(row)}>
      <Chip label={row.kind === "plan" ? "Plan" : "File"} />
      <WireFigure value={name} hoverLabel={name} truncate />
      <span className="meridian-inspector-artifact__stamp">
        <WireFigure
          value={formatClockTime(createdAt, locale)}
          hoverLabel={formatZonedDateTime(createdAt, locale)}
        />
        {row.kind === "plan" ? " · " + (row.state === "handedOff" ? "handed on" : row.state) : null}
      </span>
    </button>
  );
}
