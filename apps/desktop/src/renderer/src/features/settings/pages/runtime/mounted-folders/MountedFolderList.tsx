import "./MountedFolderList.css";

import { useEffect, useMemo, useState } from "react";
import type { ReactNode } from "react";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import { MountedFolderRow } from "./MountedFolderRow.js";
import { type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import {
  createMountInventoryRead,
  type MountInventory,
  type MountInventoryCalls,
  type UnreadMounts,
} from "./mount-inventory/read.js";

/**
 * The list itself: the session's mounts, read and kept current.
 *
 * Its own component because the read's lifetime is this component's: built on the session
 * it reads, started in an effect, and disposed when the pane leaves.
 */
export function MountedFolderList(props: {
  readonly bridge: SettingsPageContext["bridge"];
  readonly calls: MountInventoryCalls;
  readonly sessionId: string;
  readonly sessionStore: SettingsPageContext["retainedSessionStore"];
}): ReactNode {
  const { bridge, calls, sessionId, sessionStore } = props;
  // The scenario's frozen clock under the fixture, the real one otherwise. It comes from
  // the window's clock hook, which keeps one identity for the mount, so this read is not
  // rebuilt around a new clock when the bridge is replaced.
  const clock = useClock();
  const ownerWindow = useOwnerWindow();
  // A dependency that moves the read's construction: a subscription that could not be
  // opened is terminal without one, because the read requests no snapshot then and the
  // effect below re-runs only when the session or the transport moves.
  const [openingOrdinal, setOpeningOrdinal] = useState(0);
  // A press of the unread mounts' `Try again` can end in the same words; the count says them again.
  const [readAgainCount, setReadAgainCount] = useState(0);
  const inventoryRead = useMemo(
    () => createMountInventoryRead({ calls, sessionId, clock, sessionStore }),
    // `openingOrdinal` is the re-open: moving it builds a fresh read, and the effect below
    // disposes the previous one first, so release and re-subscribe are one act.
    [calls, sessionId, clock, sessionStore, openingOrdinal],
  );
  useEffect(() => {
    inventoryRead.start();
    return () => {
      inventoryRead.dispose();
    };
  }, [inventoryRead]);
  // Focus is the second of the section's three refresh signals: a window that was away may have
  // missed a mount going unreachable. It goes through the read's scheduler, so a flurry of focus
  // changes costs one read. The first signal is the session's event stream, bound by the read (see
  // `features/settings/pages/runtime/mounted-folders/mount-inventory/read.ts`).
  useEffect(() => {
    const onWindowFocus = (): void => {
      inventoryRead.refresh("window-focus");
    };
    ownerWindow.addEventListener("focus", onWindowFocus);
    return () => {
      ownerWindow.removeEventListener("focus", onWindowFocus);
    };
  }, [inventoryRead, ownerWindow]);
  // Reconnect is the third, and a different fact: a window that never lost focus can still
  // have had its transport drop and come back, leaving everything read across the gap stale
  // with nothing on screen saying so. A separate effect from focus because the two release
  // differently: the focus listener is the window's, the reconnect subscription the
  // transport's.
  useEffect(
    () =>
      bridge.transportReconnect.subscribe(() => {
        inventoryRead.refresh("reconnect");
      }),
    [bridge, inventoryRead],
  );

  const state = usePushDrivenRead(inventoryRead);
  // The inventory the first read lands on stands; it is said only if a later refresh settles
  // differently. The focus refresh re-reads on every return, so the sentence names counts
  // and nothing that moves on its own.
  useAnnounceWhenChanged(mountSettlementSentence(state), "polite", { isReadSettlement: true });
  // The failed lines name no cause the app wrote, so the cause goes to the diagnostic capture,
  // once per refusal: the whole list's, or the first of the mounts that could not be read.
  const failedRefusal =
    state.kind === "failed"
      ? state.refusal
      : state.kind === "loaded"
        ? state.value.unreadMounts?.refusal
        : undefined;
  useEffect(() => {
    if (failedRefusal !== undefined) {
      recordRejectedRequest(MOUNTED_FOLDERS_SOURCE, "folders-not-read", failedRefusal);
    }
  }, [failedRefusal]);

  if (state.kind === "not-loaded") {
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  }
  if (state.kind === "failed") {
    // The control is the way back. A failed read recovers when the event stream pushes
    // again, but a subscription that could not be opened leaves nothing to push, and the
    // read asks for no snapshot then rather than render an inventory behind a channel that
    // has stopped listening.
    return (
      <Nothing
        kind="error"
        placement="block"
        title="Couldn't load folders"
        attempt={state.refusal}
        action={
          <TryAgainButton
            onPress={() => {
              setOpeningOrdinal((held) => held + 1);
            }}
          />
        }
      />
    );
  }
  const { readings, unreadMounts } = state.value;
  if (readings.length === 0 && unreadMounts === undefined) {
    return (
      <Nothing kind="empty" placement="block" title="This session has mounted no repositories" />
    );
  }
  // Mounts whose read failed are read again by the app itself. Under rows that loaded, their line
  // waits until those tries are spent; with no row loaded it stands where the rows would be, and
  // `Try again` joins it once the tries are spent.
  const isUnreadLineShown =
    unreadMounts !== undefined && (readings.length === 0 || unreadMounts.retryStanding === "spent");
  return (
    <>
      {readings.length === 0 ? null : (
        <ul className="meridian-mount-list">
          {readings.map((mount) => (
            <li key={mount.id} className="meridian-mount-list__item">
              <MountedFolderRow mount={mount} />
            </li>
          ))}
        </ul>
      )}
      {isUnreadLineShown ? (
        <InlineRefusal
          code={unreadMounts.refusal.code}
          detail={unreadMountsLine(unreadMounts)}
          isQuiet
          onTryAgain={
            unreadMounts.retryStanding === "spent"
              ? () => {
                  setReadAgainCount((count) => count + 1);
                  inventoryRead.refresh("user-request");
                }
              : undefined
          }
          attempt={readAgainCount}
        />
      ) : null}
    </>
  );
}

/** `Couldn't load <N> mounts`, with the cause every failed read shares after ` · `. */
function unreadMountsLine(unreadMounts: UnreadMounts): string {
  const { count } = unreadMounts;
  const line = `Couldn't load ${formatCount(count)} ${count === 1 ? "mount" : "mounts"}`;
  return unreadMounts.cause === undefined ? line : `${line} · ${unreadMounts.cause}`;
}

// The subsystem a refused folder read is recorded under.
const MOUNTED_FOLDERS_SOURCE = "settings/runtime/mounted-folders";

/**
 * The one sentence this list announces, `undefined` while the read is in flight, or `null` where it
 * failed or read no mount, whose refusal line speaks for itself.
 *
 * The counts are what speech lacks: on screen the rows are the count.
 */
function mountSettlementSentence(
  state: PushDrivenReadState<MountInventory>,
): string | null | undefined {
  if (state.kind === "not-loaded") {
    return undefined;
  }
  if (state.kind === "failed") {
    return null;
  }
  const { readings, unreadMounts } = state.value;
  if (readings.length === 0) {
    return unreadMounts === undefined
      ? "Mounts read for this session: it has mounted no repositories."
      : null;
  }
  return `Mounts read for this session: ${formatCount(readings.length)}.`;
}
