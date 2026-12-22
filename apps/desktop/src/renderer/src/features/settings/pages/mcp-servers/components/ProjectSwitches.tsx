import { useState, type ReactNode } from "react";

import type {
  McpRootReadFailure,
  McpRootReadFailureCause,
  McpServerInventoryEntry,
} from "@ai-sidekicks/contracts/mcp/server";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import type { McpMutationOutcome } from "../mutation.js";
import { isProjectRoot } from "../project-roots.js";
import { MutationOutcomeLine } from "./MutationOutcomeLine.js";
import {
  attachedProjectsOf,
  ProjectListStatus,
  type ProjectListReading,
} from "#renderer/features/settings/components/ProjectListStatus.js";

/**
 * A switch under `On in each project` once per project attached to this computer, each named for
 * its project and on unless the service names that project among those the server is switched off
 * in. Until the project list is served the section reads its loading line, or its failure. A
 * project whose root the provider could not read has no switch, since its state was not read;
 * once the inventory's own re-reads are spent the projects left out are counted under the rest,
 * with `Try again`.
 */
export function ProjectSwitches(props: {
  readonly entry: McpServerInventoryEntry;
  readonly projects: ProjectListReading;
  /** Each project root part of whose config a provider could not read, every provider's. */
  readonly failedRoots: readonly McpRootReadFailure[];
  /** Where the inventory's own re-reads stand, absent while its reply names no failed part. */
  readonly retryStanding: RetryStanding | undefined;
  /** Reads the whole inventory again. */
  readonly onReadAgain: () => void;
  readonly outcomeFor: (project: ProjectListEntry) => McpMutationOutcome;
  readonly onSetEnabledIn: (project: ProjectListEntry, enabled: boolean) => void;
  readonly sessionDirectory: SessionDirectoryState;
  readonly clock: Clock;
}): ReactNode {
  const { entry, projects, retryStanding, onReadAgain } = props;
  const { outcomeFor, onSetEnabledIn, sessionDirectory, clock } = props;
  // Each press is a new attempt, so a read again that fails in the same words says them again.
  const [readAgainCount, setReadAgainCount] = useState(0);
  const providerFailures = props.failedRoots.filter(
    (failure) => failure.provider === entry.provider,
  );
  const unreadFailures: McpRootReadFailure[] = [];
  const readProjects: ProjectListEntry[] = [];
  for (const project of attachedProjectsOf(projects.state)) {
    const failure = providerFailures.find((candidate) => isProjectRoot(project, candidate.root));
    if (failure === undefined) {
      readProjects.push(project);
    } else {
      unreadFailures.push(failure);
    }
  }
  return (
    <div className="meridian-mcp__detail-block">
      <h4 className="meridian-settings-page__section-head">On in each project</h4>
      <ProjectListStatus projects={projects} clock={clock} />
      {readProjects.map((project) => (
        <div key={project.projectId}>
          <Switch
            label={project.name}
            checked={!isSwitchedOffIn(entry, project)}
            disabled={outcomeFor(project).kind === "sending"}
            onCheckedChange={(checked) => {
              onSetEnabledIn(project, checked);
            }}
          />
          <MutationOutcomeLine
            outcome={outcomeFor(project)}
            sessionDirectory={sessionDirectory}
            clock={clock}
          />
        </div>
      ))}
      {/* Nothing is said for the unread projects while the inventory reads them again. */}
      {unreadFailures.length === 0 || retryStanding !== "spent" ? null : (
        <InlineRefusal
          code={PROJECT_ROOTS_UNREAD_CODE}
          detail={unreadProjectsWords(unreadFailures)}
          isQuiet
          onTryAgain={() => {
            setReadAgainCount((count) => count + 1);
            onReadAgain();
          }}
          attempt={readAgainCount}
        />
      )}
    </div>
  );
}

/** The code the count of projects whose switch could not be read is drawn under. */
const PROJECT_ROOTS_UNREAD_CODE = "mcp-project-roots-unread";

/** Each cause a root's read names, in the words that follow the count. */
const ROOT_READ_FAILURE_CAUSE_WORDS: Readonly<Record<McpRootReadFailureCause, string>> = {
  noAccess: "No access",
};

/** Whether the server is switched off in `project`'s root, in that project's distribution. */
function isSwitchedOffIn(entry: McpServerInventoryEntry, project: ProjectListEntry): boolean {
  return (entry.disabledIn ?? []).some(
    (origin) => "path" in origin && isProjectRoot(project, origin),
  );
}

/** `Couldn't load <N> projects`, with the cause after ` · ` where every unread root shares it. */
function unreadProjectsWords(failures: readonly McpRootReadFailure[]): string {
  const count = failures.length;
  const line = `Couldn't load ${formatCount(count)} ${count === 1 ? "project" : "projects"}`;
  const cause = failures[0]?.cause;
  return cause !== undefined && failures.every((failure) => failure.cause === cause)
    ? `${line} · ${ROOT_READ_FAILURE_CAUSE_WORDS[cause]}`
    : line;
}
