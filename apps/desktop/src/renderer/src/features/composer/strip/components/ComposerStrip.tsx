// A plain project shows just its folder until the project feed reports Git. On a chat the strip
// offers conversion to a project. The Sidekicks badge stays at the right on both.

import { useState } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { formatWireString } from "#renderer/lib/wire/figures.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { canUseProjectFolder, projectFolderLabel } from "#renderer/store/projects/list.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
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
  const [isConverting, setIsConverting] = useState(false);
  const sessionNameOf = (sessionId: string): string | undefined => {
    const entry = listedSessionOf(directory, sessionId);
    return entry === undefined ? undefined : formatWireString(sessionDisplayTitleOf(entry).text);
  };
  return (
    <>
      {isConverting && session?.shape === "chat" ? (
        <ConvertToProjectForm
          bridge={props.bridge}
          sessionId={props.sessionId}
          onClose={() => {
            setIsConverting(false);
          }}
        />
      ) : null}
      <div className="meridian-composer-strip">
        {session?.shape === "project" && project !== undefined ? (
          <>
            <WorkspaceChip projectName={projectFolderLabel(project)} />
            {project.vcsType === "git" && canUseProjectFolder(project) ? (
              <WorktreeSwitcher
                key={`${project.projectId}:${props.sessionId}`}
                bridge={props.bridge}
                sessionId={props.sessionId}
                sessionStore={props.sessionStore}
                project={project}
                currentName={session.branch ?? project.name}
                sessionNameOf={sessionNameOf}
                openDetails={props.openDetails}
              />
            ) : null}
          </>
        ) : null}
        {session?.shape === "chat" ? (
          <>
            <WorkspaceChip />
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={() => {
                setIsConverting(true);
              }}
            >
              Attach a repo
            </button>
          </>
        ) : null}
        {props.voice}
        <span className="meridian-composer-strip__end">
          <SidekicksBadge
            bridge={props.bridge}
            sessionStore={props.sessionStore}
            openSidekicks={props.openSidekicks}
          />
        </span>
      </div>
    </>
  );
}
