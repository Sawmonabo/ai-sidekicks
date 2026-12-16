// The worktree chip and its popover: the repo root row, a rule, one row per tree with its base,
// ahead, behind and uncommitted figures and who occupies it, a trash on a tree the app made, a
// rule, and `Details`. Picking a row moves the session there, at once when idle or when the run
// ends, and a refused move is said on the row pressed; a removal confirms in the row's place and
// leaves `<name> removed · Put back` behind. The move that waits for the run's end is the
// session's, read from its store, so every window of the session draws it and drops it alike; one
// the service drops because its tree was removed is said on that tree's row as a refused pick is.

import { Popover } from "@base-ui/react/popover";
import { useState } from "react";

import { useBindComposerControls, useIsCompleting } from "#renderer/hooks/useComposerControls.js";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type {
  RemovedWorktreeId,
  WorktreeId,
  WorktreeRemovalRisks,
  WorktreeStatusReadResponse,
} from "@ai-sidekicks/contracts/worktree/lifecycle";
import type { WorktreeRestoreRefusal } from "@ai-sidekicks/contracts/worktree/removed";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { ChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { formatCount, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectPendingWorkingFolder } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useMoveRefusal, type RemovedTreeMove } from "../hooks/useMoveRefusal.js";
import { useWorktreeStatus } from "../hooks/useWorktreeStatus.js";
import { moveRefusalLine, type MovedTree } from "../move-refusal.js";
import { NewWorktreeForm } from "./NewWorktreeForm.js";
import { folderNameIn, isProjectCheckout, readWorktreeRow } from "../worktrees.js";

/** What the switcher reads and moves: the session, its project, and where the session works now. */
export interface WorktreeSwitcherProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  /** The session's store, whose pending move the chip and the rows draw. */
  readonly sessionStore: SessionStore;
  /** The session's project, whose own checkout the root row moves to before the list is read. */
  readonly project: ProjectListEntry;
  /** The name the chip reads: the tree the session works in now. */
  readonly currentName: string;
  /** The session name a busy tree's reason names, by session id. */
  readonly sessionNameOf: (sessionId: string) => string | undefined;
  /** Open the inspector on the session's tree. */
  readonly openDetails: () => void;
}

/** The worktree chip, opening its popover. */
export function WorktreeSwitcher(props: WorktreeSwitcherProps): React.JSX.Element {
  const clock = useClock();
  const clockLocale = useClockLocale();
  const [isOpen, setIsOpen] = useState(false);
  // Counted at the press that opens the popover, so each opening reads the trees afresh.
  const [openingCount, setOpeningCount] = useState(0);
  const [confirming, setConfirming] = useState<WorktreeId | undefined>(undefined);
  const [removed, setRemoved] = useState<readonly RemovedTree[]>([]);
  const [restoredBranch, setRestoredBranch] = useState<string | undefined>(undefined);
  const [isChanging, setChanging] = useState(false);
  const [isMakingNew, setIsMakingNew] = useState(false);
  const [refusal, setRefusal] = useState<Pick<Refusal, "code" | "detail"> | undefined>(undefined);
  const completing = useIsCompleting("worktree");
  const pendingMove = useSessionStore(props.sessionStore, selectPendingWorkingFolder);
  // The trees are read to name the pending move's folder too, with the popover open or closed.
  const { reading, lastStatus, readAgain } = useWorktreeStatus(
    props.bridge,
    props.project,
    props.sessionId,
    clock,
    { isOpen: isOpen || completing, openingCount, pendingPath: pendingMove?.path },
  );
  // A dropped move's tree is named as the strip last read it, else by its folder's own name.
  const [moveRefusal, setMoveRefusal] = useMoveRefusal<MoveRefusal>(
    props.sessionStore,
    (removedTreeMove) => {
      const tree = {
        path: removedTreeMove.path,
        name: folderNameAt(removedTreeMove.path, lastStatus, props.project),
      };
      return {
        row: rowAt(tree.path, lastStatus, props.project),
        attempt: removedTreeMove,
        line: moveRefusalLine({ kind: "treeRemoved" }, tree),
      };
    },
  );
  // `row` is the row pressed, where a refusal is said. A move left waiting reaches the chip and
  // the rows through the session's store, as one asked from another window does.
  const moveTo = (row: PickedRow, tree: MovedTree): void => {
    void callDaemon(props.bridge, "session.workingFolder.update", {
      sessionId: props.sessionId,
      path: tree.path,
    }).then((reply) => {
      setMoveRefusal(
        reply.status === "refused"
          ? {
              row,
              attempt: reply.refusal,
              line: moveRefusalLine({ kind: "refused", refusal: reply.refusal }, tree),
            }
          : undefined,
      );
    });
  };
  useBindComposerControls({
    worktree: {
      empty:
        reading.kind === "loading"
          ? "Reading worktrees…"
          : reading.kind === "failed"
            ? "Couldn’t read worktrees"
            : "No worktrees",
      choices: () => {
        if (reading.kind !== "loaded") return [];
        const { repoRoot, worktrees } = reading.status;
        const trees = [
          { path: repoRoot.path, name: repoRoot.branchName },
          ...worktrees.map(readWorktreeRow),
        ];
        return trees.map((tree) => ({
          name: tree.name,
          aliases: [tree.path],
          description: tree.path,
          choose: () => moveTo(rowAt(tree.path, reading.status, props.project), tree),
        }));
      },
      press: (argument) => {
        if (argument === "") {
          setOpeningCount((count) => count + 1);
          setIsOpen(true);
          return true;
        }
        if (reading.kind !== "loaded") return false;
        const tree = reading.status.worktrees.find(({ path }) => {
          const relative = argument.slice(path.length);
          return (
            argument.startsWith(path) &&
            /^[/\\]/u.test(relative) &&
            !relative.split(/[/\\]/u).includes("..")
          );
        });
        if (tree === undefined) return false;
        moveTo({ kind: "worktree", path: tree.path }, readWorktreeRow(tree));
        return true;
      },
    },
  });
  const busyWords = (sessionId: string | undefined): string => {
    const name = sessionId === undefined ? undefined : props.sessionNameOf(sessionId);
    return `Busy: ${name ?? "A session"} is running in it`;
  };
  const remove = (worktreeId: WorktreeId, name: string, branch: string, discard: boolean): void => {
    setRefusal(undefined);
    setRestoredBranch(undefined);
    setChanging(true);
    void callDaemon(props.bridge, "worktree.retire", { worktreeId, discard }).then((reply) => {
      setChanging(false);
      if (reply.status === "served") {
        setConfirming(undefined);
        const kept = reply.value.kept?.removedWorktreeId;
        setRemoved((trees) => [...trees, { worktreeId, name, branch, kept }]);
        return;
      }
      if (reply.refusal.reason === "hasChanges") {
        // A stale plain removal never grants consent to discard. Show the fresh figures first.
        readAgain();
        return;
      }
      if (reply.refusal.reason === "rootBusy") {
        setConfirming(undefined);
        setRefusal({
          code: "worktree-busy",
          detail: busyWords(reply.refusal.holder?.sessionId),
        });
        readAgain();
        return;
      }
      setRefusal({
        code: "worktree-remove-refused",
        detail: refusedActWords(`remove ${name}`, reply.refusal),
      });
    });
  };
  const putBack = (removedWorktreeId: RemovedWorktreeId, branch: string): void => {
    setRefusal(undefined);
    setRestoredBranch(undefined);
    setChanging(true);
    const failed = (failure: string): void => {
      setRemoved((trees) =>
        trees.map((tree) => (tree.kept === removedWorktreeId ? { ...tree, failure } : tree)),
      );
    };
    void callDaemon(props.bridge, "worktree.restore", { removedWorktreeId }).then((reply) => {
      setChanging(false);
      if (reply.status === "refused") {
        failed(refusedActWords("put back", reply.refusal));
        return;
      }
      if (reply.value.outcome === "refused") {
        failed(putBackRefusal(reply.value.refusal));
        return;
      }
      if (reply.value.onNewBranch) {
        setRestoredBranch(`Put back on ${reply.value.branch} · ${branch} has moved since`);
      }
      setRemoved((trees) => trees.filter((tree) => tree.kept !== removedWorktreeId));
      readAgain();
    });
  };
  const rootPath =
    reading.kind === "loaded" ? reading.status.repoRoot.path : props.project.folderPath;
  const rootName =
    reading.kind === "loaded" ? reading.status.repoRoot.branchName : props.project.name;
  const pendingRow =
    pendingMove === undefined ? undefined : rowAt(pendingMove.path, lastStatus, props.project);
  // What a row says after its pick: the pending move with its `Cancel`, then a refused move.
  const pickLines = (row: PickedRow): React.JSX.Element => (
    <>
      {pendingRow !== undefined && isSameRow(pendingRow, row) && reading.kind === "loaded" ? (
        <span className="meridian-composer-worktrees__faint">
          switching when this run ends{" "}
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => {
              // Re-targeting the tree the session works in now cancels the move.
              moveTo(row, currentTreeIn(reading.status, props.sessionId));
            }}
          >
            Cancel
          </button>
        </span>
      ) : null}
      {moveRefusal !== undefined && isSameRow(moveRefusal.row, row) ? (
        <InlineRefusal {...moveRefusal.line} attempt={moveRefusal.attempt} />
      ) : null}
    </>
  );
  const pendingName =
    pendingMove === undefined
      ? undefined
      : folderNameAt(pendingMove.path, lastStatus, props.project);
  const chipWords =
    pendingName === undefined
      ? props.currentName
      : `${props.currentName} → ${pendingName} when this run ends`;
  // A refused move's line stays on its row, and stands in for it once a later read drops the tree.
  const unlistedRefusalRow =
    moveRefusal !== undefined && reading.kind === "loaded"
      ? unlistedRow(moveRefusal.row, reading.status)
      : undefined;
  const removedRow = (tree: RemovedTree): React.JSX.Element => {
    const { worktreeId, name, kept, branch, failure } = tree;
    return (
      <li key={worktreeId} className="meridian-composer-worktrees__row">
        {`${name} removed`}
        {kept === undefined ? null : (
          <>
            {" · "}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={isChanging}
              onClick={() => {
                putBack(kept, branch);
              }}
            >
              Put back
            </button>
            {failure === undefined ? null : (
              <InlineRefusal code="worktree-restore-refused" detail={failure} attempt={tree} />
            )}
          </>
        )}
      </li>
    );
  };
  return (
    <Popover.Root
      open={isOpen}
      onOpenChange={(open) => {
        setIsOpen(open);
        if (open) {
          setOpeningCount((count) => count + 1);
        } else {
          setConfirming(undefined);
          setRemoved([]);
          setRestoredBranch(undefined);
          setIsMakingNew(false);
          setRefusal(undefined);
          setMoveRefusal(undefined);
        }
      }}
    >
      <Popover.Trigger className="meridian-composer-chip meridian-composer-strip__worktree">
        <Glyph name="worktree" />
        <WireFigure value={chipWords} hoverLabel={chipWords} truncate />
      </Popover.Trigger>
      <OverlayPopoverPopup className="meridian-composer-worktrees" sideOffset={4}>
        {/* Drawn at once from the project; the read names the checkout's branch once it lands. */}
        <div className="meridian-composer-worktrees__row">
          <button
            type="button"
            className="meridian-composer-worktrees__pick"
            onClick={() => {
              moveTo(ROOT_ROW, { path: rootPath, name: rootName });
            }}
          >
            <WireFigure value={rootName} />
          </button>
          {pickLines(ROOT_ROW)}
        </div>
        {reading.kind !== "loaded" ||
        reading.status.newWorktree === undefined ? null : isMakingNew ? (
          <NewWorktreeForm
            bridge={props.bridge}
            sessionId={props.sessionId}
            suggestion={reading.status.newWorktree}
            isSourceDirty={currentTreeIn(reading.status, props.sessionId).isDirty}
            onCancel={() => {
              setIsMakingNew(false);
            }}
            onCreated={() => {
              setIsMakingNew(false);
              setIsOpen(false);
            }}
          />
        ) : (
          <button
            type="button"
            className="meridian-composer-worktrees__row"
            onClick={() => {
              setIsMakingNew(true);
            }}
          >
            New worktree…
          </button>
        )}
        <div role="separator" className="meridian-composer-worktrees__rule" />
        {reading.kind === "loading" ? (
          <LoadingNotice title="Loading…" placement="block" clock={clock} />
        ) : null}
        {reading.kind === "failed" ? (
          <InlineRefusal
            isQuiet
            code="worktrees-unavailable"
            detail="Couldn't load worktrees"
            onTryAgain={reading.canRetry ? readAgain : undefined}
          />
        ) : null}
        {reading.kind === "loaded" ? (
          <ul className="meridian-composer-worktrees__list">
            {reading.status.worktrees.map((record) => {
              const row = readWorktreeRow(record);
              const worktreeId = row.removableWorktreeId;
              const receipt = removed.find((tree) => tree.worktreeId === worktreeId);
              if (receipt !== undefined) {
                return removedRow(receipt);
              }
              if (
                worktreeId !== undefined &&
                worktreeId === confirming &&
                row.runningSessionId === undefined
              ) {
                const risks = removalRisks(row.risks);
                const discards = risks !== undefined;
                return (
                  <li key={row.path} className="meridian-composer-worktrees__confirm">
                    <span>
                      {discards
                        ? `${risks} · A copy is kept until you delete it`
                        : "Clean and unused"}
                    </span>
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      disabled={isChanging}
                      onClick={() => {
                        setConfirming(undefined);
                      }}
                    >
                      Cancel
                    </button>
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      disabled={isChanging}
                      onClick={() => {
                        remove(worktreeId, row.name, record.branchName, discards);
                      }}
                    >
                      {discards ? "Discard and remove" : "Remove"}
                    </button>
                  </li>
                );
              }
              return (
                <li key={row.path} className="meridian-composer-worktrees__row">
                  <button
                    type="button"
                    className="meridian-composer-worktrees__pick"
                    onClick={() => {
                      moveTo({ kind: "worktree", path: row.path }, row);
                    }}
                  >
                    <WireFigure value={row.name} />
                    {row.offBase === undefined ? null : (
                      <span className="meridian-composer-worktrees__faint">{row.offBase}</span>
                    )}
                    <span className="meridian-composer-worktrees__figures">
                      {row.ahead === undefined ? null : <span>{row.ahead}</span>}
                      {row.behind === undefined ? null : <span>{row.behind}</span>}
                      {reading.status.countsAsOf === undefined ? null : (
                        <span className="meridian-composer-worktrees__faint">
                          Last updated {formatZonedDateTime(reading.status.countsAsOf, clockLocale)}
                        </span>
                      )}
                      {row.uncommitted === undefined ? null : (
                        <span className="meridian-composer-worktrees__dirty">
                          {row.uncommitted}
                        </span>
                      )}
                      {row.risks.occupyingSessionIds.length === 0 ? null : (
                        <span className="meridian-composer-worktrees__faint">
                          {occupancyCount(row.risks)}
                        </span>
                      )}
                    </span>
                  </button>
                  {pickLines({ kind: "worktree", path: row.path })}
                  {worktreeId === undefined ? null : (
                    <HoverLabel
                      text={
                        row.runningSessionId === undefined
                          ? "Remove"
                          : busyWords(row.runningSessionId)
                      }
                      textRole="description"
                    >
                      <button
                        type="button"
                        className="meridian-composer-worktrees__trash"
                        disabled={isChanging}
                        aria-label={`Remove ${row.name}`}
                        aria-disabled={row.runningSessionId === undefined ? undefined : "true"}
                        onClick={() => {
                          if (row.runningSessionId === undefined) {
                            setRefusal(undefined);
                            setConfirming(worktreeId);
                          }
                        }}
                      >
                        <Glyph name="close" />
                      </button>
                    </HoverLabel>
                  )}
                </li>
              );
            })}
            {removed
              .filter(
                (tree) =>
                  !reading.status.worktrees.some(
                    (record) => record.madeBy === "app" && record.worktreeId === tree.worktreeId,
                  ),
              )
              .map(removedRow)}
            {unlistedRefusalRow === undefined ? null : (
              <li className="meridian-composer-worktrees__row">{pickLines(unlistedRefusalRow)}</li>
            )}
          </ul>
        ) : null}
        {refusal === undefined ? null : <InlineRefusal {...refusal} attempt={refusal} />}
        {restoredBranch === undefined ? null : (
          <AnnouncedLine element="span" words={restoredBranch} politeness="polite" />
        )}
        <div role="separator" className="meridian-composer-worktrees__rule" />
        <button
          type="button"
          className="meridian-composer-worktrees__row"
          onClick={() => {
            setIsOpen(false);
            props.openDetails();
          }}
        >
          Details <ChordHint chord="$mod+KeyI" />
        </button>
      </OverlayPopoverPopup>
    </Popover.Root>
  );
}

/** A row of the popover: the repo root's, whichever path it was read with, or a tree's. */
type PickedRow = { readonly kind: "root" } | { readonly kind: "worktree"; readonly path: string };

const ROOT_ROW: PickedRow = { kind: "root" };

/**
 * A move that did not happen: the row its line is on, the attempt it answers (the refusal or the
 * dropped move; a new value reads the line out again), and the line.
 */
interface MoveRefusal {
  readonly row: PickedRow;
  readonly attempt: ExtendedRefusal | RemovedTreeMove;
  readonly line: Pick<Refusal, "code" | "detail">;
}

/** `row` when it names a tree `status` does not list, else `undefined`. */
function unlistedRow(row: PickedRow, status: WorktreeStatusReadResponse): PickedRow | undefined {
  const path = row.kind === "worktree" ? row.path : undefined;
  return path !== undefined && !status.worktrees.some((record) => record.path === path)
    ? row
    : undefined;
}

/**
 * The row of the folder at `path`: the root's for the project's own checkout, whichever path it
 * was asked with, else the tree's.
 */
function rowAt(
  path: string,
  status: WorktreeStatusReadResponse | undefined,
  project: ProjectListEntry,
): PickedRow {
  return isProjectCheckout(path, project, status) ? ROOT_ROW : { kind: "worktree", path };
}

/**
 * The name the strip gives the folder at `path`: the name a read of the trees gives it, else the
 * project's for its own checkout, else the folder's own name.
 */
function folderNameAt(
  path: string,
  status: WorktreeStatusReadResponse | undefined,
  project: ProjectListEntry,
): string {
  const listedName = status === undefined ? undefined : folderNameIn(status, project, path);
  if (listedName !== undefined) {
    return listedName;
  }
  return isProjectCheckout(path, project, status) ? project.name : lastPathSegment(path);
}

function isSameRow(picked: PickedRow, row: PickedRow): boolean {
  return picked.kind === "root" || row.kind === "root"
    ? picked.kind === row.kind
    : picked.path === row.path;
}

/** A removal stays available to undo through a refresh until the popover closes. */
interface RemovedTree {
  readonly worktreeId: WorktreeId;
  readonly name: string;
  readonly branch: string;
  readonly kept: RemovedWorktreeId | undefined;
  readonly failure?: string;
}

function putBackRefusal(refusal: WorktreeRestoreRefusal): string {
  switch (refusal.reason) {
    case "projectNotAttached":
      return "Couldn't put back · The project is no longer attached";
    case "repositoryMissing":
      return `Couldn't put back · The repository is no longer at ${refusal.path}`;
    case "keptTreeMissing":
      return "Couldn't put back · The kept copy's files are gone";
  }
}

/** The confirm's risk line from what the row shows, or `undefined` for a clean, unused tree. */
function removalRisks(row: WorktreeRemovalRisks): string | undefined {
  const risks = [
    countWords(row.uncommittedFileCount, "uncommitted file", "uncommitted files"),
    countWords(row.ignoredFileCount, "ignored file", "ignored files"),
    countWords(row.unpushedCommitCount, "unpushed commit", "unpushed commits"),
    occupancyCount(row),
  ].filter((risk) => risk !== undefined);
  return risks.length === 0 ? undefined : risks.join(" · ");
}

/** The occupancy phrase, `1 session attached` or `2 sessions attached`, absent with none. */
function occupancyCount(row: WorktreeRemovalRisks): string | undefined {
  return countWords(row.occupyingSessionIds.length, "session attached", "sessions attached");
}

/** `<count> <noun>` in the noun's number, absent at zero. */
function countWords(count: number, singular: string, plural: string): string | undefined {
  return count === 0 ? undefined : `${formatCount(count)} ${count === 1 ? singular : plural}`;
}

/** The tree `sessionId` works in now: the one it occupies, else the project's own checkout. */
function currentTreeIn(
  status: WorktreeStatusReadResponse,
  sessionId: SessionId,
): MovedTree & { readonly isDirty: boolean } {
  const occupied = status.worktrees.find((record) =>
    record.risks.occupyingSessionIds.includes(sessionId),
  );
  return occupied === undefined
    ? {
        path: status.repoRoot.path,
        name: status.repoRoot.branchName,
        isDirty: status.repoRoot.hasUncommittedWork,
      }
    : {
        path: occupied.path,
        name: occupied.name,
        isDirty: occupied.risks.uncommittedFileCount > 0,
      };
}
