import { placedPath } from "#renderer/lib/place.js";
import "./ProjectScope.css";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import {
  canUseProjectFolder,
  projectFolderLabel,
  projectLists,
  projectOfSession,
} from "#renderer/store/projects/list.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";

/** Start global. Offer the window's last project and a direct choice of any attached folder. */
export function ProjectScope(props: {
  readonly label: string;
  readonly description: string;
  readonly frameStore: WindowStore;
  readonly projectId: ProjectId | undefined;
  readonly onPick: (projectId: ProjectId | undefined) => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const sessionId = useWindowStore(props.frameStore, (state) => state.lastOpenedSessionId);
  const projectFeed = projectListFeedFor(bridge);
  const sessionFeed = sessionDirectoryFeedFor(bridge);
  const projects = useProjectList(projectFeed);
  const sessions = useSessionDirectory(sessionFeed, sessionId !== undefined);
  const recent =
    sessionId === undefined
      ? undefined
      : projectOfSession(projects, listedSessionOf(sessions, sessionId));
  const choices = projects.status === "served" ? projects.projects.filter(canUseProjectFolder) : [];
  const selected = choices.find((entry) => entry.projectId === props.projectId);
  const current =
    selected ?? (recent !== undefined && canUseProjectFolder(recent) ? recent : undefined);
  const isLoading =
    projects.status === "reading" || (sessionId !== undefined && sessions.status === "reading");
  return (
    <div className="meridian-project-scope-stack">
      <div className="meridian-project-scope-inline" role="group" aria-label={props.label}>
        <strong>{props.label}</strong>
        <button
          type="button"
          className="meridian-project-scope-choice"
          aria-pressed={props.projectId === undefined}
          onClick={() => props.onPick(undefined)}
        >
          Global
        </button>
        <HoverLabel
          textRole="description"
          text={current === undefined && !isLoading ? "No project is attached" : undefined}
        >
          <button
            type="button"
            className="meridian-project-scope-choice"
            aria-disabled={current === undefined}
            aria-pressed={selected !== undefined}
            onClick={current === undefined ? undefined : () => props.onPick(current.projectId)}
          >
            This project{current !== undefined && ` · ${projectFolderLabel(current)}`}
          </button>
        </HoverLabel>
        {choices.length > 0 && (
          <select
            className="meridian-form__input"
            aria-label="Choose a project"
            value={selected?.projectId ?? ""}
            onChange={(event) =>
              props.onPick(
                choices.find((entry) => entry.projectId === event.currentTarget.value)?.projectId,
              )
            }
          >
            <option value="">Choose a project…</option>
            {choices.map((entry) => (
              <option key={entry.projectId} value={entry.projectId}>
                {projectFolderLabel(entry)} · {placedPath(entry.folderPath, entry.place)}
              </option>
            ))}
          </select>
        )}
        {isLoading && <LoadingNotice title="Loading…" placement="inline" clock={clock} />}
      </div>
      {projects.status === "failed" && (
        <CatalogFailure
          words="Couldn't load projects"
          retry={
            projects.retryStanding === "spent" ? () => projectLists.reread(projectFeed) : undefined
          }
        />
      )}
      {sessionId !== undefined && sessions.status === "failed" && (
        <CatalogFailure
          words={sessions.refusal.detail}
          retry={
            sessions.retryStanding === "spent"
              ? () => sessionDirectoryFeeds.reread(sessionFeed)
              : undefined
          }
        />
      )}
      <span className="meridian-project-scope-note">{props.description}</span>
    </div>
  );
}
