import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { NOTIFICATION_CONTROLS } from "../controls.js";
import { useState } from "react";
import type {
  AttentionDeliveryChannel,
  AttentionDeliveryOutcome,
} from "@ai-sidekicks/contracts/attention";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { outcomeWords, refusalWords } from "../outcome.js";

/** Send one test to the saved destination, even when scheduled delivery is off. */
export function DeliveryTest(props: {
  readonly bridge: PlatformBridge;
  readonly channel: AttentionDeliveryChannel;
  readonly lastOutcome: AttentionDeliveryOutcome | null;
  readonly disabled: boolean;
  readonly microsoft?: boolean;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { bridge, channel, lastOutcome, disabled, microsoft = false, refresh } = props;
  const control =
    channel === "webAddress" ? NOTIFICATION_CONTROLS.testMessage : NOTIFICATION_CONTROLS.testEmail;
  const locale = useClockLocale();
  const [status, setStatus] = useState<{ words: string; failed: boolean }>();
  const last = outcomeWords(lastOutcome, channel, microsoft, locale, false);
  useAnnounceWhenChanged(
    last,
    lastOutcome && lastOutcome.result !== "delivered" ? "assertive" : "polite",
    {
      isReadSettlement: true,
    },
  );
  const [pending, setPending] = useState(false);
  async function send(): Promise<void> {
    setPending(true);
    setStatus(undefined);
    const reply = await callDaemon(bridge, "attention.delivery.test", { channel });
    setPending(false);
    setStatus({
      words:
        reply.status === "served"
          ? outcomeWords(reply.value.outcome, channel, microsoft, locale, true)
          : reply.refusal.code === "attention.delivery.storeUnavailable"
            ? `Nothing sent · ${refusalWords(reply.refusal)}`
            : refusalWords(reply.refusal),
      failed: reply.status === "refused" || reply.value.outcome.result !== "delivered",
    });
    refresh();
  }
  return (
    <>
      <div className="meridian-delivery-fields" tabIndex={-1} {...settingsControlAnchor(control)}>
        <button
          className="meridian-settings-page__action meridian-action-button"
          type="button"
          disabled={disabled || pending}
          onClick={() => void send()}
        >
          {control.label}
        </button>
        <AnnouncedLine
          element="span"
          words={pending ? "Sending…" : (status?.words ?? "")}
          attempt={status}
          politeness={status?.failed ? "assertive" : "polite"}
        />
      </div>
      <p className="meridian-settings-page__aside">{last}</p>
    </>
  );
}
