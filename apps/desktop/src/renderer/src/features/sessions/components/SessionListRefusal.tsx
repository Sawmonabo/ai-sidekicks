import { useLayoutEffect, useRef, useState } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import type { ProjectListState } from "#renderer/store/projects/list.js";

/** One manual press can retry both lists. Say a new failure once, only when it arrives. */
export function SessionListRefusal({
  code,
  detail,
  className,
  refusalRef,
  sessions,
  projects,
}: {
  readonly code: string;
  readonly detail: string;
  readonly className?: string;
  readonly refusalRef: React.RefCallback<HTMLDivElement>;
  readonly sessions?: FailedRead<SessionDirectoryState> | undefined;
  readonly projects?: FailedRead<ProjectListState> | undefined;
}): React.JSX.Element {
  const [attempt, setAttempt] = useState(0);
  const session = sessions?.state;
  const project = projects?.state;
  const pending = useRef<{ session?: typeof session; project?: typeof project }>({});
  useLayoutEffect(() => {
    const waiting = pending.current;
    if (
      (waiting.session && session && waiting.session !== session) ||
      (waiting.project && project && waiting.project !== project)
    ) {
      pending.current = {};
      setAttempt((count) => count + 1);
    } else {
      if (!session) waiting.session = undefined;
      if (!project) waiting.project = undefined;
    }
  }, [session, project]);
  const retrySessions = session?.retryStanding === "spent" ? sessions : undefined;
  const retryProjects = project?.retryStanding === "spent" ? projects : undefined;
  const onTryAgain =
    retrySessions || retryProjects
      ? () => {
          pending.current = { session: retrySessions?.state, project: retryProjects?.state };
          retrySessions?.retry();
          retryProjects?.retry();
        }
      : undefined;
  return (
    <div ref={onTryAgain ? refusalRef : undefined} className={className}>
      <InlineRefusal
        isQuiet
        code={code}
        detail={detail}
        onTryAgain={onTryAgain}
        attempt={attempt}
      />
    </div>
  );
}

interface FailedRead<State> {
  readonly state: Extract<State, { status: "failed" }>;
  readonly retry: () => void;
}
