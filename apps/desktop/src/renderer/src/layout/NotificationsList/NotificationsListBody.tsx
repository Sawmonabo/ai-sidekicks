import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { Clock } from "#renderer/lib/clock.js";
import { WAITING_ON_YOU_WORDS } from "#renderer/lib/conversation-status.js";
import { formatCount, formatWireString } from "#renderer/lib/wire/figures.js";
import type { NotificationsListProps } from "./NotificationsList.js";
import type { BellReading } from "#renderer/store/attention/bell.js";
import { ATTENTION_SUBJECT, type AttentionReading } from "#renderer/store/attention/summary.js";
import { NotificationEntryList } from "./NotificationEntryList.js";

/**
 * The list body: a `Waiting on you` group with its count over an `Earlier` group, newest first in
 * each. A group with no entries is not drawn, and with no entries at all nothing is drawn. While
 * the read is out it draws its loading line, and a failed read its line with `Try again`.
 */
export function NotificationsListBody(props: {
  readonly reading: BellReading;
  readonly isForeground: boolean;
  readonly activeId: string | undefined;
  readonly clock: Clock;
  readonly nowMilliseconds: number;
  readonly onOpen: NotificationsListProps["onOpen"];
}): React.JSX.Element | null {
  const { reading } = props;
  if (reading.phase === "reading") {
    return <LoadingNotice clock={props.clock} placement="block" title="Loading…" />;
  }
  if (reading.phase === "failed")
    return <ReadFailure reading={reading} foreground={props.isForeground} />;
  const { waiting, earlier } = reading.summary;
  if (waiting.length === 0 && earlier.length === 0 && !reading.failures?.length) {
    return null;
  }
  return (
    <>
      {reading.failures?.map(
        ({ source, failure }) =>
          failure && (
            <ReadFailure
              key={source.machineId}
              reading={failure}
              foreground={props.isForeground}
              name={source.name}
            />
          ),
      )}
      {waiting.length === 0 ? null : (
        <section className="meridian-attention__group" aria-label={WAITING_ON_YOU_WORDS}>
          <h3 className="meridian-attention__group-title">
            {WAITING_ON_YOU_WORDS} <span>{formatCount(waiting.length)}</span>
          </h3>
          <NotificationEntryList
            sources={reading.sources}
            items={waiting}
            activeId={props.activeId}
            nowMilliseconds={props.nowMilliseconds}
            onOpen={props.onOpen}
          />
        </section>
      )}
      {earlier.length === 0 ? null : (
        <section className="meridian-attention__group" aria-label="Earlier">
          <h3 className="meridian-attention__group-title">Earlier</h3>
          <NotificationEntryList
            sources={reading.sources}
            items={earlier}
            activeId={props.activeId}
            nowMilliseconds={props.nowMilliseconds}
            onOpen={props.onOpen}
          />
        </section>
      )}
    </>
  );
}

function ReadFailure({
  reading,
  foreground,
  name,
}: {
  reading: Extract<AttentionReading, { phase: "failed" }>;
  foreground: boolean;
  name?: string | undefined;
}): React.JSX.Element {
  const subject = name ? ATTENTION_SUBJECT + " on " + formatWireString(name) : ATTENTION_SUBJECT;
  return (
    <InlineRefusal
      code={reading.refusal.code}
      detail={"Couldn't load " + subject}
      isQuiet
      isStanding={!foreground || reading.retryStanding === "retrying"}
      attempt={reading.refusal}
      onTryAgain={reading.readAgain}
    />
  );
}
