import type { WorkflowMissedFire } from "@ai-sidekicks/contracts/workflow/run/trigger";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatDateTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";

/** The schedule's decision can precede a start, or overlap can prevent the start altogether. */
export function MissedFire(props: {
  readonly fire: WorkflowMissedFire;
  readonly locale: string;
  readonly inRun?: boolean;
}): React.JSX.Element {
  const { fire, locale } = props;
  const outcome =
    fire.disposition === "skip" ? "Skipped" : props.inRun ? "Caught up" : "Catch up once";
  return (
    <>
      <WireFigure
        value={formatDateTime(fire.scheduledAt, locale)}
        hoverLabel={formatZonedDateTime(fire.scheduledAt, locale)}
      />
      {" · "}
      {outcome}
    </>
  );
}
