import { useCallback, useLayoutEffect, useRef, useState } from "react";
import type { ChangeRequestIdentity, GitHostKind } from "@ai-sidekicks/contracts/git/hosting";
import type { ChangeRequestLink } from "@ai-sidekicks/contracts/git/links";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useRowVisibility, type ObserveRow } from "#renderer/hooks/useRowVisibility.js";
import { useChangeRequests } from "#renderer/services/daemon/session/hooks/useChangeRequests.js";
import { linkTarget, requestRepository, requestWords } from "#renderer/lib/change-request.js";
import { failedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { actionFailure } from "../../acts/failure.js";
import type { useReviewRequests } from "../hooks/useReviewRequests.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import type { ReviewSession } from "../review.js";

/** A link and a branch match for the same page occupy one row. */
export function RequestPicker({
  review,
  links,
  choices,
  linking,
  setLinking,
  canEdit,
  refresh,
}: {
  readonly review: ReviewSession;
  readonly links: readonly ChangeRequestLink[] | undefined;
  readonly choices: ReturnType<typeof useReviewRequests>;
  readonly linking: boolean;
  readonly setLinking: (value: boolean) => void;
  readonly canEdit: boolean;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { selected, choose, others, branchKind, branchUrls } = choices;
  const observe = useRowVisibility(".meridian-review__facts");
  const unlinked = selected && !choices.link && !branchUrls.has(selected.url);
  function row(identity: ChangeRequestIdentity, status?: string) {
    return (
      <RequestRow
        key={identity.url}
        review={review}
        observe={observe}
        identity={identity}
        status={status}
        selected={selected?.url === identity.url}
        choose={(target) => {
          setLinking(false);
          choose(target);
        }}
      />
    );
  }
  return (
    <section>
      <div className="meridian-review__line">
        {!!links?.length && <h3 className="meridian-review__heading">Linked to this session</h3>}
        {canEdit && !linking && (
          <button
            className="meridian-clickable-word"
            type="button"
            onClick={() => setLinking(true)}
          >
            Link…
          </button>
        )}
      </div>
      {canEdit && linking && (
        <LinkForm
          review={review}
          kind={branchKind}
          close={() => setLinking(false)}
          linked={(identity) => {
            refresh();
            setLinking(false);
            choose(identity);
          }}
        />
      )}
      {links?.map((link) =>
        row(
          link.request,
          [
            branchUrls.has(link.request.url) && "Current branch",
            link.paused ? "Watch paused" : link.watch !== "off" ? "Watching" : undefined,
          ]
            .filter(Boolean)
            .join(" · "),
        ),
      )}
      {unlinked && selected && links && (
        <>
          <h3 className="meridian-review__heading">Not linked</h3>
          {row(selected)}
        </>
      )}
      {others.length > 0 && <h3 className="meridian-review__heading">Current branch</h3>}
      {others.map(({ identity }) => row(identity))}
    </section>
  );
}

// Only visible choices need a live title and checks. The selected detail shares this feed.
function RequestRow({
  review,
  observe,
  identity,
  status,
  selected,
  choose,
}: {
  readonly review: ReviewSession;
  readonly observe: ObserveRow;
  readonly identity: ChangeRequestIdentity;
  readonly status: string | undefined;
  readonly selected: boolean;
  readonly choose: (request: ChangeRequestIdentity) => void;
}): React.JSX.Element {
  const [visible, setVisible] = useState(false);
  const measure = useCallback(
    (element: HTMLButtonElement | null) => (element ? observe(element, setVisible) : undefined),
    [observe],
  );
  const host = useChangeRequests(
    review.bridge,
    review.sessionId,
    visible || selected ? identity : undefined,
    "full",
  );
  const detail = host.detail;
  const failed = detail?.checks.filter((check) => check.status === "failure").length;
  const words = requestWords(identity.hostKind);
  return (
    <button
      ref={measure}
      type="button"
      className="meridian-review__request meridian-diff-pane__toggle"
      aria-pressed={selected}
      onClick={() => choose(identity)}
    >
      <bdi>{requestRepository(identity)}</bdi>
      <span>
        {words.prefix}
        {identity.number}
      </span>
      {detail && <bdi>{detail.title}</bdi>}
      {host.failed || (host.received && !detail) ? (
        <span>Unavailable</span>
      ) : detail && detail.state !== "open" ? (
        <span>{detail.state}</span>
      ) : failed ? (
        <span>
          {failed} failed {failed === 1 ? "check" : "checks"}
        </span>
      ) : detail?.requestedReviewers.length ? (
        <span>Review requested</span>
      ) : null}
      {status && <span>{status}</span>}
    </button>
  );
}

function LinkForm({
  review,
  kind,
  linked,
  close,
}: {
  readonly review: ReviewSession;
  readonly kind: GitHostKind | undefined;
  readonly linked: (identity: ChangeRequestIdentity) => void;
  readonly close: () => void;
}): React.JSX.Element {
  const { bridge, session, sessionId } = review;
  const { pending, reading, run, clear } = useReviewAct(session, sessionId);
  const [input, setInput] = useState("");
  const [invalid, setInvalid] = useState(false);
  const field = useRef<HTMLInputElement>(null);
  useLayoutEffect(() => field.current?.focus(), []);
  const name = kind ? requestWords(kind).name : "Pull or merge request";
  return (
    <form
      onKeyDown={(event) => {
        if (event.key !== "Escape" || pending || event.nativeEvent.isComposing) return;
        event.preventDefault();
        event.stopPropagation();
        close();
      }}
      onSubmit={(event) => {
        event.preventDefault();
        if (pending) return;
        const target = linkTarget(input);
        if (!target) {
          setInvalid(true);
          return;
        }
        run(
          () => callDaemon(bridge, "git.changeRequest.link", { sessionId, target }),
          (link) => linked(link.request),
        );
      }}
    >
      <div className="meridian-review__line">
        <input
          ref={field}
          className="meridian-form__input meridian-review__address"
          aria-label={name + " URL or number"}
          placeholder={name + " URL or number"}
          value={input}
          disabled={pending}
          onChange={(event) => {
            setInput(event.currentTarget.value);
            setInvalid(false);
            clear();
          }}
        />
        <button
          className="meridian-clickable-word"
          type="submit"
          disabled={pending || !input.trim()}
        >
          Link
        </button>
        <button
          className="meridian-clickable-word"
          type="button"
          disabled={pending}
          onClick={close}
        >
          Cancel
        </button>
      </div>
      {invalid && (
        <InlineRefusal
          code="request-address"
          detail="Couldn't link · Enter a URL or request number"
        />
      )}
      {reading.status === "refused" && (
        <InlineRefusal
          code="request-link"
          detail={failedActWords("link", actionFailure(reading.refusal))}
          attempt={reading}
        />
      )}
    </form>
  );
}
