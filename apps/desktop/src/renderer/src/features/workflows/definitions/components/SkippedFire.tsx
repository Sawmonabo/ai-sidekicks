import { useState } from "react";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { figurePart, joinFigureSentence } from "#renderer/lib/figure-sentence.js";
import { formatClockTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";

/** The occurrence and the start of the run it overlapped, on the row and its trigger. */
export function SkippedFire(props: {
  readonly definition: WorkflowDefinitionSummary;
  readonly locale: string;
  readonly inInspector?: boolean;
}): React.JSX.Element | null {
  const { locale } = props;
  const { name, lastSkippedFire: skip } = props.definition;
  const time = (at: string) =>
    figurePart("wire", formatClockTime(at, locale), formatZonedDateTime(at, locale));
  const parts = skip && [
    time(skip.scheduledAt),
    " skipped · the ",
    time(skip.runningSince),
    " run was still going",
  ];
  // Only a new occurrence is news. A rename or a clock change updates the drawn words alone.
  const occurrence = {
    scheduledAt: skip?.scheduledAt,
    words: parts ? `${name} · ${joinFigureSentence(parts)}` : null,
  };
  const [report, setReport] = useState(occurrence);
  if (report.scheduledAt !== occurrence.scheduledAt) setReport(occurrence);
  useAnnounceWhenChanged(report.words, "polite", {
    isReadSettlement: true,
    attempt: report.scheduledAt,
  });
  if (!parts) return null;
  const line = (
    <small>
      <FigureSentence parts={parts} />
    </small>
  );
  return props.inInspector ? (
    <fieldset>
      <legend>Last skipped fire</legend>
      {line}
    </fieldset>
  ) : (
    line
  );
}
