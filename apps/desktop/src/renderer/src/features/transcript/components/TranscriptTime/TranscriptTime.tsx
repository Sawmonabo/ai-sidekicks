import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { formatClockTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import "./TranscriptTime.css";

/** A short local time with the full date and zone on hover. */
export function TranscriptTime({ instant }: { readonly instant: string }): React.JSX.Element {
  const locale = useClockLocale();
  return (
    <HoverLabel text={formatZonedDateTime(instant, locale)} textRole="description">
      <time className="meridian-transcript-time" dateTime={instant}>
        {formatClockTime(instant, locale, "minute")}
      </time>
    </HoverLabel>
  );
}
