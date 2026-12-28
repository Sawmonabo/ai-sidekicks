import { MachineFolderView } from "#renderer/components/MachineFolderPicker/context.js";
import { useContext, useLayoutEffect, useRef, useState } from "react";

import { AttachConfirm } from "#renderer/components/AttachConfirm/AttachConfirm.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { movedRowIndex, WINDOWED_ROW_MOVE_BY_KEY } from "#renderer/hooks/useWindowedRovingIndex.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal, placedPath } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { NEW_SESSION_COMMAND } from "#renderer/registries/commands/groups.js";
import { projectDestinationOf } from "#renderer/services/daemon/folder.js";
import { useOpenFolder } from "#renderer/services/daemon/hooks/useOpenFolder.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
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
  const picker = useContext(MachineFolderView);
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
  const [cursor, setCursor] = useState("chat");
  const active =
    cursor.startsWith("project:") &&
    !recentProjects?.entries.some((project) => cursor === `project:${project.projectId}`)
      ? "chat"
      : cursor;
  function choice(key: string): React.ButtonHTMLAttributes<HTMLButtonElement> {
    if (isStart) return {};
    return {
      tabIndex: !isHeld && active === key ? 0 : -1,
      onFocus: () => setCursor(key),
    };
  }

  // Only the picker's own buttons participate. Forms and inline confirmations
  // keep their own keys, as do the independent controls on the empty screen.
  function move(event: React.KeyboardEvent<HTMLDivElement>): void {
    if (
      isStart ||
      isHeld ||
      event.defaultPrevented ||
      event.nativeEvent.isComposing ||
      event.shiftKey ||
      event.ctrlKey ||
      event.metaKey ||
      event.altKey
    )
      return;
    const direction = WINDOWED_ROW_MOVE_BY_KEY[event.key];
    if (!direction) return;
    const buttons = [
      ...event.currentTarget.querySelectorAll<HTMLButtonElement>(
        ':scope > button:not(:disabled, [aria-disabled="true"])',
      ),
    ].filter(isVisibleKeyTarget);
    const from = buttons.findIndex((button) => button === event.target);
    if (from < 0) return;
    event.preventDefault();
    buttons[movedRowIndex(direction, from, buttons.length, false)]?.focus();
  }

  if (folder.request && picker) return picker;
  return (
    <div
      className="meridian-new-session__picker"
      data-start={isStart || undefined}
      role="group"
      onKeyDown={move}
      aria-label={NEW_SESSION_COMMAND.title}
    >
      <button
        ref={props.firstRowRef}
        {...choice("chat")}
        type="button"
        className={
          isStart ? "meridian-new-session__row meridian-accent-fill" : "meridian-new-session__row"
        }
        disabled={isHeld}
        onClick={() => {
          destinations.openDraft(undefined);
        }}
      >
        <Glyph name="comment" />
        Just chat
        {isStart ? null : <span className="meridian-new-session__row-detail">no repo</span>}
      </button>
      {recentProjects !== undefined && recentProjects.entries.length > 0 ? (
        <>
          <p className="meridian-new-session__heading">Recent repos</p>
          {recentProjects.entries.map((project) => (
            <button
              key={project.projectId}
              {...choice(`project:${project.projectId}`)}
              type="button"
              className="meridian-new-session__row"
              disabled={isHeld}
              onClick={() => {
                if (!recentProjects.isCurrent()) return;
                destinations.openDraft(projectDestinationOf(project));
              }}
            >
              <Glyph name="repo" />
              <span className="meridian-new-session__row-title">
                <WireFigure value={project.name} truncate />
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
        {...choice("folder")}
        type="button"
        className={projectActionClass}
        aria-disabled={isHeld}
        onClick={isHeld ? undefined : folder.openFolder}
      >
        <Glyph name="workspace" />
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
        {...choice("clone")}
        hidden={isCloning && !isStart}
        disabled={isHeld}
        onClick={() => {
          setRefusal(undefined);
          setCloning(true);
        }}
      >
        <Glyph name="worktree" />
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
