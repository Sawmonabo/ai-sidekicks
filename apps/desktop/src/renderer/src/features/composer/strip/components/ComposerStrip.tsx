// A plain project shows just its folder until the project feed reports Git. On a chat the strip
// offers conversion to a project. The Sidekicks badge stays at the right on both.

import { useLayoutEffect, useState } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { projectFolderLabel, sessionWorktreeName } from "#renderer/store/projects/list.js";
import {
  listedSessionName,
  sessionNotesLabel,
} from "#renderer/store/session/directory/display-title.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { canConvertSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { ConvertToProjectForm } from "./ConvertToProjectForm.js";
import { SidekicksBadge } from "./SidekicksBadge.js";
import { WorkspaceChip } from "./WorkspaceChip.js";
import { WorktreeSwitcher } from "./WorktreeSwitcher.js";

import "./ComposerStrip.css";

/** What the strip reads: the session, and the acts its `Details` and its badge open. */
export interface ComposerStripProps {
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore;
  readonly sessionId: SessionId;
  readonly voice?: React.ReactNode;
  readonly openDetails: () => void;
  /** Open the Sidekicks pane on its list. */
  readonly openSidekicks: () => void;
}

/** The strip; empty at its left until the session's listing is read. */
export function ComposerStrip(props: ComposerStripProps): React.JSX.Element {
  const directoryFeed = sessionDirectoryFeedFor(props.bridge);
  const directory = useSessionDirectory(directoryFeed);
  const { session, project } = useSessionProject(
    directoryFeed,
    projectListFeedFor(props.bridge),
    props.sessionId,
  );
  const worktree = sessionWorktreeName(session, project);
  const [conversion, setConversion] = useState<{
    feed: typeof directoryFeed;
    sessionId: SessionId;
  }>();
  const lastEntry = session ?? listedSessionOf(directory, props.sessionId, "lastListed");
  const convertible = lastEntry !== undefined && canConvertSession(lastEntry);
  const isConverting =
    conversion?.feed === directoryFeed && conversion.sessionId === props.sessionId && convertible;
  useLayoutEffect(() => {
    if (conversion && !isConverting) setConversion(undefined);
  }, [conversion, isConverting]);
  return (
    <>
      {isConverting ? (
        <ConvertToProjectForm
          bridge={props.bridge}
          sessionId={props.sessionId}
          onClose={() => {
            setConversion(undefined);
          }}
        />
      ) : null}
      <div className="meridian-composer-strip">
        {session?.shape === "project" && project !== undefined ? (
          <div className="meridian-composer-strip__project">
            <WorkspaceChip projectName={projectFolderLabel(project)} />
            {worktree !== undefined ? (
              <WorktreeSwitcher
                key={`${project.projectId}:${props.sessionId}`}
                bridge={props.bridge}
                sessionId={props.sessionId}
                sessionStore={props.sessionStore}
                project={project}
                currentName={worktree}
                currentBase={session.worktreeBase}
                sessionNameOf={(id) => listedSessionName(directory, id)}
                openDetails={props.openDetails}
              />
            ) : null}
          </div>
        ) : null}
        {session?.shape === "chat" &&
        convertible &&
        sessionDirectoryFeeds.isCurrent(directoryFeed, directory) ? (
          <>
            <WorkspaceChip />
            <span className="meridian-composer-strip__notes">{sessionNotesLabel(session)}</span>
            <button
              type="button"
              className="meridian-composer-chip"
              onClick={() => {
                if (sessionDirectoryFeeds.isCurrent(directoryFeed, directory))
                  setConversion({ feed: directoryFeed, sessionId: props.sessionId });
              }}
            >
              Attach a repo
            </button>
          </>
        ) : null}
        {props.voice}
        <SidekicksBadge
          bridge={props.bridge}
          sessionStore={props.sessionStore}
          openSidekicks={props.openSidekicks}
        />
      </div>
    </>
  );
}
