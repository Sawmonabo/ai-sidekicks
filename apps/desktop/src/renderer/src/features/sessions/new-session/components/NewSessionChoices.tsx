import { useLayoutEffect, useRef, useState } from "react";

import { AttachConfirm } from "#renderer/components/AttachConfirm/AttachConfirm.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal, placedPath } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { NEW_SESSION_COMMAND } from "#renderer/registries/commands/groups.js";
import { projectDestinationOf } from "#renderer/services/daemon/folder.js";
import { useOpenFolder } from "#renderer/services/daemon/hooks/useOpenFolder.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { CloneRepositoryForm } from "../../clone/components/CloneRepositoryForm.js";
import type { NewSessionControlProps } from "../control-contract.js";
import "./NewSessionChoices.css";

/**
 * Start a draft from the empty screen or the sessions list. Only the list offers recent
 * projects and takes focus when the picker opens.
 */
export function NewSessionChoices(
  props: Omit<NewSessionControlProps, "recentProjects"> & {
    readonly recentProjects?: NewSessionControlProps["recentProjects"];
    readonly firstRowRef?: React.Ref<HTMLButtonElement>;
  },
): React.JSX.Element {
  const { destinations, recentProjects } = props;
  const clock = useClock();
  const isStart = recentProjects === undefined;
  const projectActionClass = isStart
    ? "meridian-new-session__row meridian-action-button meridian-action-button--raised"
    : "meridian-new-session__row";
  const [isCloning, setCloning] = useState(false);
  const cloneButton = useRef<HTMLButtonElement>(null);
  const [refusal, setRefusal] = useState<ExtendedRefusal>();
  const folder = useOpenFolder({
    bridge: props.bridge,
    onPicked: () => {
      setRefusal(undefined);
    },
    onOpened: (destination) => {
      if (destination.kind === "project") {
        destinations.openDraft(destination);
      } else if (destination.kind === "session") {
        destinations.openSession(destination.sessionId);
      }
    },
    onRefused: setRefusal,
  });
  // The form takes focus when it opens. Return it only after the trigger is visible again.
  const wasCloning = useRef(false);
  useLayoutEffect(() => {
    if (wasCloning.current && !isCloning) {
      cloneButton.current?.focus();
    }
    wasCloning.current = isCloning;
  }, [isCloning]);
  const isHeld = isCloning || folder.isBusy || folder.picked !== undefined;
  return (
    <div
      className="meridian-new-session__picker"
      data-start={isStart || undefined}
      role="group"
      aria-label={NEW_SESSION_COMMAND.title}
    >
      <button
        ref={props.firstRowRef}
        type="button"
        className={
          isStart ? "meridian-new-session__row meridian-accent-fill" : "meridian-new-session__row"
        }
        disabled={isHeld}
        onClick={() => {
          destinations.openDraft(undefined);
        }}
      >
        <Glyph name="comment" size={GLYPH_SIZE_CHROME} />
        Just chat
        {isStart ? null : <span className="meridian-new-session__row-detail">no repo</span>}
      </button>
      {recentProjects !== undefined && recentProjects.length > 0 ? (
        <>
          <p className="meridian-new-session__heading">Recent repos</p>
          {recentProjects.map((project) => (
            <button
              key={project.projectId}
              type="button"
              className="meridian-new-session__row"
              disabled={isHeld}
              onClick={() => {
                destinations.openDraft(projectDestinationOf(project));
              }}
            >
              <Glyph name="repo" size={GLYPH_SIZE_CHROME} />
              <span className="meridian-new-session__row-title">
                <WireFigure value={project.name} hoverLabel={project.name} truncate />
                {typeof project.place === "object" ? (
                  <span className="meridian-new-session__row-detail">
                    <WireFigure value={placedPath(project.folderPath, project.place)} truncate />
                  </span>
                ) : null}
              </span>
            </button>
          ))}
        </>
      ) : null}
      {isStart ? null : <p className="meridian-new-session__heading">Elsewhere</p>}
      <button
        ref={folder.buttonRef}
        type="button"
        className={projectActionClass}
        aria-disabled={isHeld}
        onClick={isCloning ? undefined : folder.openFolder}
      >
        <Glyph name="workspace" size={GLYPH_SIZE_CHROME} />
        Open folder…
      </button>
      {folder.isBusy ? <LoadingNotice clock={clock} title="Opening folder…" /> : null}
      {folder.picked === undefined ? null : (
        <AttachConfirm
          title={folder.picked.name}
          count={1}
          action="Attach"
          onCancel={folder.cancel}
          onConfirm={folder.confirm}
        />
      )}
      {refusal === undefined ? null : (
        <InlineRefusal
          code="attach-refused"
          detail={distributionRefusal(refusal) ?? attachFailure(refusal)}
          attempt={refusal}
          isQuiet
        />
      )}
      {refusal?.code === "repoMount.distributionNeedsWsl2" && refusal.distro !== undefined ? (
        <code>wsl --set-version {refusal.distro} 2</code>
      ) : null}
      <button
        type="button"
        className={projectActionClass}
        ref={cloneButton}
        hidden={isCloning && !isStart}
        disabled={isHeld}
        onClick={() => {
          setRefusal(undefined);
          setCloning(true);
        }}
      >
        <Glyph name="worktree" size={GLYPH_SIZE_CHROME} />
        Clone repository…
      </button>
      {isCloning ? (
        <CloneRepositoryForm
          bridge={props.bridge}
          frameStore={props.frameStore}
          onCloned={destinations.openClone}
          onClose={() => {
            setCloning(false);
          }}
        />
      ) : null}
    </div>
  );
}

function attachFailure(refusal: ExtendedRefusal): string {
  if (refusal.code === "repoMount.rootResolutionFailed" && refusal.cause !== undefined) {
    const cause = refusal.cause.replace(/ \(os error \d+\)$/u, "");
    return `Couldn't attach · ${cause}`;
  }
  return refusedActWords("attach", refusal);
}
