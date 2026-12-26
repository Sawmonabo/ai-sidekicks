import { incompleteHandler } from "./handlers.js";
import { definitionSelection } from "../definitions/selection.js";
import { explicitModelOf } from "../library/view.js";
import type {
  AgentDefinitionListEntry,
  AgentListedProviderBinding,
  AgentDefinitionCreateRequest,
  AgentDefinitionUpdateRequest,
} from "@ai-sidekicks/contracts/agent/definition";
import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

/** A new definition has no default provider until the person picks one. */
export type DefinitionDraft = Pick<
  AgentDefinitionListEntry,
  | "name"
  | "description"
  | "icon"
  | "accentHue"
  | "instructions"
  | "goal"
  | "hooks"
  | "toolAllowlist"
  | "memoryScope"
> & {
  readonly projectId: AgentDefinitionListEntry["projectId"];
  readonly bindings: readonly (AgentListedProviderBinding | null)[];
  readonly turnCap: string;
};

const LABELS: Record<keyof DefinitionDraft, string> = {
  name: "Name",
  projectId: "Global or project",
  description: "Role",
  icon: "Icon",
  accentHue: "Accent",
  instructions: "Instructions",
  goal: "Goal",
  turnCap: "Max turns",
  toolAllowlist: "Tool allowlist",
  hooks: "Hooks",
  memoryScope: "Memory",
  bindings: "Provider bindings",
};

/** New bindings start with no pinned account or guessed model. */
export function emptyBinding(providerName: ProviderId): AgentListedProviderBinding {
  return { providerName, modelId: "", effort: null, providerAccountId: null };
}

/** Open a saved definition or start an empty one with the sole installed provider. */
export function openDefinition(
  entry: AgentDefinitionListEntry | undefined,
  onlyProvider: ProviderId | undefined,
): DefinitionDraft {
  return {
    name: entry?.name ?? "",
    description: entry?.description ?? "",
    icon: entry?.icon ?? null,
    accentHue: entry?.accentHue ?? null,
    instructions: entry?.instructions ?? "",
    goal: entry?.goal ?? null,
    turnCap: entry?.turnCap?.toString() ?? "",
    toolAllowlist: entry?.toolAllowlist ?? null,
    hooks: entry?.hooks ?? null,
    memoryScope: entry?.memoryScope ?? null,
    projectId: entry?.projectId,
    bindings:
      entry === undefined
        ? [onlyProvider === undefined ? null : emptyBinding(onlyProvider)]
        : [entry.bindings.default, ...entry.bindings.overrides],
  };
}

/** Names that share a destination with an editable definition. A project selects its own distro. */
export function definitionNames(
  entries: readonly AgentDefinitionListEntry[],
  projectId: DefinitionDraft["projectId"],
  saved?: AgentDefinitionListEntry,
): ReadonlySet<string> {
  const names = new Set<string>();
  for (const row of entries) {
    if (
      row.definitionId !== saved?.definitionId &&
      row.origin === (saved?.origin ?? "ours") &&
      row.originProvider === saved?.originProvider &&
      row.projectId === projectId &&
      (projectId !== undefined || row.place?.distro === saved?.place?.distro)
    ) {
      names.add(foldName(row.name));
    }
  }
  return names;
}

/** Duplicating a plugin's or provider's definition creates an independent editable copy. */
export function copyDefinition(
  entry: AgentDefinitionListEntry,
  entries: readonly AgentDefinitionListEntry[],
): DefinitionDraft {
  const used = definitionNames(entries, entry.projectId);
  const base = `${entry.name} copy`;
  let name = base;
  for (let suffix = 2; used.has(foldName(name)); suffix++) name = `${base} ${suffix}`;
  const draft = openDefinition(entry, undefined);
  return {
    ...draft,
    name,
    bindings: draft.bindings.map((binding) =>
      binding !== null && explicitModelOf(entry, binding) === undefined
        ? { ...binding, modelId: "" }
        : binding,
    ),
  };
}

/** One entry per edited field, shared by the unsaved count, leave question and save patch. */
export function editedFields(base: DefinitionDraft, draft: DefinitionDraft): string[] {
  return (Object.keys(LABELS) as (keyof DefinitionDraft)[])
    .filter((key) => !sameValue(base[key], draft[key]))
    .map((key) => LABELS[key]);
}

/** A character estimate for prose. Code and non-Latin scripts can use more tokens. */
export function estimatedTokens(text: string): number {
  return Math.ceil(text.length / 4);
}

/** A save changes only edited fields. In particular a color edit never rewrites a provider file. */
export function definitionWrite(
  base: DefinitionDraft,
  draft: DefinitionDraft,
  saved: AgentDefinitionListEntry | undefined,
):
  | { readonly error: string }
  | { readonly create: AgentDefinitionCreateRequest }
  | { readonly update: AgentDefinitionUpdateRequest } {
  if (!draft.name.trim()) return { error: "Enter a name" };
  if (
    (saved === undefined || !sameValue(base.hooks, draft.hooks)) &&
    incompleteHandler(draft.hooks)
  ) {
    return { error: "Complete the hook or remove it" };
  }
  if (
    draft.turnCap !== "" &&
    (!Number.isSafeInteger(Number(draft.turnCap)) || Number(draft.turnCap) < 1)
  )
    return { error: "Enter a whole number of turns greater than zero" };
  const [first, ...other] = draft.bindings;
  if (first == null || other.some((binding) => binding === null))
    return { error: "Choose a provider for each binding" };
  const overrides = other.filter((binding) => binding !== null);
  if (
    [first, ...overrides].some(
      (binding) => binding.providerName !== undefined && !binding.modelId.trim(),
    )
  )
    return { error: "Choose a model for each provider" };
  const { projectId, ...fields } = draft;
  const configuration = {
    ...fields,
    bindings: { default: first, overrides },
    turnCap: draft.turnCap === "" ? null : Number(draft.turnCap),
  };
  if (saved === undefined)
    return {
      create: {
        ...configuration,
        ...(projectId === undefined ? { scope: "global" } : { scope: "project", projectId }),
      },
    };
  const patch = Object.fromEntries(
    Object.entries(configuration).filter(([key]) => {
      const field = key as keyof DefinitionDraft;
      return !sameValue(base[field], draft[field]);
    }),
  );
  return { update: { ...patch, ...definitionSelection(saved) } };
}

function sameValue(left: unknown, right: unknown): boolean {
  return (
    left === right ||
    (typeof left === "object" &&
      typeof right === "object" &&
      JSON.stringify(left) === JSON.stringify(right))
  );
}
