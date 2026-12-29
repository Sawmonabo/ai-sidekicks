import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { childUsageWords } from "#renderer/lib/child-run-words.js";
import { parseInstant } from "#renderer/lib/instant.js";
import { dateTimeFormatFor } from "#renderer/lib/intl-formatter-cache.js";
import { isRunSettled } from "#renderer/lib/run-state.js";
import { formatCount, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import { childControls, childConversation } from "#renderer/registries/transcript/child.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ChildRunDisclosure } from "../child-run-expansion.js";
import { linkMemberKeyOf, memberKeyOf, type ChildRunTreeRow } from "../child-run-tree.js";
import { useChildTranscript } from "../hooks/useChildTranscript.js";
import { openAgentsPane } from "../navigation.js";
import { HelperMoveFailure } from "./ChildRunList.js";
import { AgentMark } from "#renderer/components/AgentIdentity/AgentIdentity.js";

/** One child in the Sidekicks pane, with its own conversation, controls and ancestry. */
export function ChildRunView(props: {
  readonly context: PaneContextOf<"agents"> | undefined;
  readonly parentStore: SessionStore;
  readonly steerFocus: React.RefObject<string | undefined>;
  readonly disclosure: ChildRunDisclosure;
  readonly row: ChildRunTreeRow;
  readonly runs: readonly ChildRunLink[];
  readonly stopFailure: string | undefined;
  readonly rows: readonly ChildRunTreeRow[];
  readonly hueTokenName: string | undefined;
  readonly definition: React.ComponentProps<typeof AgentMark>["definition"];
  readonly onOpen: (link?: ChildRunLink) => void;
}): React.JSX.Element {
  const { row, rows, onOpen, disclosure, context } = props;
  const child = row.link;
  const { head, childRunId } = child;
  const ask = head.ask ?? head.task;
  const turn = props.runs.findIndex((link) => link.childRunId === childRunId);
  const previousRun = props.runs[turn - 1];
  const nextRun = props.runs[turn + 1];
  const name = head.agentName;
  const ancestors = new Map<number, ChildRunLink>();
  let position = head.ancestry.length - 1;
  let parent = row.parentKey;
  const selectedIndex = rows.indexOf(row);
  const liveChildren = new Set<string>();
  if (child.state === "interrupted") {
    for (
      let index = selectedIndex + 1;
      index < rows.length && rows[index]!.depth > row.depth;
      index += 1
    ) {
      const descendant = rows[index]!.link;
      if (!isRunSettled(descendant.state)) liveChildren.add(descendant.childHandle);
    }
  }
  for (let index = selectedIndex - 1; index >= 0; index -= 1) {
    const candidate = rows[index]!;
    if (candidate.key !== parent) continue;
    const key = linkMemberKeyOf(candidate.link);
    while (position >= 0 && memberKeyOf(head.ancestry[position]!) !== key) position -= 1;
    if (position < 0) break;
    ancestors.set(position, candidate.link);
    position -= 1;
    parent = candidate.parentKey;
  }
  const clock = useClock();
  const locale = useClockLocale();
  const provider = useProviderName(head.providerName);
  const started = parseInstant(head.startedAt).epochMilliseconds;
  const page = disclosure.expansionFor(childRunId);
  const { readPage } = disclosure;
  const { sessionStore, liveStart } = useChildTranscript(
    props.parentStore,
    child,
    disclosure,
    page,
    nextRun === undefined,
  );
  const live = !isRunSettled(child.state);
  const [isFollowing, setFollowing] = useState(live);
  // A steer may resume the same helper without replacing this view or its run id.
  useEffect(() => {
    if (live) setFollowing(true);
  }, [live]);
  const [isFocused, setFocused] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const { steerFocus } = props;
  const { childHandle } = child;
  useLayoutEffect(() => {
    const node = root.current;
    if (node === null) return;
    const active = node.ownerDocument.activeElement;
    const field = node.querySelector<HTMLTextAreaElement>("[data-child-steer]");
    const resume = steerFocus.current === childHandle;
    steerFocus.current = undefined;
    if (resume && field && active === node.ownerDocument.body) {
      field.focus({ preventScroll: true });
    } else if (
      active === node.ownerDocument.body ||
      active?.getAttribute("data-open-child") === childRunId ||
      (!node.contains(active) && node.closest(".meridian-pane--agents")?.contains(active))
    ) {
      node.focus({ preventScroll: true });
    }
    // A resumed run replaces the view in the same commit. Never restore focus on
    // a later visit or if the person left the field before this view closed.
    return () => {
      if (!node.querySelector("[data-child-steer]")?.matches(":focus")) return;
      steerFocus.current = childHandle;
      queueMicrotask(() => {
        if (steerFocus.current === childHandle) steerFocus.current = undefined;
      });
    };
  }, [childRunId, childHandle, steerFocus]);
  const isReading = page.status === "expanding" || page.status === "summarized";
  useEffect(() => {
    if (isFollowing && page.status === "expanded" && page.hasUnreadEntries) {
      readPage(childRunId, page.nextCursor);
    }
  }, [childRunId, page, readPage, isFollowing]);
  const conversation =
    context === undefined ? undefined : { context, child, sessionStore, isFocused };
  // A steer targets the agent's queue, even from an older run. A late reply must never
  // reopen a view the person has already left.
  const followSteer =
    context?.entity?.kind === "run" &&
    child.kind === "run" &&
    (isRunSettled(child.state) || nextRun !== undefined)
      ? () => {
          if (root.current !== null) {
            openAgentsPane(context.frameStore, sessionStore.sessionId, {
              kind: "agent",
              id: child.agentId,
            });
          }
        }
      : undefined;
  const refusal = page.refusal;
  const hasDocument = refusal === undefined || page.entries.length !== 0 || liveStart !== undefined;
  return (
    <div
      ref={root}
      className="meridian-child-view"
      data-child-run-id={childRunId}
      tabIndex={-1}
      onFocusCapture={() => setFocused(true)}
      onBlurCapture={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setFocused(false);
      }}
    >
      <header>
        <div className="meridian-child-runs__line">
          <AgentMark definition={props.definition} fallbackHue={props.hueTokenName} />
          {name === null ? null : (
            <HoverLabel
              text={head.nickname ?? name}
              textRole={
                head.nickname === undefined || head.nickname === name
                  ? "visible-text"
                  : "description"
              }
            >
              <span className="meridian-child-runs__name">{name}</span>
            </HoverLabel>
          )}
        </div>
        {ask === null ? null : (
          <HoverLabel text={ask} textRole="visible-text">
            <div className="meridian-child-runs__task">{ask}</div>
          </HoverLabel>
        )}
        {props.stopFailure === undefined ? null : (
          <span className="meridian-child-runs__failed">{props.stopFailure}</span>
        )}
        <HelperMoveFailure child={child} />
        <div className="meridian-child-runs__foot">
          {[
            provider,
            head.modelId,
            head.effort === undefined ? undefined : effortWord(head.effort),
            childUsageWords(head, locale),
          ]
            .filter((part) => part !== undefined)
            .join(" · ")}
          {started === undefined ? null : (
            <>
              {" · "}
              <HoverLabel text={formatZonedDateTime(head.startedAt, locale)} textRole="description">
                <span>started {dateTimeFormatFor("clockMinute", locale).format(started)}</span>
              </HoverLabel>
            </>
          )}
        </div>
        <nav aria-label="Ancestry" className="meridian-child-runs__bar">
          {head.ancestry.map((member, index) => {
            const ancestor = ancestors.get(index);
            if (ancestor === undefined && (index > 0 || member.kind !== "agent")) return null;
            const key = ancestor?.childRunId ?? memberKeyOf(member);
            const label = ancestor === undefined ? "Lead" : ancestor.head.agentName;
            return label === null ? (
              <HoverLabel key={key} text="Open parent sidekick" textRole="name">
                <button type="button" onClick={() => onOpen(ancestor)}>
                  <Glyph name="agent" />
                </button>
              </HoverLabel>
            ) : (
              <button key={key} type="button" onClick={() => onOpen(ancestor)}>
                {label}
              </button>
            );
          })}
        </nav>
        {props.runs.length > 1 && (
          <nav aria-label="Runs" className="meridian-child-runs__bar">
            <span>
              Run {formatCount(turn + 1, locale)} of {formatCount(props.runs.length, locale)}
            </span>
            {previousRun && (
              <button type="button" onClick={() => onOpen(previousRun)}>
                Previous run
              </button>
            )}
            {nextRun && (
              <button type="button" onClick={() => onOpen(nextRun)}>
                Next run
              </button>
            )}
          </nav>
        )}
      </header>
      {refusal === undefined ? null : (
        <div className="meridian-child-runs__failed">
          This sidekick&apos;s record could not be read ·{" "}
          {refusalCause(refusal.code, undefined, refusal.detail)}
          <TryAgainButton onPress={() => readPage(childRunId, page.retryAfterCursor)} />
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
        <LoadingNotice clock={clock} title="Loading…" />
      ) : conversation === undefined || !hasDocument ? null : (
        childConversation.renderer()?.({
          ...conversation,
          messageAnchorCursor: isFollowing ? undefined : (page.entries[0]?.cursor ?? liveStart),
          readChildPage: (afterCursor) => {
            setFollowing(false);
            readPage(childRunId, afterCursor);
          },
        })
      )}
      {conversation === undefined
        ? null
        : childControls.renderer()?.({
            ...conversation,
            liveChildren: liveChildren.size,
            onSteerQueued: followSteer,
          })}
    </div>
  );
}
