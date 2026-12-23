import type {
  SessionRestorePreviewResponse,
  SessionRestoreSkipReason,
  SessionRestoreStops,
} from "@ai-sidekicks/contracts/session/restore";
import { formatCount } from "#renderer/lib/wire/figures.js";

/** A preview's count and its path-by-path explanation. */
export function previewWords(preview: SessionRestorePreviewResponse): {
  readonly count: string;
  readonly details: string;
  readonly quiet: string;
} {
  const { fileCount, lineCount, skipped, uncoveredWork } = preview;
  const counts: string[] = [];
  const details = skipped.map(({ path, reason }) => `${path} · ${SKIP_REASON[reason]}`);
  const quiet: string[] = [];
  if (fileCount > 0) {
    counts.push(`Put back ${quantity(fileCount, "file")}`, quantity(lineCount, "line"));
  }
  if (skipped.length > 0) {
    counts.push(`${formatCount(skipped.length)} skipped`);
  }
  let unchecked = 0;
  let missing = 0;
  const moved = new Map<string, number>();
  for (const work of uncoveredWork) {
    switch (work.kind) {
      case "turn": {
        if (work.leftIn !== undefined) {
          moved.set(work.leftIn, (moved.get(work.leftIn) ?? 0) + 1);
          details.push(`${work.openingWords} · Left in ${work.leftIn}`);
        } else if (work.unchecked) {
          unchecked += 1;
          details.push(`${work.openingWords} · Not checked`);
        } else {
          missing += 1;
          details.push(`${work.openingWords} · Turn not captured`);
        }
        break;
      }
      case "edit":
        quiet.push(`${work.path} · Not captured`);
        break;
      case "command":
        quiet.push(`${work.command} · Not captured`);
        break;
      case "unrecordedCommand":
        quiet.push("Command not captured");
        break;
    }
  }
  if (missing > 0) {
    counts.push(`${quantity(missing, "turn")} not captured`);
  }
  if (unchecked > 0) {
    counts.push(`${quantity(unchecked, "turn")} not checked`);
  }
  for (const [path, count] of moved) {
    counts.push(`${formatCount(count)} in ${path}`);
  }
  if (preview.commandsRanAfterPoint) {
    if (preview.ignoredFolders.length > 0) {
      quiet.push(
        `Folders the project ignores are not put back: ${preview.ignoredFolders.join(", ")}.`,
      );
    }
    quiet.push(
      "Files a command wrote outside this worktree or inside a submodule are not put back.",
    );
  }
  return {
    count: counts.join(" · "),
    details: [...details, ...quiet].join("\n"),
    quiet: fileCount === 0 ? quiet.join("\n") : "",
  };
}

/** The stops a person must authorize, including wrappers the provider has yet to name. */
export function stopWords(
  stops: SessionRestoreStops,
  grouped: boolean,
  cannotResume: boolean,
): string {
  const commands = stops.commandIds.length + stops.unnamedCommandWrappers.length;
  const agents = stops.agents.length + (stops.leadRunId === undefined ? 0 : 1);
  const parts = [];
  if (agents > 0) {
    parts.push(quantity(agents, "sidekick"));
  }
  if (commands > 0) {
    parts.push(quantity(commands, "command"));
  }
  if (parts.length === 0) {
    return "";
  }
  if (agents > 0 && cannotResume) {
    parts.push("can't be resumed");
  }
  return `${grouped ? "stops" : "Stops"} ${parts.join(" · ")}`;
}

/** A localized count with the regular singular or plural noun it qualifies. */
export function quantity(value: number, name: string): string {
  return `${formatCount(value)} ${name}${value === 1 ? "" : "s"}`;
}

/** Explanation beside a path the service left alone. */
export const SKIP_REASON: Readonly<Record<SessionRestoreSkipReason, string>> = {
  symbolicLink: "symbolic link",
  hardLink: "hard link",
  notARegularFile: "not a regular file",
  directoryMoved: "folder moved",
  tooLarge: "too large to keep",
  noPlaceOnVolume: "no room for a copy on this volume",
  branchMovedByCommand: "changed by a git command that moved the branch",
  alsoChanged: "also changed by another session",
  changedSinceCapture: "changed since capture or couldn’t be verified",
  unmerged: "unresolved merge conflict",
};
