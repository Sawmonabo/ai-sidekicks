import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionAddress } from "@ai-sidekicks/contracts/session/methods";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { placedPath } from "#renderer/lib/place.js";
import { formatCount, formatDateTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { sessionContextFeed } from "#renderer/services/daemon/session/context-reading.js";
import { useBranchContext } from "#renderer/services/daemon/session/hooks/useBranchContext.js";
import { NO_INSPECTED_CHECKOUT_SENTENCE } from "#renderer/services/daemon/session/workspace.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSharedFeedState } from "#renderer/store/hooks/useSharedFeedState.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { useInspectedWorkspace } from "../hooks/useInspectedWorkspace.js";
import { SessionTags } from "./SessionTags.js";
import { useInspectorHeading } from "../hooks/useInspectorHeading.js";

const HEALTH = {
  healthy: "Healthy",
  unreachable: "Can't be reached",
  identityMismatch: "A different repository now",
} as const;

/** Facts about the live workspace and the session that owns it, including its inbox addresses. */
export function InspectedEntity({
  session,
  attach,
  conversion,
  repository,
  projectName,
  muted,
  providerName,
  settings,
  accountName,
}: {
  readonly session: SessionStore;
  readonly attach: React.JSX.Element | null;
  readonly conversion: React.JSX.Element | null;
  readonly repository: ReturnType<typeof useInspectedWorkspace>;
  readonly projectName: string | undefined;
  readonly muted: boolean | undefined;
  readonly providerName: string | undefined;
  readonly settings: readonly {
    readonly id: string;
    readonly label: string;
    readonly enabled: boolean;
  }[];
  readonly accountName: string | undefined;
}): React.JSX.Element {
  const heading = useInspectorHeading<HTMLHeadingElement>(session, "status");
  const locale = useClockLocale();
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const identity = useSessionStore(session, (state) => state.identity);
  const feed = sessionContextFeed(usePlatformBridge(), session, sessionId);
  const liveTags = useSharedFeedState(feed, undefined, (state) => state?.tags);
  const liveAddresses = useSharedFeedState(feed, undefined, (state) => state?.addresses);
  const addresses = liveAddresses ?? identity?.addresses ?? [];
  const { read, state } = repository;
  const checkout = state.kind === "loaded" ? state.value : undefined;
  const mount = checkout?.mount;
  const path = checkout?.workspace.fsRoot;
  const displayPath = path ? placedPath(path, mount?.place) : undefined;
  const name = projectName ?? mount?.displayName ?? mount?.canonicalRoot;

  return (
    <section aria-label="Identity">
      <h3 tabIndex={-1} ref={heading}>
        Identity
      </h3>
      <Fact label="Repo">
        {attach ? (
          <span>No repository attached · {attach}</span>
        ) : name && checkout ? (
          <Text value={name} />
        ) : state.kind === "not-loaded" ? (
          <span>Loading…</span>
        ) : state.kind === "loaded" ? (
          <span>{NO_INSPECTED_CHECKOUT_SENTENCE}</span>
        ) : null}
      </Fact>
      {conversion}
      {state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail="Couldn't load repositories"
          attempt={state.refusal}
          isQuiet
          onTryAgain={
            state.retryStanding === "spent" ? () => read.refresh("user-request") : undefined
          }
        />
      ) : null}
      {mount && checkout ? (
        <>
          <Fact label="Path">
            {displayPath ? (
              <WireFigure value={displayPath} truncate />
            ) : (
              <span>{checkout.workspace.lastError ?? "Preparing folder…"}</span>
            )}
          </Fact>
          {attach === null && mount.vcsType === "git" && mount.health.status === "healthy" ? (
            <BranchFacts session={session} sessionId={sessionId} />
          ) : null}
          <Fact label="Mount">
            <span>{HEALTH[mount.health.status]}</span>
          </Fact>
        </>
      ) : null}
      {identity ? (
        <Fact label="Created">
          <WireFigure
            value={formatDateTime(identity.createdAt, locale)}
            hoverLabel={formatZonedDateTime(identity.createdAt, locale)}
            truncate
          />
        </Fact>
      ) : null}
      {providerName ? (
        <Fact label="Provider">
          <Text value={providerName} />
        </Fact>
      ) : null}
      {accountName ? (
        <Fact label="Account">
          <Text value={accountName} />
        </Fact>
      ) : null}
      {settings.map(({ id, label, enabled }) => (
        <Fact key={id} label={label}>
          <span>{enabled ? "on" : "off"}</span>
        </Fact>
      ))}
      {identity ? (
        <>
          <Fact label="Notifications">
            <span>{(muted ?? identity.muted) ? "Muted" : "Not muted"}</span>
          </Fact>
          {addresses.map((inbox) => (
            <Address
              key={placedPath(inbox.address, inbox.place)}
              inbox={inbox}
              showPlace={addresses.length > 1}
            />
          ))}
          <Fact label="Tags">
            <SessionTags
              key={sessionId}
              session={session}
              sessionId={sessionId}
              tags={liveTags ?? identity.tags}
            />
          </Fact>
        </>
      ) : null}
    </section>
  );
}

function Fact({
  label,
  children,
}: {
  readonly label: string;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  return (
    <div className="meridian-inspector__row">
      <span className="meridian-inspector__label">{label}</span>
      {children}
    </div>
  );
}

function Text({ value }: { readonly value: string }): React.JSX.Element {
  return (
    <HoverLabel text={value} textRole="visible-text">
      <span className="meridian-inspector__name">{value}</span>
    </HoverLabel>
  );
}

function Address({
  inbox: { address, place },
  showPlace,
}: {
  readonly inbox: SessionAddress;
  readonly showPlace: boolean;
}): React.JSX.Element {
  const copy = useClipboardCopy(() => ({ text: address }));
  const label = typeof place === "object" ? place.distro : "Windows";
  return (
    <Fact label="Address">
      <span className="meridian-inspector__row">
        <WireFigure value={showPlace ? label + " · " + address : address} truncate />
        <CopyButton label="Copy address" clipboardCopy={copy} />
      </span>
    </Fact>
  );
}

function BranchFacts({
  session,
  sessionId,
}: {
  readonly session: SessionStore;
  readonly sessionId: SessionId;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const { state, read } = useBranchContext(bridge, session, sessionId, true);
  if (state.kind === "failed")
    return (
      <InlineRefusal
        code={state.refusal.code}
        detail={refusedActWords("load branch", state.refusal)}
        isQuiet
        attempt={state.refusal}
        onTryAgain={
          state.retryStanding === "spent" ? () => read?.refresh("user-request") : undefined
        }
      />
    );
  if (state.kind === "not-loaded") return <Fact label="Branch">Loading…</Fact>;
  const { headBranch, baseBranch, aheadOfBase, behindBase } = state.value;
  return (
    <>
      <Fact label="Branch">
        <WireFigure value={headBranch} truncate />
      </Fact>
      <Fact label="Against base">
        <span className="meridian-inspector__row">
          <WireFigure value={baseBranch} truncate />
          <WireFigure
            value={"↑ " + formatCount(aheadOfBase) + " ↓ " + formatCount(behindBase)}
            hoverLabel={
              formatCount(aheadOfBase) + " ahead · " + formatCount(behindBase) + " behind"
            }
          />
        </span>
      </Fact>
    </>
  );
}
