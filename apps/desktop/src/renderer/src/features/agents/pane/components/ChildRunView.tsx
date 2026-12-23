import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { parseInstant } from "#renderer/lib/instant.js";
import { dateTimeFormatFor } from "#renderer/lib/intl-formatter-cache.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { formatCompactCount, formatUsdMicros } from "#renderer/lib/wire/figures.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import { childControls, childConversation } from "#renderer/registries/transcript/child.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ChildRunDisclosure } from "../child-run-expansion.js";
import {
  linkMemberKeyOf,
  memberKeyOf,
  parentKeyOf,
  type ChildRunTreeRow,
} from "../child-run-tree.js";
import { useChildTranscript } from "../hooks/useChildTranscript.js";
import { AgentMark } from "#renderer/components/AgentIdentity/AgentIdentity.js";

/** One child in the Sidekicks pane, with its own conversation, controls and sibling navigation. */
export function ChildRunView(props: {
  readonly context: PaneContextOf<"agents"> | undefined;
  readonly parentStore: SessionStore;
  readonly disclosure: ChildRunDisclosure;
  readonly row: ChildRunTreeRow;
  readonly isLatestRun: boolean;
  readonly rows: readonly ChildRunTreeRow[];
  readonly hueTokenName: string | undefined;
  readonly definition: React.ComponentProps<typeof AgentMark>["definition"];
  readonly onOpen: (link?: ChildRunLink) => void;
}): React.JSX.Element {
  const { row, rows, onOpen, disclosure, context } = props;
  const child = row.link;
  const { head, childRunId } = child;
  const name = head.agentName;
  const siblings = rows.filter(({ link }) => parentKeyOf(link) === parentKeyOf(child));
  const ancestors = new Map<number, ChildRunLink>();
  let position = head.ancestry.length - 1;
  let parent = parentKeyOf(child);
  for (let index = rows.indexOf(row) - 1; index >= 0; index -= 1) {
    const candidate = rows[index]!;
    if (candidate.key !== parent) continue;
    const key = linkMemberKeyOf(candidate.link);
    while (position >= 0 && memberKeyOf(head.ancestry[position]!) !== key) position -= 1;
    if (position < 0) break;
    ancestors.set(position, candidate.link);
    position -= 1;
    parent = parentKeyOf(candidate.link);
  }
  const place = siblings.indexOf(row);
  const before = siblings[place - 1];
  const after = siblings[place + 1];
  const locale = useClockLocale();
  const provider = useProviderName(head.providerName);
  const started = parseInstant(head.startedAt).epochMilliseconds;
  const page = disclosure.expansionFor(childRunId);
  const { readPage } = disclosure;
  const sessionStore = useChildTranscript(
    props.parentStore,
    child,
    disclosure,
    page,
    props.isLatestRun,
  );
  const [isFollowing, setFollowing] = useState(() => !isRunSettled(child.state));
  const [isFocused, setFocused] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    const node = root.current;
    if (node !== null && node.ownerDocument.activeElement === node.ownerDocument.body) {
      node.focus({ preventScroll: true });
    }
  }, [childRunId]);
  const isReading = page.status === "expanding" || page.status === "summarized";
  useEffect(() => {
    if (isFollowing && page.status === "expanded" && page.hasUnreadEntries) {
      readPage(childRunId, page.nextCursor);
    }
  }, [childRunId, page, readPage, isFollowing]);
  const conversation =
    context === undefined ? undefined : { context, child, sessionStore, isFocused };
  const refusal = page.refusal;
  return (
    <div
      ref={root}
      className="meridian-child-view"
      tabIndex={-1}
      onFocusCapture={() => setFocused(true)}
      onBlurCapture={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setFocused(false);
      }}
    >
      <nav aria-label="Sidekicks" className="meridian-child-runs__bar">
        <button type="button" onClick={() => onOpen()}>
          Sidekicks
        </button>
        {name === null ? null : (
          <>
            <span>›</span>
            <span title={head.nickname}>{name}</span>
          </>
        )}
        {before === undefined ? null : (
          <button type="button" aria-label="Previous sidekick" onClick={() => onOpen(before.link)}>
            ‹
          </button>
        )}
        {after === undefined ? null : (
          <button type="button" aria-label="Next sidekick" onClick={() => onOpen(after.link)}>
            ›
          </button>
        )}
        <button type="button" onClick={() => onOpen()}>
          All
        </button>
      </nav>
      <header>
        <div className="meridian-child-runs__line">
          <AgentMark definition={props.definition} fallbackHue={props.hueTokenName} />
          {name === null ? null : <span title={head.nickname}>{name}</span>}
        </div>
        {head.ask === null ? null : (
          <div className="meridian-child-runs__task" title={head.ask}>
            {head.ask}
          </div>
        )}
        <div className="meridian-child-runs__foot">
          {[
            provider,
            head.modelId,
            head.effort,
            formatCompactCount(head.tokens, locale) + " tokens",
            formatUsdMicros(head.spendUsdMicros),
            started === undefined
              ? undefined
              : "started " + dateTimeFormatFor("clockMinute", locale).format(started),
          ]
            .filter((part) => part !== undefined)
            .join(" · ")}
        </div>
        <nav aria-label="Ancestry" className="meridian-child-runs__bar">
          {head.ancestry.map((member, index) => {
            const ancestor = ancestors.get(index);
            if (ancestor === undefined && (index > 0 || member.kind !== "agent")) return null;
            const key = ancestor?.childRunId ?? memberKeyOf(member);
            return (
              <button key={key} type="button" onClick={() => onOpen(ancestor)}>
                {ancestor?.head.agentName ?? "Lead"}
              </button>
            );
          })}
        </nav>
      </header>
      {refusal === undefined ? null : (
        <div className="meridian-child-runs__failed">
          This sidekick&apos;s record could not be read ·{" "}
          {refusalCause(refusal.code, undefined, refusal.detail)}
          <TryAgainButton onPress={() => readPage(childRunId, page.afterCursor)} />
        </div>
      )}
      {page.afterCursor === undefined && !page.hasUnreadEntries ? null : (
        <div className="meridian-child-runs__bar">
          {page.afterCursor === undefined ? null : (
            <button
              type="button"
              disabled={isReading}
              onClick={() => {
                setFollowing(false);
                readPage(childRunId);
              }}
            >
              First page
            </button>
          )}
          {!page.hasUnreadEntries ? null : (
            <button
              type="button"
              disabled={isReading}
              onClick={() => readPage(childRunId, page.nextCursor)}
            >
              Next page
            </button>
          )}
        </div>
      )}
      {isReading && page.entries.length === 0 ? (
        <div>Loading this sidekick&apos;s work…</div>
      ) : conversation === undefined ? null : (
        childConversation.renderer()?.({
          ...conversation,
          messageAnchorCursor: isFollowing ? undefined : page.entries[0]?.cursor,
          readChildPage: (afterCursor) => {
            setFollowing(false);
            readPage(childRunId, afterCursor);
          },
        })
      )}
      {conversation === undefined ? null : childControls.renderer()?.(conversation)}
    </div>
  );
}
