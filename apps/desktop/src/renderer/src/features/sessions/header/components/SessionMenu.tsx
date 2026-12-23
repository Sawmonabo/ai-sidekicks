import { OPEN_INSPECTOR_COMMAND_ID } from "#renderer/lib/chord/inspector.js";
import { Menu } from "@base-ui/react/menu";
import { Fragment, useCallback, useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { composeAppLink } from "@ai-sidekicks/contracts/app-link/uri";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionGroupId } from "@ai-sidekicks/contracts/session/groups";

import { BoundChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { SESSIONS_COMMAND_GROUP } from "#renderer/registries/commands/groups.js";
import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { WHEN_SESSION_ACTIVE } from "#renderer/registries/commands/when-clause/vocabulary.js";
import {
  CLOUD_SEND_COMMAND_ID,
  findComposerRenderers,
} from "#renderer/registries/composer/registry.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import {
  NO_INSPECTED_CHECKOUT_SENTENCE,
  readSessionWorkspace,
} from "#renderer/services/daemon/session/workspace.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { openSessionPane } from "#renderer/store/window/open-session-pane.js";
import {
  canConvertSession,
  canDeleteSession,
  canEditSession,
  isRetiredSession,
  sessionDeletionQuestion,
} from "../../rows/lifecycle.js";
import { useSessionActions } from "../../hooks/useSessionActions.js";
import "./SessionMenu.css";

/** The header and context menu act on their own entry, even when a different view is focused. */
export function SessionMenu({ row, target }: SessionMenuProps): React.JSX.Element | null {
  const { bridge, frameStore, perform, setEdit } = useSessionActions();
  const { sessionId } = row;
  const source = target === undefined ? "header" : "row";
  const isFocused = useWindowStore(
    frameStore,
    (state) => state.isWindowFocused && routeSessionId(state.route) === sessionId,
  );
  const [isOpen, setOpen] = useState(target !== undefined);
  const [choice, setChoice] = useState<Choice>();
  const [showReason, setShowReason] = useState(false);
  const cloud = useSyncExternalStore(subscribe, () =>
    isFocused ? commandRegistry.get(CLOUD_SEND_COMMAND_ID) : undefined,
  );
  const views = useSessionViews();
  const copy = useClipboardCopy({ text: composeAppLink({ kind: "session", sessionId }) });
  const copyLink = useLatestRef(copy.copy);
  const [hasCopyResult, setHasCopyResult] = useState(false);
  const canConvert = canConvertSession(row) && findComposerRenderers() !== undefined;
  const canDelete = canDeleteSession(row);
  const isLive = canEditSession(row);
  const canRestore = row.state === "archived" && row.historyDamage === undefined;
  const isPinned = row.pinnedAt !== undefined;

  const dismiss = useCallback(() => {
    setOpen(false);
    setChoice(undefined);
    setHasCopyResult(false);
    setShowReason(false);
    target?.dismiss();
  }, [target]);
  useEffect(() => {
    if (isOpen && copy.status !== "rest") {
      setHasCopyResult(true);
    } else if (hasCopyResult) {
      dismiss();
    }
  }, [copy.status, dismiss, hasCopyResult, isOpen]);

  const commands = useMemo(() => {
    const items: CommandDefinition[] = [];
    function add(id: string, title: string, run: () => void): void {
      items.push({ id, title, run, group: SESSIONS_COMMAND_GROUP, when: WHEN_SESSION_ACTIVE });
    }
    function change(
      method:
        | "session.pin"
        | "session.unpin"
        | "session.mute"
        | "session.unmute"
        | "session.archive"
        | "session.reactivate",
    ): void {
      perform(callDaemon(bridge, method, { sessionId }));
    }
    function choose(next: Choice): void {
      setChoice(next);
      setOpen(true);
    }
    if (isLive) {
      add("session.rename", "Rename session…", () =>
        setEdit({ kind: "rename", source, sessionId }),
      );
      add("session.pin", isPinned ? "Unpin" : "Pin to top", () =>
        change(isPinned ? "session.unpin" : "session.pin"),
      );
      if (row.shape === "project") {
        add("session.moveToGroup", "Move to group", () => choose("move"));
      }
      add("session.mute", row.muted ? "Unmute notifications" : "Mute notifications", () =>
        change(row.muted ? "session.unmute" : "session.mute"),
      );
      if (canConvert) {
        add("session.convert", "Convert to project…", () =>
          setEdit({ kind: "convert", source, sessionId }),
        );
      }
      add("session.copyLink", "Copy link", () => {
        setOpen(true);
        copyLink.current();
      });
      add("session.archive", "Archive session", () => change("session.archive"));
      add("session.close", "Close session…", () => choose("close"));
    } else if (canRestore) {
      add("session.reactivate", "Unarchive", () => change("session.reactivate"));
    }
    if (canDelete) {
      add("session.delete", "Delete session", () => choose("delete"));
    }
    return items;
  }, [
    bridge,
    canConvert,
    canDelete,
    canRestore,
    copyLink,
    isLive,
    isPinned,
    perform,
    row.muted,
    row.shape,
    sessionId,
    setEdit,
    source,
  ]);

  async function inspect(): Promise<void> {
    const reply = await readSessionWorkspace(bridge, sessionId);
    if (reply.status === "refused") {
      frameStore.raiseRefusalBanner(reply.refusal);
    } else if (reply.value === undefined) {
      frameStore.raiseBanner({
        id: "session-inspector",
        dismissible: true,
        code: "no-inspected-checkout",
        detail: NO_INSPECTED_CHECKOUT_SENTENCE,
      });
    } else {
      openSessionPane(
        frameStore,
        { sessionId, address: { kind: "inspector", entity: reply.value } },
        "session-inspector",
      );
    }
  }

  if (!commands.length) return null;
  const reason = cloud?.isUnavailable ? cloud.description : undefined;
  return (
    <>
      {isFocused && source === "header" ? <FocusedCommands commands={commands} /> : null}
      <Menu.Root open={isOpen} onOpenChange={(open) => (open ? setOpen(true) : dismiss())}>
        {target === undefined ? (
          <Menu.Trigger aria-label="Session menu" className="meridian-disclosure-trigger">
            <Glyph name="more" />
          </Menu.Trigger>
        ) : null}
        <OverlayMenuPopup className="meridian-session-menu" anchor={target?.anchor}>
          {choice === "move" && row.shape === "project" && isLive ? (
            <MoveToGroup row={row} />
          ) : (choice === "close" && isLive) || (choice === "delete" && canDelete) ? (
            <>
              <p>
                {choice === "close"
                  ? "Closing stops work in this session permanently. You can still read its history."
                  : sessionDeletionQuestion(row)}
              </p>
              <Menu.Item className="meridian-session-menu__row">Cancel</Menu.Item>
              <Menu.Item
                className="meridian-session-menu__row"
                onClick={(event) => {
                  if (event.detail > 1) return;
                  perform(
                    callDaemon(
                      bridge,
                      choice === "close" ? "session.close" : "session.recovery.delete",
                      { sessionId },
                    ),
                  );
                }}
              >
                {choice === "close" ? "Close session" : "Delete session"}
              </Menu.Item>
            </>
          ) : (
            commands.map((command) => {
              const isCopy = command.id === "session.copyLink";
              return (
                <Fragment key={command.id}>
                  {isCopy && cloud !== undefined ? (
                    <>
                      <HoverLabel text={reason} textRole="description">
                        <Menu.Item
                          className="meridian-session-menu__row"
                          aria-disabled={reason !== undefined}
                          closeOnClick={reason === undefined}
                          onClick={() => {
                            if (reason !== undefined) {
                              setShowReason(true);
                            } else {
                              commandRegistry.recordInvocation(cloud.id);
                              void cloud.run();
                            }
                          }}
                        >
                          {cloud.title}
                        </Menu.Item>
                      </HoverLabel>
                      {showReason && reason !== undefined ? (
                        <AnnouncedLine element="div" words={reason} politeness="polite" />
                      ) : null}
                    </>
                  ) : null}
                  {command.id === "session.archive" ? (
                    <Menu.Separator className="meridian-session-menu__separator" />
                  ) : null}
                  <Menu.Item
                    className="meridian-session-menu__row"
                    closeOnClick={
                      !isCopy &&
                      command.id !== "session.moveToGroup" &&
                      command.id !== "session.close" &&
                      command.id !== "session.delete"
                    }
                    onClick={() => void command.run()}
                  >
                    {isCopy && copy.status !== "rest"
                      ? copy.status === "copied"
                        ? "Copied"
                        : "Couldn't copy"
                      : command.title}
                  </Menu.Item>
                  {command.id === "session.rename" ? (
                    <>
                      <Menu.Item
                        className="meridian-session-menu__row"
                        onClick={() => void inspect()}
                      >
                        Open inspector <BoundChordHint commandId={OPEN_INSPECTOR_COMMAND_ID} />
                      </Menu.Item>
                      {source === "row" && !views.isOnScreen(sessionId) ? (
                        <Menu.Item
                          className="meridian-session-menu__row"
                          onClick={() => views.openBeside(sessionId)}
                        >
                          Open beside
                        </Menu.Item>
                      ) : null}
                      {views.canOpenInNewWindow(sessionId) ? (
                        <Menu.Item
                          className="meridian-session-menu__row"
                          onClick={() => views.openInNewWindow(sessionId)}
                        >
                          Open in new window
                        </Menu.Item>
                      ) : null}
                    </>
                  ) : null}
                </Fragment>
              );
            })
          )}
        </OverlayMenuPopup>
      </Menu.Root>
    </>
  );
}

interface SessionMenuProps {
  readonly row: SessionListEntry;
  readonly target?: {
    readonly anchor: NonNullable<Menu.Positioner.Props["anchor"]>;
    readonly dismiss: () => void;
  };
}

type Choice = "move" | "close" | "delete";

function FocusedCommands({ commands }: { readonly commands: readonly CommandDefinition[] }): null {
  useRegisterCommands("session-actions", commands);
  return null;
}

function MoveToGroup({
  row,
}: {
  readonly row: Extract<SessionListEntry, { shape: "project" }>;
}): React.JSX.Element {
  const { directory } = useAttention();
  const { bridge, frameStore, perform, setEdit } = useSessionActions();
  const groups = new Map<SessionGroupId, string>();
  if (directory.status === "served") {
    for (const entry of directory.sessions) {
      if (
        entry.shape === "project" &&
        entry.projectId === row.projectId &&
        entry.group !== undefined &&
        !isRetiredSession(entry)
      ) {
        groups.set(entry.group.groupId, entry.group.name);
      }
    }
  }
  function move(groupId: SessionGroupId | null): void {
    perform(callDaemon(bridge, "session.group.move", { sessionId: row.sessionId, groupId }));
  }
  return (
    <>
      {Array.from(groups, ([groupId, name]) => (
        <Menu.Item
          className="meridian-session-menu__row"
          key={groupId}
          disabled={groupId === row.group?.groupId}
          onClick={() => move(groupId)}
        >
          {name}
        </Menu.Item>
      ))}
      {row.group === undefined ? null : (
        <Menu.Item className="meridian-session-menu__row" onClick={() => move(null)}>
          Remove from group
        </Menu.Item>
      )}
      {groups.size ? <Menu.Separator className="meridian-session-menu__separator" /> : null}
      <Menu.Item
        className="meridian-session-menu__row"
        onClick={() => {
          setEdit({ kind: "newGroup", row });
          if (frameStore.getState().sessionsTrackList !== "sessions") {
            frameStore.toggleSessionsTrackList("sessions");
          }
        }}
      >
        New group…
      </Menu.Item>
    </>
  );
}

function subscribe(listener: () => void): () => void {
  return commandContributionRegistry.subscribe(listener);
}
