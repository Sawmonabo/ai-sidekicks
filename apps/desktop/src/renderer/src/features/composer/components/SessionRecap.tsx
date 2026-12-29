import { useContext, useId, useLayoutEffect, useRef, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionRecapText } from "@ai-sidekicks/contracts/session/recap";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { observeElementResize } from "#renderer/lib/element-resize.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { isScreenBehindList } from "#renderer/store/window/store.js";
import { ComposerLeadContext } from "../chips/hooks/useComposerLead.js";
import { draftLineIn } from "../draft-line/caret.js";
import { useSessionRecap } from "../hooks/useSessionRecap.js";
import "./SessionRecap.css";

/** Only a conversation actually selected before focus leaves can ask for a recap. */
export function SessionRecap(props: RecapProps): React.JSX.Element | null {
  const { isCommandTarget } = useSessionViews();
  const selected = useWindowStore(
    props.frameStore,
    (state) =>
      routeSessionId(state.route) === props.sessionStore.sessionId && !isScreenBehindList(state),
  );
  const context = useContext(ComposerLeadContext);
  const lead = context?.lead;
  const account = context?.account;
  const sessionId = readSessionId(props.sessionStore.sessionId);
  if (
    !selected ||
    !isCommandTarget ||
    props.bridge.remote ||
    props.bridge.web ||
    !sessionId ||
    !lead ||
    lead.pendingSwitch ||
    context?.change.isWriting ||
    !account?.accountId ||
    account.needsLogin ||
    account.credentialGeneration === undefined
  )
    return null;
  // A different binding, payer or sign-in must see a fresh foreground visit first.
  return (
    <SelectedSession
      key={JSON.stringify([
        sessionId,
        lead.agentId,
        lead.binding,
        account.accountId,
        account.credentialGeneration,
      ])}
      {...props}
      sessionId={sessionId}
    />
  );
}

type RecapProps = Pick<ComposerProps, "bridge" | "frameStore" | "sessionStore"> & {
  readonly idle: boolean;
};

function SelectedSession(
  props: RecapProps & { readonly sessionId: SessionId },
): React.JSX.Element | null {
  const { recap, dismiss } = useSessionRecap(props);
  useAnnounceWhenChanged(recap ? "Recap available" : undefined, "polite", { attempt: recap });
  return recap ? <RecapLine recap={recap} dismiss={dismiss} /> : null;
}

function RecapLine({
  recap,
  dismiss,
}: {
  readonly recap: SessionRecapText;
  readonly dismiss: () => void;
}): React.JSX.Element {
  const body = useRef<HTMLDivElement>(null);
  const id = useId();
  const [expanded, setExpanded] = useState(false);
  const [clipped, setClipped] = useState(false);
  useLayoutEffect(() => {
    const text = body.current;
    if (!text) return;
    const measure = (): void => setClipped(text.scrollHeight > text.clientHeight);
    measure();
    return observeElementResize(text, measure);
  }, [expanded, recap]);
  return (
    <section className="meridian-composer-recap" aria-label="Recap">
      <div
        className="meridian-composer-recap__body"
        ref={body}
        id={id}
        data-expanded={expanded}
        tabIndex={expanded && clipped ? 0 : undefined}
      >
        <strong>Recap</strong> {recap.summary}
        {recap.nextAction && (
          <span>
            <strong>Next</strong> {recap.nextAction}
          </span>
        )}
      </div>
      {(clipped || expanded) && (
        <HoverLabel text={expanded ? "Collapse recap" : "Expand recap"} textRole="name">
          <button
            type="button"
            className="meridian-icon-action meridian-composer-recap__action"
            aria-expanded={expanded}
            aria-controls={id}
            onClick={() => setExpanded(!expanded)}
          >
            <Glyph name="chevron-down" />
          </button>
        </HoverLabel>
      )}
      <HoverLabel text="Dismiss recap" textRole="name">
        <button
          type="button"
          className="meridian-icon-action meridian-composer-recap__action"
          onClick={(event) => {
            const button = event.currentTarget;
            const card = button.closest<HTMLElement>(".meridian-session-screen__composer");
            if (card && button.ownerDocument.activeElement === button)
              draftLineIn(card)?.focus({ preventScroll: true });
            dismiss();
          }}
        >
          <Glyph name="close" />
        </button>
      </HoverLabel>
    </section>
  );
}
