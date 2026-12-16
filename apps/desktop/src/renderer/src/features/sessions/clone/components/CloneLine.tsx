import { useRef, useState } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  ProjectCloneProgress,
  ProjectCloneQuestion,
  ProjectCloneStatus,
} from "@ai-sidekicks/contracts/repo/clone";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { formatPercent, formatWireString } from "#renderer/lib/wire/figures.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { useProjectClone } from "../hooks/useProjectClone.js";
import { CloneRepositoryForm } from "./CloneRepositoryForm.js";
import "./CloneLine.css";

/** The session's working line, kept separate from the message being edited during a clone. */
export function CloneLine(props: CloneLineProps): React.JSX.Element | null {
  const { bridge, projectId } = props;
  const clone = useProjectClone(bridge, projectId);
  const { status } = clone;
  if (status === undefined && clone.failure === undefined) {
    return null;
  }
  return (
    <div className="meridian-session-screen__status meridian-clone-line">
      {status === undefined ? null : (
        <CloneStatus key={projectId} {...props} status={status} clone={clone} />
      )}
      {clone.failure === undefined ? null : (
        <InlineRefusal
          code="clone-refused"
          detail={clone.failure}
          onTryAgain={clone.readAgain}
          isQuiet
        />
      )}
    </div>
  );
}

interface CloneLineProps {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly projectId: ProjectId;
}

type CloneActions = ReturnType<typeof useProjectClone>;

function CloneStatus({
  bridge,
  frameStore,
  projectId,
  status,
  clone,
}: CloneLineProps & {
  readonly status: ProjectCloneStatus;
  readonly clone: CloneActions;
}): React.JSX.Element {
  const projects = useProjectList(projectListFeedFor(bridge));
  const project =
    projects.status === "served"
      ? projects.projects.find((entry) => entry.projectId === projectId)
      : undefined;
  switch (status.state) {
    case "done":
      return <AnnouncedLine element="span" politeness="polite" words="Cloned" />;
    case "largeFilesMissing":
      return (
        <>
          <span>
            This repository keeps large files in Git LFS, which isn't installed on this{" "}
            {bridge.app.platform === "darwin" ? "Mac" : "computer"}, so they arrived as
            placeholders. Install Git LFS, then press Get large files.
          </span>
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={clone.pull}
            disabled={clone.isBusy}
          >
            Get large files
          </button>
        </>
      );
    case "cloning":
    case "pullingLargeFiles": {
      const name = clone.repository ?? project?.name;
      const action =
        status.state === "pullingLargeFiles"
          ? "Getting large files"
          : name === undefined
            ? "Cloning"
            : `Cloning ${formatWireString(name)}`;
      return (
        <>
          <span>
            {action}
            {progressText(status.progress)}
          </span>
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={clone.cancel}
            disabled={clone.isBusy}
          >
            Cancel
          </button>
          {status.question === null ? null : (
            <GitQuestion
              key={status.question.questionId}
              question={status.question}
              clone={clone}
            />
          )}
        </>
      );
    }
    case "failed":
    case "canceled": {
      const isCanceled = status.state === "canceled";
      const { step } = status;
      const cause = isCanceled ? "" : failureCause(status.failureLine);
      if (step === "sessions") {
        return (
          <AnnouncedLine
            element="span"
            politeness="assertive"
            words={`Couldn't start the session · ${cause}`}
          />
        );
      }
      if (step === "largeFiles") {
        return (
          <>
            <AnnouncedLine
              element="span"
              politeness={isCanceled ? "polite" : "assertive"}
              words={
                isCanceled ? "Getting large files canceled" : `Couldn't get large files · ${cause}`
              }
            />
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={clone.pull}
              disabled={clone.isBusy}
            >
              Try again
            </button>
          </>
        );
      }
      return (
        <RetryClone
          bridge={bridge}
          frameStore={frameStore}
          projectId={projectId}
          detail={isCanceled ? "Clone canceled" : `Couldn't clone · ${cause}`}
        />
      );
    }
  }
}

function RetryClone(props: CloneLineProps & { readonly detail: string }): React.JSX.Element {
  const [isEditing, setEditing] = useState(false);
  const destinations = useSessionDestinations();
  if (isEditing) {
    return (
      <CloneRepositoryForm
        {...props}
        onClose={() => {
          setEditing(false);
        }}
        onCloned={destinations.openClone}
      />
    );
  }
  return (
    <InlineRefusal
      code="clone-refused"
      detail={props.detail}
      onTryAgain={() => {
        setEditing(true);
      }}
      isQuiet
    />
  );
}

function GitQuestion({
  question,
  clone,
}: {
  readonly question: ProjectCloneQuestion;
  readonly clone: CloneActions;
}): React.JSX.Element {
  const field = useRef<HTMLInputElement>(null);
  return (
    <form
      className="meridian-clone-line__question"
      onSubmit={(event) => {
        event.preventDefault();
        const input = field.current;
        if (input !== null && !clone.isBusy) {
          const answer = input.value;
          input.value = "";
          clone.answer(question.questionId, answer);
        }
      }}
    >
      <label>
        {formatWireString(question.prompt)}
        <input
          ref={field}
          className="meridian-form__input"
          type={question.masked ? "password" : "text"}
          readOnly={clone.isBusy}
          autoComplete="off"
          spellCheck={false}
        />
      </label>
    </form>
  );
}

function progressText(progress: ProjectCloneProgress | null): string {
  if (progress === null) {
    return "";
  }
  const figure = progress.percent === null ? "" : ` ${formatPercent(progress.percent / 100)}`;
  return ` · ${formatWireString(progress.phase)}${figure}`;
}

function failureCause(line: string | null): string {
  if (line === null) {
    return "The background service restarted during the clone.";
  }
  const cause = line.replace(/^(?:fatal|error): /u, "");
  return cause.startsWith("Authentication failed for ")
    ? "Authentication failed"
    : formatWireString(cause);
}
