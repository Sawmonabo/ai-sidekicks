import { useMemo, useState } from "react";
import type { ProjectId, ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type {
  WorkflowLeafParamSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import type { WorkflowSecretSummary } from "@ai-sidekicks/contracts/workflow/secret";
import { formatClockTime, formatDate } from "#renderer/lib/wire/figures.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectLists } from "#renderer/store/projects/list.js";
import { useWorkflowQuery } from "../../hooks/useWorkflowQuery.js";

/** One listing for an inspector, including all collection rows. */
export type WorkflowSecrets = ReturnType<typeof useWorkflowSecrets>;

/** The same metadata supplies the credential field and every nested sensitive parameter. */
export function useWorkflowSecrets(
  bridge: PlatformBridge,
  specs: readonly WorkflowParamSpec[] | undefined,
) {
  const enabled = specs?.some(hasSecret) === true;
  const locale = useClockLocale();
  const feed = projectListFeedFor(bridge);
  const projects = useProjectList(feed, enabled);
  const [beforeCheck, setBeforeCheck] = useState<typeof projects>();
  const { state, retry } = useWorkflowQuery(
    bridge,
    enabled ? "workflow.secret.list" : undefined,
    async (signal) =>
      unwrapDaemonReply(await callDaemon(bridge, "workflow.secret.list", {}, { signal })),
    { shouldRetryFailedReads: true },
  );
  const served = projects.status === "served" && projects.isCurrent?.() !== false;
  const verified = served && beforeCheck !== undefined && beforeCheck !== projects;
  const owners = useMemo(() => projectLabels(served ? projects.projects : []), [projects, served]);
  const choices = useMemo(
    () =>
      groupSecrets(state.kind === "loaded" ? state.value.secrets : [], owners, verified, locale),
    [state, owners, verified, locale],
  );
  return {
    state,
    retry,
    projects,
    owners,
    choices,
    projectsCurrent: () =>
      served && projectLists.stateOf(feed) === projects && projects.isCurrent?.() !== false,
    // A list can predate a newly created secret. Check absent owners on opening Manage,
    // leaving any in-flight first delivery or automatic retry to the feed.
    checkOwners: (choice: SecretChoice) => {
      const previous = projectLists.stateOf(feed);
      setBeforeCheck(previous);
      if (
        previous.status === "served" &&
        previous.isCurrent?.() !== false &&
        (projects !== previous || choice.records.some(({ status }) => status !== "active"))
      ) {
        projectLists.reread(feed);
      }
    },
    retryProjects: () => projectLists.reread(feed),
  };
}

/** Only leaf fields declared by the node kind may offer a credential. */
export function isSecretField(field: WorkflowLeafParamSpec): boolean {
  return field.sensitive === true || field.type === "secret";
}

/** The only part of a listed or newly created secret written to the document. */
export function secretReference(row: WorkflowSecretSummary): string {
  return `secret://${row.scope}/${row.name}`;
}

interface SecretChoice {
  readonly name: string;
  readonly records: SecretRecord[];
}

interface SecretRecord {
  readonly secret: WorkflowSecretSummary;
  readonly owner: string;
  status: "active" | "removed" | "unknown" | "ambiguous";
}

const REMOVED_PROJECT = "Removed project · Created ";

function hasSecret(field: WorkflowParamSpec): boolean {
  return field.type === "collection" ? field.fields.some(hasSecret) : isSecretField(field);
}

// Distinguish two projects with the same name without exposing an internal id.
function projectLabels(projects: readonly ProjectListEntry[]): ReadonlyMap<ProjectId, string> {
  const counts = new Map<string, number>();
  for (const project of projects) counts.set(project.name, (counts.get(project.name) ?? 0) + 1);
  const labels = new Map<ProjectId, string>();
  for (const project of projects) {
    const { name, folderPath, place } = project;
    const suffix = typeof place === "object" ? ` · ${place.distro}` : "";
    labels.set(
      project.projectId,
      counts.get(name) === 1 && name !== "Shared" && !name.startsWith(REMOVED_PROJECT)
        ? name
        : `${name} · ${folderPath}${suffix}`,
    );
  }
  return labels;
}

// Project records sharing a reference remain separately addressable for management.
function groupSecrets(
  rows: readonly WorkflowSecretSummary[],
  owners: ReadonlyMap<ProjectId, string>,
  verified: boolean,
  locale: string,
): ReadonlyMap<string, SecretChoice> {
  const choices = new Map<string, SecretChoice>();
  const removed = new Map<string, SecretRecord>();
  for (const secret of rows) {
    const ref = secretReference(secret);
    const group: SecretChoice = choices.get(ref) ?? { name: secret.name, records: [] };
    const owner = secret.scope === "shared" ? "Shared" : owners.get(secret.scopeRef);
    if (owner !== undefined) {
      group.records.push({ secret, owner, status: "active" });
    } else if (!verified) {
      group.records.push({ secret, owner: "Unavailable project", status: "unknown" });
    } else {
      const date = formatDate(secret.createdAt, locale);
      const time = formatClockTime(secret.createdAt, locale);
      const label = `${REMOVED_PROJECT}${date} at ${time}`;
      const record: SecretRecord = { secret, owner: label, status: "removed" };
      // Compare the visible times. Even distinct instants can look identical.
      const key = `${ref} ${label}`;
      const other = removed.get(key);
      if (other !== undefined) {
        other.status = "ambiguous";
        record.status = "ambiguous";
      }
      removed.set(key, record);
      group.records.push(record);
    }
    choices.set(ref, group);
  }
  return choices;
}
