import type {
  AgentDefinitionCallForm,
  AgentDefinitionListEntry,
} from "@ai-sidekicks/contracts/agent/definition";
import type { Place } from "@ai-sidekicks/contracts/place";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { QueuedSkillPick } from "@ai-sidekicks/contracts/run/queue";
import type { SessionServerPrompt } from "@ai-sidekicks/contracts/session/controls/methods";
import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";

import { isAvailableInPlace, isDisabledInProject } from "#renderer/store/catalog-origin.js";
import { definitionLoadError, listedBinding } from "#renderer/store/agents/definitions.js";
import type { ProviderAccountState } from "#renderer/services/provider-accounts/reading.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { aliasesOf, consoleWord } from "./console/words.js";
import { resolveCommand, type CommandScope } from "./console/recognizer.js";

/** A local command, a provider word, a registry entry or a tool-server prompt. */
export type CommandListEntry = Row &
  (
    | { readonly source: "console"; readonly commandId: string }
    | {
        readonly source: "provider";
        readonly providerName: ProviderId;
        readonly scope: string | undefined;
        readonly enabled: boolean | undefined;
        readonly hint?: string | undefined;
      }
    | {
        readonly source: "skill";
        readonly skill: SkillListEntry;
        readonly pick: QueuedSkillPick;
        readonly callForm: string;
        readonly hint: string | undefined;
      }
    | {
        readonly source: "agent";
        readonly agent: AgentDefinitionListEntry;
        readonly caller: ProviderId;
        readonly form: AgentDefinitionCallForm;
      }
    | { readonly source: "prompt"; readonly prompt: SessionServerPrompt }
    | {
        readonly source: "argument";
        readonly text: string;
        readonly path?: string;
        readonly sessionId?: SessionId;
      }
  );

/** The command list's inputs at the instant of a read. */
export interface CommandSources extends CommandScope {
  readonly persistent?: string | undefined;
  readonly runnableCommands: readonly Pick<CommandDefinition, "id" | "title">[];
  readonly skills: readonly SkillListEntry[];
  readonly definitions: readonly AgentDefinitionListEntry[];
  readonly accounts: ProviderAccountState;
  /** The live payer when known, null for the current account, undefined until known. */
  readonly payer: ProviderAccountId | null | undefined;
  readonly projectId: string | undefined;
  readonly place: Place | undefined;
}

/** Only the current provider's bindings and this project's files can contribute rows. */
export function composeCommandList(
  input: CommandSources,
  typed?: string,
): readonly CommandListEntry[] {
  const { list, projectId, providerName } = input;
  const commands: CommandListEntry[] = [];
  const names = new Set<string>();
  const providerAliases = new Map<string, string[]>();
  for (const alias of [
    // Include the current spelling even for an open set of aliases like /gooal.
    ...(typed ? [typed] : []),
    ...input.aliases.keys(),
    ...Object.keys(input.section?.commandRoutes ?? {}),
  ]) {
    const resolution = resolveCommand(alias, input);
    if (resolution.kind !== "control" || alias === resolution.word) continue;
    const spellings = providerAliases.get(resolution.word) ?? [];
    spellings.push(alias);
    providerAliases.set(resolution.word, spellings);
  }
  for (const command of input.runnableCommands) {
    const name = consoleWord(command.id);
    if (name === undefined || name !== command.id || names.has(name)) continue;
    // If a project owns the primary word, offer the first surviving shortcut.
    // Keep its action id separate from the actual spelling written into the line.
    const [spelling, ...aliases] = [
      ...new Set([name, ...aliasesOf(name), ...(providerAliases.get(name) ?? [])]),
    ].filter((candidate) => {
      const match = resolveCommand(candidate, input);
      return (match.kind === "control" || match.kind === "answer") && match.word === name;
    });
    if (!spelling || names.has(spelling)) continue;
    if (name === "persistent" && !input.persistent) continue;
    const offered =
      name === "daybreak"
        ? list?.commands.find(
            (row) =>
              row.kind === "command" &&
              row.name === name &&
              row.binding.providerName === providerName,
          )
        : undefined;
    if (name === "daybreak" && offered === undefined) continue;
    names.add(spelling);
    commands.push({
      source: "console",
      key: "console:" + name,
      name: spelling,
      description:
        name === "persistent" ? input.persistent : (offered?.description ?? command.title),
      commandId: name,
      aliases,
    });
  }
  if (providerName === undefined) return commands;

  const tiers: CommandListEntry[] = [];
  for (const choice of input.speed?.shortcuts ?? []) {
    if (choice.unlisted) continue;
    const spellings = [...new Set([choice.name, ...(choice.aliases ?? [])])].filter((word) => {
      if (!word || /\s/u.test(word)) return false;
      const match = resolveCommand(word, input);
      return match.kind === "speed" && match.choice === choice;
    });
    const [name, ...aliases] = spellings;
    if (!name) continue;
    const index =
      choice.name === "fast" ? commands.findIndex((entry) => entry.name === "fast") : -1;
    const fast = commands[index];
    if (fast) {
      commands[index] = { ...fast, aliases: [...(fast.aliases ?? []), ...spellings] };
      continue;
    }
    names.add(name);
    tiers.push({
      source: "console",
      commandId: "fast",
      key: "console:" + name,
      name,
      aliases,
      description: choice.description,
    });
  }
  commands.splice(commands.findIndex((entry) => entry.name === "model") + 1, 0, ...tiers);

  const skills: CommandListEntry[] = [];
  const nativeNames = new Set<string>();
  for (const skill of input.skills) {
    if (
      skill.orphaned ||
      !isAvailableInPlace(skill, input.place) ||
      (skill.scope === "project" && skill.projectId !== projectId)
    )
      continue;
    const form = skill.callForms.find((candidate) => candidate.provider === providerName);
    if (
      form?.callForm.startsWith("/") &&
      resolveCommand(form.callForm.slice(1), input).kind !== "typed"
    )
      continue;
    if (form?.callForm.startsWith("/")) nativeNames.add(form.callForm.slice(1));
    if (list?.skillsUseSlash && skill.originProvider === providerName) nativeNames.add(skill.name);
    if (
      isDisabledInProject(skill, projectId, providerName) ||
      !skill.availability.some((choice) => choice.provider === providerName && choice.available)
    )
      continue;
    const loadError = skill.loadErrors.find((failure) => failure.provider === providerName)?.reason;
    if (form === undefined && loadError === undefined) continue;
    skills.push({
      source: "skill",
      group: "Skills",
      key: "skill:" + skill.skillId,
      name: skill.name,
      description: skill.description ?? undefined,
      skill,
      callForm: form?.callForm ?? "",
      hint: form?.hint,
      pick: {
        name: skill.name,
        folderPath: skill.folderPath,
        ...(skill.place === undefined ? {} : { place: skill.place }),
      },
      loadError,
    });
  }
  for (const entry of list?.commands ?? []) {
    if (
      entry.binding.providerName !== providerName ||
      entry.kind !== "command" ||
      names.has(entry.name) ||
      nativeNames.has(entry.name)
    )
      continue;
    const resolution = resolveCommand(entry.name, input);
    if (resolution.kind !== "typed" && resolution.kind !== "answer") continue;
    names.add(entry.name);
    commands.push({
      source: "provider",
      key: "provider:" + entry.name,
      name: entry.name,
      description: entry.description,
      providerName,
      scope: entry.scope,
      enabled: entry.enabled,
      hint: entry.argumentHint,
      aliases: entry.declaration?.aliases?.filter((alias) => {
        const match = resolveCommand(alias, input);
        return (
          (match.kind === "typed" || match.kind === "answer") &&
          !input.exact.has(alias) &&
          input.aliases.get(alias) === entry
        );
      }),
    });
  }
  commands.push(...skills);
  const accounts = input.accounts.kind === "loaded" ? input.accounts.value.accounts : [];
  const byId = new Map(accounts.map((account) => [account.accountId, account.provider]));
  const defaults = new Map(
    accounts
      .filter((account) => account.isDefault)
      .map((account) => [account.provider, account.accountId]),
  );
  const payer = input.payer === null ? defaults.get(providerName) : input.payer;
  const accountError = (agent: AgentDefinitionListEntry, target: ProviderId) => {
    if (input.accounts.kind !== "loaded")
      return input.accounts.kind === "not-loaded" ? "Reading accounts…" : "Couldn’t read accounts";
    const binding = listedBinding(agent, target);
    if (binding === undefined) return "Provider unavailable";
    if (target === providerName && input.payer === undefined)
      return "Checking the session account…";
    const inherits =
      target === providerName && (agent.originProvider === target || agent.origin === "plugin");
    const account = binding.providerAccountId ?? (inherits ? payer : defaults.get(target));
    if (account === undefined || byId.get(account) !== target) return "Account unavailable";
    if (target === providerName && account !== payer)
      return "This Sidekick needs a different account";
    return undefined;
  };
  const local = new Set<string>();
  const candidates: Extract<CommandListEntry, { source: "agent" }>[] = [];
  for (const agent of input.definitions) {
    if (
      agent.orphaned ||
      isDisabledInProject(agent, projectId) ||
      !isAvailableInPlace(agent, input.place) ||
      (agent.scope === "project" && agent.projectId !== projectId)
    )
      continue;
    for (const form of agent.callForms[providerName] ?? []) {
      const target = form.targetProvider;
      const failure = definitionLoadError(agent, target);
      if (agent.scope === "project" && failure === undefined) local.add(form.identifier);
      candidates.push({
        source: "agent",
        group: "Sidekicks",
        key: JSON.stringify(["agent", agent.definitionId, target]),
        name: agent.name,
        description: agent.description,
        agent,
        caller: providerName,
        form,
        loadError: failure?.reason ?? accountError(agent, target),
      });
    }
  }
  for (const candidate of candidates) {
    if (candidate.agent.scope === "project" || !local.has(candidate.form.identifier))
      commands.push(candidate);
  }
  for (const prompt of list?.serverPrompts ?? []) {
    commands.push({
      source: "prompt",
      group: prompt.serverName,
      key: JSON.stringify(["prompt", prompt.serverName, prompt.name]),
      name: prompt.name,
      description: prompt.description ?? prompt.title,
      prompt,
    });
  }
  return commands;
}

/** A load failure or an explicitly disabled row cannot be activated. */
export function isDeclaredUnavailable(entry: CommandListEntry): boolean {
  return entry.loadError !== undefined || (entry.source === "provider" && entry.enabled === false);
}

/** Match a word, its caught spellings and the provider's actual invocation form. */
export function filterCommandList(
  entries: readonly CommandListEntry[],
  prefix: string,
): readonly CommandListEntry[] {
  if (prefix === "") return entries;
  const wanted = prefix.toLowerCase();
  return entries.filter((entry) => {
    const words = [entry.name];
    switch (entry.source) {
      case "console":
      case "provider":
        words.push(...(entry.aliases ?? []));
        break;
      case "skill":
        words.push(entry.callForm.slice(1));
        break;
      case "agent":
        words.push(entry.form.text, entry.form.targetProvider + " " + entry.name);
        break;
      case "prompt":
        words.push(entry.prompt.serverName + ":" + entry.name);
        break;
    }
    return words.some((word) => word.toLowerCase().startsWith(wanted));
  });
}

/** Complete a partial word, but keep the exact alias when it already names this action. */
export function commandSpelling(
  entry: Extract<CommandListEntry, { source: "console" | "provider" }>,
  prefix: string,
): string {
  return entry.aliases?.includes(prefix) ? prefix : entry.name;
}

interface Row {
  readonly aliases?: readonly string[] | undefined;
  readonly name: string;
  readonly key: string;
  readonly description: string | undefined;
  readonly loadError?: string | undefined;
  readonly group?: string;
}
