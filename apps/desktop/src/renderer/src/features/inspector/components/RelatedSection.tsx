import { Menu } from "@base-ui/react/menu";
import { useMemo, useRef, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRelatedListEntry } from "@ai-sidekicks/contracts/session/links";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { mentionActivityWords } from "#renderer/lib/conversation-status.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { sessionMentions } from "#renderer/store/session/mentions.js";
import { useRelatedSessions } from "../hooks/useRelatedSessions.js";

/** Keep the strongest relationship visible even when a manually added link is removed. */
export function RelatedSection({
  sessionId,
}: {
  readonly sessionId: SessionId;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const destinations = useSessionDestinations();
  const { related, refusal, retry } = useRelatedSessions(sessionId);
  const feed = sessionDirectoryFeedFor(bridge);
  const directory = useSessionDirectory(feed);
  const [query, setQuery] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const add = useRef<HTMLButtonElement>(null);
  const choosing = query !== undefined;
  const current = sessionDirectoryFeeds.isCurrent(feed, directory);
  const candidates = useMemo(() => {
    if (!choosing || !current) return [];
    const linked = new Set(related?.filter((link) => link.removable).map((link) => link.sessionId));
    return sessionMentions(directory, sessionId).filter((entry) => !linked.has(entry.id));
  }, [directory, sessionId, choosing, current, related]);
  const prefix = query?.toLowerCase() ?? "";
  const matches = candidates.filter(({ text }) => text.toLowerCase().includes(prefix));
  function close(): void {
    setQuery(undefined);
    setFailure(undefined);
    add.current?.focus();
  }
  async function change(targetSessionId: SessionId, remove: boolean): Promise<void> {
    if (!remove && !sessionDirectoryFeeds.isCurrent(feed, directory)) return;
    setBusy(true);
    setFailure(undefined);
    const result = await callDaemon(bridge, remove ? "session.link.remove" : "session.link.add", {
      sessionId,
      targetSessionId,
    });
    setBusy(false);
    if (result.status === "refused") {
      setFailure(refusedActWords(remove ? "unlink session" : "link session", result.refusal));
    } else if (!remove) {
      close();
    }
  }
  return (
    <section aria-label="Related">
      <h3>Related</h3>
      {refusal ? (
        <InlineRefusal
          code={refusal.code}
          detail={refusedActWords("load related sessions", refusal)}
          isQuiet
          onTryAgain={retry}
        />
      ) : related === undefined ? (
        <LoadingNotice clock={clock} placement="inline" title="Loading…" />
      ) : related.length === 0 ? (
        <span>No related sessions yet</span>
      ) : (
        <ul className="meridian-inspector__list">
          {related.map((link) => {
            const name =
              listedSessionName(directory, link.sessionId, "lastListed") ??
              link.name ??
              "Untitled session";
            const label = relationship(link) + " " + name;
            return (
              <li className="meridian-inspector__row" key={link.sessionId}>
                <HoverLabel text={label} textRole="visible-text">
                  <button
                    type="button"
                    className="meridian-inspector__name meridian-clickable-word"
                    onClick={() => destinations.openSession(link.sessionId)}
                  >
                    {label}
                  </button>
                </HoverLabel>
                {link.removable ? (
                  <Menu.Root>
                    <Menu.Trigger
                      aria-label={"Actions for " + name}
                      className="meridian-disclosure-trigger"
                      disabled={busy}
                    >
                      <Glyph name="more" />
                    </Menu.Trigger>
                    <OverlayMenuPopup className="meridian-inspector__link-menu">
                      <Menu.Item onClick={() => void change(link.sessionId, true)}>
                        Unlink
                      </Menu.Item>
                    </OverlayMenuPopup>
                  </Menu.Root>
                ) : null}
              </li>
            );
          })}
        </ul>
      )}
      <button
        ref={add}
        type="button"
        aria-expanded={choosing}
        className="meridian-clickable-word"
        onClick={() => (choosing ? close() : setQuery(""))}
      >
        Link a session…
      </button>
      {choosing ? (
        <>
          <input
            type="search"
            ref={focusPicker}
            className="meridian-form__input"
            aria-label="Find a session"
            placeholder="Find a session"
            value={query}
            onChange={(event) => setQuery(event.currentTarget.value)}
            onKeyDown={(event) => {
              if (event.nativeEvent.isComposing) return;
              if (event.key === "Escape") {
                event.preventDefault();
                event.stopPropagation();
                close();
              } else if (event.key === "Enter" && !busy && matches[0]) {
                event.preventDefault();
                void change(matches[0].id, false);
              }
            }}
          />
          {directory.status === "failed" ? (
            <InlineRefusal
              code={directory.refusal.code}
              detail={refusedActWords("load sessions", directory.refusal)}
              isQuiet
              onTryAgain={
                directory.retryStanding === "spent"
                  ? () => sessionDirectoryFeeds.reread(feed)
                  : undefined
              }
            />
          ) : !current ? (
            <LoadingNotice clock={clock} title="Loading…" placement="inline" />
          ) : matches.length === 0 ? (
            <span>No matching sessions</span>
          ) : (
            <ul className="meridian-inspector__list meridian-inspector__matches">
              {matches.map(({ id, text, activity }) => (
                <li key={id}>
                  <button
                    type="button"
                    className="meridian-inspector__row"
                    disabled={busy}
                    onClick={() => void change(id, false)}
                  >
                    <HoverLabel text={text} textRole="visible-text">
                      <span className="meridian-inspector__name">{text}</span>
                    </HoverLabel>
                    <span>{mentionActivityWords(activity)}</span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </>
      ) : null}
      {failure ? <AnnouncedLine element="div" politeness="assertive" words={failure} /> : null}
    </section>
  );
}

function relationship(link: SessionRelatedListEntry): string {
  const { sessionIsSource, messageCount } = link;
  switch (link.kind) {
    case "started":
      return sessionIsSource ? "started" : "started by";
    case "copiedFrom":
      return sessionIsSource ? "copy of" : "copied to";
    case "asked":
      return sessionIsSource ? "asked" : "asked by";
    case "mentioned":
      return sessionIsSource ? "mentioned" : "mentioned by";
    case "messaged":
      return messageCount === undefined
        ? "messaged"
        : formatCount(messageCount) + (messageCount === 1 ? " message with" : " messages with");
    case "related":
      return "related to";
  }
}

function focusPicker(input: HTMLInputElement | null): void {
  input?.focus();
}
