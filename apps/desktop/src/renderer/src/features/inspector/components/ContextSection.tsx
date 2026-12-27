import { useState } from "react";
import { useSharedFeedState } from "#renderer/store/hooks/useSharedFeedState.js";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionContextCategory } from "@ai-sidekicks/contracts/session/inspector";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatCompactCount, formatCount, formatPercent } from "#renderer/lib/wire/figures.js";
import { sessionContextFeed } from "#renderer/services/daemon/session/context-reading.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useInspectorHeading } from "../hooks/useInspectorHeading.js";

/** Read the ring's figures without deriving a used count from the provider's buckets. */
export function ContextSection({
  session,
  providerName,
}: {
  readonly session: SessionStore;
  readonly providerName: string | undefined;
}): React.JSX.Element {
  const heading = useInspectorHeading<HTMLHeadingElement>(session, "context");
  const clock = useClock();
  const bridge = usePlatformBridge();
  const feed = sessionContextFeed(bridge, session, heldIdAsWireId<SessionId>(session.sessionId));
  const frame = useSharedFeedState(feed, undefined, (state) => state?.frame);
  const reading = frame?.kind === "read" ? frame.reading : undefined;
  const usage = reading?.usage;
  const breakdown = usage?.breakdown;
  return (
    <section aria-label="Context">
      <header className="meridian-inspector__row">
        <h3 ref={heading} tabIndex={-1}>
          Context
        </h3>
        {usage?.exceeded ? (
          <span>Window exceeded</span>
        ) : reading && reading.windowTokens !== null && usage ? (
          <WireFigure
            value={
              formatCompactCount(usage.usedTokens) +
              " / " +
              formatCompactCount(reading.windowTokens) +
              " · " +
              formatPercent(Math.round(usage.usedPercent) / 100)
            }
            hoverLabel={formatCount(usage.usedTokens) + " / " + formatCount(reading.windowTokens)}
            truncate
          />
        ) : reading && reading.windowTokens !== null ? (
          <WireFigure
            value={formatCompactCount(reading.windowTokens) + " token window"}
            hoverLabel={formatCount(reading.windowTokens) + " tokens"}
          />
        ) : null}
      </header>
      {frame === undefined ? (
        <LoadingNotice clock={clock} placement="inline" title="Loading…" />
      ) : frame.kind === "lost" ? (
        <span className="meridian-inspection__note">
          Couldn't load context{" "}
          {frame.retryStanding === "spent" ? (
            <TryAgainButton onPress={() => feed.reread()} />
          ) : null}
        </span>
      ) : null}
      {breakdown?.kind === "buckets" ? (
        <ul className="meridian-inspector__list">
          {breakdown.categories.map((bucket, index) => (
            <Bucket key={bucket.name + index} bucket={bucket} />
          ))}
        </ul>
      ) : breakdown?.kind === "totals" ? (
        <>
          <TokenRow name="Cached input" tokens={breakdown.cachedInputTokens} />
          <TokenRow name="Input" tokens={breakdown.inputTokens} />
          <TokenRow name="Output" tokens={breakdown.outputTokens} />
          <TokenRow name="Reasoning" tokens={breakdown.reasoningTokens} />
          {providerName ? <span>{providerName} reports totals, not what is in them.</span> : null}
        </>
      ) : null}
    </section>
  );
}

function Bucket({ bucket }: { readonly bucket: SessionContextCategory }): React.JSX.Element {
  const [open, setOpen] = useState(false);
  const { name, parts, kind, tokens } = bucket;
  const label =
    name === "Custom agents" ? "Custom sidekicks" : name === "MCP tools" ? "Tool servers" : name;
  return (
    <li data-deferred={kind === "deferred"}>
      {parts?.length ? (
        <>
          <button
            type="button"
            className="meridian-disclosure-trigger meridian-inspector__bucket"
            aria-expanded={open}
            onClick={() => setOpen(!open)}
          >
            <TokenRow name={label} tokens={tokens} />
          </button>
          {open ? (
            <ul className="meridian-inspector__list">
              {parts.map((part, index) => (
                <li key={part.name + index}>
                  <TokenRow {...part} />
                </li>
              ))}
            </ul>
          ) : null}
        </>
      ) : (
        <TokenRow name={label} tokens={tokens} />
      )}
    </li>
  );
}

function TokenRow({
  name,
  tokens,
}: {
  readonly name: string;
  readonly tokens: number;
}): React.JSX.Element {
  return (
    <span className="meridian-inspector__row">
      <HoverLabel text={name} textRole="visible-text">
        <span className="meridian-inspector__name">{name}</span>
      </HoverLabel>
      <WireFigure value={formatCompactCount(tokens)} hoverLabel={formatCount(tokens)} />
    </span>
  );
}
