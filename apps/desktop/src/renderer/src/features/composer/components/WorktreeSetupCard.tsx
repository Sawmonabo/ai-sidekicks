import "./WorktreeSetupCard.css";

import { useEffect, useMemo, useState, type ReactNode } from "react";

import type { WorktreeId } from "@ai-sidekicks/contracts/worktree/lifecycle";
import type {
  WorktreeSetupStatus,
  WorktreeSetupStepState,
} from "@ai-sidekicks/contracts/worktree/setup";
import { WORKTREE_SETUP_STREAM } from "#shared/daemon/streams.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { TRANSIENT_STATUS_DURATION_MS } from "#renderer/lib/transient-status.js";
import { formatUnitDuration, formatWireString } from "#renderer/lib/wire/figures.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useWorktreeStream } from "#renderer/services/daemon/hooks/useWorktreeStream.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { payloadOf } from "#renderer/store/session/entities/vocabulary.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectStandingEvents } from "#renderer/store/session/selectors.js";

/** Follow the newest tree's setup even when its creation has scrolled out of the transcript. */
export function WorktreeSetupCard(props: SetupProps): ReactNode {
  const events = useSessionStore(props.sessionStore, selectStandingEvents);
  const created = events.find((event) => event.kind === "worktree.created");
  const id = created === undefined ? undefined : payloadOf(created, "worktree.created")?.worktreeId;
  return id === undefined ? null : (
    <SetupSteps {...props} key={id} worktreeId={heldIdAsWireId<WorktreeId>(id)} />
  );
}

type SetupProps = Pick<ComposerProps, "sessionStore" | "bridge" | "frameStore">;

const STEP_WORDS: Record<WorktreeSetupStepState, string> = {
  pending: "Pending",
  running: "Running",
  succeeded: "✓ Succeeded",
  failed: "Failed",
};

function finished(status: WorktreeSetupStatus): boolean {
  return status.state === "notRun" || status.state === "succeeded";
}

function SetupSteps(props: SetupProps & { readonly worktreeId: WorktreeId }): ReactNode {
  const { worktreeId, bridge, sessionStore, frameStore } = props;
  const request = useMemo(() => ({ worktreeId }), [worktreeId]);
  const { reply, retry } = useWorktreeStream(bridge, WORKTREE_SETUP_STREAM, request, finished);
  const directory = useSessionDirectory(sessionDirectoryFeedFor(bridge));
  const session = listedSessionOf(directory, sessionStore.sessionId);
  const projectId = session?.shape === "project" ? session.projectId : undefined;
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [wasVisible, setWasVisible] = useState(false);
  const clock = useClock();
  const state = reply?.status === "served" ? reply.value.state : undefined;
  useEffect(() => {
    if (state === "running" || state === "failed") setWasVisible(true);
    if (state !== "succeeded" || !wasVisible) return undefined;
    const handle = clock.scheduleTimeout(() => setWasVisible(false), TRANSIENT_STATUS_DURATION_MS);
    return () => clock.cancel(handle);
  }, [state, clock, wasVisible]);
  if (reply === undefined) return null;
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail="Couldn't load worktree setup"
        onTryAgain={retry}
        isQuiet
      />
    );
  }
  if (state === "notRun") return null;
  if (state === "succeeded") {
    return wasVisible ? (
      <AnnouncedLine element="span" words="Worktree ready" politeness="polite" />
    ) : null;
  }
  const { steps } = reply.value;
  return (
    <section className="meridian-composer-worktree-setup" aria-label="Worktree setup">
      <ol>
        {steps.map((step, index) => (
          <li key={index}>
            <WireFigure value={step.label} /> · {STEP_WORDS[step.state]}
            {step.elapsedMs === undefined ? null : ` · ${formatUnitDuration(step.elapsedMs)}`}
            {step.error === undefined ? null : (
              <InlineRefusal isQuiet code="worktree-setup-failed" detail={step.error} />
            )}
            {step.output === undefined ? null : <pre>{formatWireString(step.output)}</pre>}
          </li>
        ))}
      </ol>
      <div className="meridian-composer-worktree-setup__actions">
        {state !== "failed" ? null : (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => {
              setFailure(undefined);
              setPending(true);
              void callDaemon(bridge, "worktree.setup.retry", request).then((answer) => {
                setPending(false);
                if (answer.status === "refused") setFailure(answer.refusal.detail);
              });
            }}
          >
            Retry
          </button>
        )}
        {projectId === undefined ? null : (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() =>
              frameStore.navigate({ kind: "settings", page: "projects", selection: projectId })
            }
          >
            Edit setup steps
          </button>
        )}
      </div>
      {failure === undefined ? null : (
        <InlineRefusal code="worktree-retry-refused" detail={failure} />
      )}
    </section>
  );
}
