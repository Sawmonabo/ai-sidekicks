import { useState } from "react";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { requestLabel, requestRepository } from "#renderer/lib/change-request.js";
import { failedActWords } from "#renderer/lib/code-words.js";
import { placedPath } from "#renderer/lib/place.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { projectDestinationOf } from "#renderer/services/daemon/folder.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { actionFailure } from "../../acts/failure.js";
import { useLinkedSessions, type LinkedReview } from "../hooks/useLinkedSessions.js";
import { useReviewAct } from "../hooks/useReviewAct.js";
import type { HostedReview } from "../review.js";
import "./LinkedSessions.css";

/** A branch match is a suggestion. Only stored relationships belong to the linked list. */
export function LinkedSessions({ review, reload }: LinkedSessionsProps): React.JSX.Element {
  const [open, setOpen] = useState(false);
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>Linked sessions</summary>
      {open && <SessionChoices review={review} reload={reload} />}
    </details>
  );
}

interface LinkedSessionsProps {
  readonly review: LinkedReview;
  readonly reload: (() => void) | undefined;
}

function SessionChoices({ review, reload }: LinkedSessionsProps): React.JSX.Element {
  const { bridge, session, sessionId, identity, request } = review;
  const { openSession } = useSessionDestinations();
  const { pending, reading, run, clear } = useReviewAct(session, identity.url);
  const [selected, select] = useState("");
  const list = useLinkedSessions(review);
  const chosen = list.choices.find((item) => item.row.sessionId === selected);
  const label = ({ row, project }: (typeof list.choices)[number]) =>
    [
      sessionDisplayTitleOf(row).text,
      project?.name,
      row.shape === "project" ? row.branch : undefined,
      row.state === "archived" ? "Archived" : undefined,
    ]
      .filter(Boolean)
      .join(" · ");
  function entry(item: (typeof list.choices)[number]) {
    const title = label(item);
    const id = item.row.sessionId;
    return (
      <div key={id} className="meridian-review__line">
        {id === sessionId ? (
          <bdi>{title} · This session</bdi>
        ) : (
          <button type="button" className="meridian-clickable-word" onClick={() => openSession(id)}>
            <bdi>{title}</bdi>
          </button>
        )}
        {item.linked && item.onBranch && <span>On branch</span>}
      </div>
    );
  }
  return (
    <div className="meridian-review-links">
      {list.listFailure ? (
        <InlineRefusal
          isQuiet
          code="linked-sessions"
          detail="Couldn't load linked sessions"
          onTryAgain={list.retry}
        />
      ) : list.waiting ? (
        <LoadingNotice clock={list.clock} title="Loading…" />
      ) : (
        <>
          {list.linked.length ? list.linked.map(entry) : <span>No linked sessions</span>}
          {list.branch.length > 0 && (
            <section>
              <h3 className="meridian-review__heading">
                On branch · <bdi>{request?.headBranch}</bdi>
              </h3>
              {list.branch.map(entry)}
            </section>
          )}
          {review.canEdit && request && (list.choices.length > 0 || pending) && (
            <div className="meridian-review__line">
              <select
                className="meridian-form__input"
                aria-label="Existing session"
                disabled={pending}
                value={chosen?.row.sessionId ?? ""}
                onChange={(event) => {
                  select(event.currentTarget.value);
                  clear();
                }}
              >
                <option value="" disabled>
                  Choose session…
                </option>
                {list.choices.map((item) => (
                  <option key={item.row.sessionId} value={item.row.sessionId}>
                    {label(item)}
                  </option>
                ))}
              </select>
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={!chosen || pending}
                onClick={() => {
                  if (!chosen) return;
                  run(
                    () =>
                      callDaemon(bridge, "git.changeRequest.link", {
                        sessionId: chosen.row.sessionId,
                        target: { kind: "url", url: identity.url },
                      }),
                    () => {
                      select("");
                      list.refresh();
                    },
                  );
                }}
              >
                Link session
              </button>
            </div>
          )}
          {reading.status === "refused" && (
            <InlineRefusal
              code="link-session"
              detail={failedActWords("link session", actionFailure(reading.refusal))}
              attempt={reading}
              action={
                <button type="button" className="meridian-clickable-word" onClick={clear}>
                  Dismiss
                </button>
              }
            />
          )}
        </>
      )}
      {!review.canEdit ? null : reload ? (
        <button type="button" className="meridian-clickable-word" onClick={reload}>
          Reload to open a draft at the latest commit
        </button>
      ) : !request ? null : list.projectFailure ? (
        <InlineRefusal
          isQuiet
          code="request-projects"
          detail="Couldn't load projects"
          onTryAgain={list.retryProjects}
        />
      ) : list.waitingForProjects ? (
        !list.waiting && <LoadingNotice clock={list.clock} title="Loading projects…" />
      ) : list.targets.length ? (
        <DraftChoice
          key={JSON.stringify([request.headCommitId, request.reviewContext])}
          identity={identity}
          request={request}
          targets={list.targets}
        />
      ) : (
        <span>
          No attached checkout · <bdi>{requestRepository(identity)}</bdi>
        </span>
      )}
    </div>
  );
}

function DraftChoice({
  identity,
  request,
  targets,
}: {
  readonly identity: HostedReview["identity"];
  readonly request: HostedReview["request"];
  readonly targets: ReturnType<typeof useLinkedSessions>["targets"];
}): React.JSX.Element {
  const { headCommitId, reviewContext } = request;
  const { openDraft } = useSessionDestinations();
  const [mount, choose] = useState("");
  const [boundMount, setBoundMount] = useState<RepoMountId>();
  const selected =
    targets.length === 1
      ? targets[0]
      : targets.find((target) => target.project.repoMountId === mount);
  const isolated = !selected?.atHead || !boundMount || selected.project.repoMountId !== boundMount;
  const label = requestLabel(identity.hostKind, identity.number);
  return (
    <section className="meridian-review-links">
      <h3 className="meridian-review__heading">
        New session · {label} · <code>{headCommitId.slice(0, 8)}</code>
      </h3>
      {targets.length > 1 ? (
        <select
          className="meridian-form__input"
          aria-label="Attached project"
          value={selected?.project.repoMountId ?? ""}
          onChange={(event) => {
            choose(event.currentTarget.value);
            setBoundMount(undefined);
          }}
        >
          <option value="" disabled>
            Choose project…
          </option>
          {targets.map(({ project }) => (
            <option key={project.projectId} value={project.repoMountId}>
              {project.name} · {placedPath(project.folderPath, project.place)}
            </option>
          ))}
        </select>
      ) : (
        selected && (
          <bdi>
            {selected.project.name} ·{" "}
            {placedPath(selected.project.folderPath, selected.project.place)}
          </bdi>
        )
      )}
      <div className="meridian-review__line">
        {selected?.atHead ? (
          <label>
            <input
              type="checkbox"
              checked={isolated}
              onChange={(event) =>
                setBoundMount(
                  event.currentTarget.checked ? undefined : selected.project.repoMountId,
                )
              }
            />{" "}
            New isolated worktree
          </label>
        ) : (
          <span>New isolated worktree</span>
        )}
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={!selected}
          onClick={() => {
            if (!selected) return;
            const project = projectDestinationOf(selected.project);
            openDraft({
              ...project,
              name: project.name + " · " + label + " · " + headCommitId.slice(0, 8),
              executionMode: isolated ? "provisionedWorktree" : "boundRoot",
              requestHead: { request: identity, headCommitId, reviewContext },
            });
          }}
        >
          Open draft
        </button>
      </div>
    </section>
  );
}
