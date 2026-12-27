import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type { Place } from "@ai-sidekicks/contracts/place";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { QueuedSkillPick } from "@ai-sidekicks/contracts/run/queue";
import type {
  SessionProviderCommandList,
  SessionServerPrompt,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type { SkillListEntry } from "@ai-sidekicks/contracts/skill";

import { isAvailableInPlace, isDisabledInProject } from "#renderer/store/catalog-origin.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { aliasesOf, consoleWord } from "./console/words.js";

/** A local command, a provider word, a registry entry or a tool-server prompt. */
export type CommandListEntry = Row &
  (
    | { readonly source: "console"; readonly commandId: string }
    | {
        readonly source: "provider";
        readonly providerName: ProviderId;
        readonly scope: string | undefined;
        readonly enabled: boolean | undefined;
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
        readonly callForm: string;
      }
    | { readonly source: "prompt"; readonly prompt: SessionServerPrompt }
    | { readonly source: "argument"; readonly text: string }
  );

/** The command list's inputs at the instant of a read. */
export interface CommandSources {
  readonly persistent?: string | undefined;
  readonly runnableCommands: readonly Pick<CommandDefinition, "id" | "title">[];
  readonly list: SessionProviderCommandList | undefined;
  readonly skills: readonly SkillListEntry[];
  readonly definitions: readonly AgentDefinitionListEntry[];
  readonly projectId: string | undefined;
  readonly place: Place | undefined;
  readonly providerName: ProviderId | undefined;
}

/** A project or user command may take a name the app normally claims. */
export function providerOwns(list: SessionProviderCommandList | undefined, word: string): boolean {
  // Only the driver can confirm that the native goal command is available.
  if (word === "goal") return false;
  return (
    list?.commands.some(
      (entry) =>
        entry.kind === "command" &&
        entry.name === word &&
        (word === "new" || entry.scope === "project" || entry.scope === "user"),
    ) === true
  );
}

/** Only the current provider's bindings and this project's files can contribute rows. */
export function composeCommandList(input: CommandSources): readonly CommandListEntry[] {
  const { list, projectId, providerName } = input;
  const commands: CommandListEntry[] = [];
  const names = new Set<string>();
  for (const command of input.runnableCommands) {
    const name = consoleWord(command.id);
    if (name === undefined || names.has(name) || providerOwns(list, name)) continue;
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
    names.add(name);
    commands.push({
      source: "console",
      key: "console:" + name,
      name,
      description:
        name === "persistent" ? input.persistent : (offered?.description ?? command.title),
      commandId: command.id,
    });
  }
  if (providerName === undefined) return commands;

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
    if (form !== undefined) nativeNames.add(form.callForm.slice(1));
    if (skill.originProvider === providerName) nativeNames.add(skill.name);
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
      (entry.name === "persistent" && !providerOwns(list, entry.name)) ||
      names.has(entry.name) ||
      nativeNames.has(entry.name) ||
      (consoleWord(entry.name) !== entry.name && names.has(consoleWord(entry.name) ?? ""))
    )
      continue;
    names.add(entry.name);
    commands.push({
      source: "provider",
      key: "provider:" + entry.name,
      name: entry.name,
      description: entry.description,
      providerName,
      scope: entry.scope,
      enabled: entry.enabled,
    });
  }
  commands.push(...skills);
  const local = new Set(
    input.definitions
      .filter(
        (entry) =>
          entry.scope === "project" &&
          entry.projectId === projectId &&
          !entry.orphaned &&
          !isDisabledInProject(entry, projectId) &&
          entry.loadErrors.length === 0 &&
          isAvailableInPlace(entry, input.place),
      )
      .map((entry) => entry.callForms[providerName]?.text),
  );
  for (const agent of input.definitions) {
    if (
      agent.orphaned ||
      isDisabledInProject(agent, projectId) ||
      !isAvailableInPlace(agent, input.place) ||
      (agent.scope === "project" && agent.projectId !== projectId)
    )
      continue;
    const callForm = agent.callForms[providerName]?.text;
    if (callForm === undefined || (agent.scope === "global" && local.has(callForm))) continue;
    commands.push({
      source: "agent",
      group: "Sidekicks",
      key: "agent:" + agent.definitionId,
      name: agent.name,
      description: agent.description,
      agent,
      callForm,
      loadError:
        agent.loadErrors.find((failure) => failure.provider === providerName)?.reason ??
        agent.loadErrors[0]?.reason,
    });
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
        words.push(...aliasesOf(entry.name));
        break;
      case "skill":
        words.push(entry.callForm.slice(1));
        break;
      case "agent":
        words.push(entry.callForm);
        break;
      case "prompt":
        words.push(entry.prompt.serverName + ":" + entry.name);
        break;
    }
    return words.some((word) => word.toLowerCase().startsWith(wanted));
  });
}

interface Row {
  readonly name: string;
  readonly key: string;
  readonly description: string | undefined;
  readonly loadError?: string | undefined;
  readonly group?: string;
}
