import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { SessionProviderCommandList } from "@ai-sidekicks/contracts/session/controls/methods";
import type { ProviderCommandReadState } from "#renderer/services/daemon/session/provider-commands.js";
import type { ComposerControl, ControlChoice } from "#renderer/hooks/useComposerControls.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { readSlashCommandName } from "../../slash-command-syntax.js";
import type { CommandOutcome } from "../../types.js";
import { consoleWord, type ConsoleWord, isExtendedGoalSpelling } from "./words.js";

/** Only the session's provider may contribute spellings. A new draft has no inventory. */
export interface CommandScope {
  readonly providerName: ProviderId | undefined;
  readonly section: ProviderSection | undefined;
  readonly list: SessionProviderCommandList | undefined;
  readonly pending: boolean;
  readonly speed: ComposerControl | undefined;
  readonly exact: ReadonlyMap<string, CommandRow>;
  readonly aliases: ReadonlyMap<string, CommandRow>;
}

/** Both the picker and Send resolve the original spelling against the latest inventory. */
export type CommandResolution =
  | { readonly kind: "control"; readonly word: ConsoleWord }
  | { readonly kind: "speed"; readonly choice: ControlChoice }
  | { readonly kind: "answer"; readonly word: string }
  | { readonly kind: "blocked"; readonly reason: string }
  | { readonly kind: "typed" };

/** The subsystem name a failure of a command the composer ran carries. */
export const CONSOLE_COMMAND_REFUSAL_ORIGIN = "composer-commands";

/** The line handler for a driver answer. It never appears as a slash word. */
export const PROVIDER_ANSWER = "session.providerCommand.answer";

/** Index one frame once for completion. A restriction on any alias target wins a tie. */
export function commandScope(
  providerName: ProviderId | undefined,
  section: ProviderSection | undefined,
  inventory?: { sessionId: string; reading: ProviderCommandReadState },
  speed?: ComposerControl,
): CommandScope {
  const list =
    inventory?.reading.phase === "served" &&
    inventory.reading.list.sessionId === inventory.sessionId
      ? inventory.reading.list
      : undefined;
  const exact = new Map<string, CommandRow>();
  const aliases = new Map<string, CommandRow>();
  for (const row of list?.commands ?? []) {
    if (row.binding.providerName !== providerName || row.kind === "prompt") continue;
    // Only a slash skill can shadow a slash spelling. Dollar skills use their own names.
    if (row.kind === "skill" && !list?.skillsUseSlash) continue;
    if (row.kind === "command" || !exact.has(row.name)) exact.set(row.name, row);
    if (row.kind !== "command") continue;
    for (const alias of row.declaration?.aliases ?? []) {
      if (!aliases.has(alias) || row.scope === "terminal" || row.enabled === false)
        aliases.set(alias, row);
    }
  }
  return { providerName, section, list, pending: !!inventory && !list, speed, exact, aliases };
}

/** A command's own name takes precedence over an alias on another command. */
export function resolveCommand(spelling: string, scope: CommandScope): CommandResolution {
  const { section } = scope;
  // An exact project /new may override the alias as soon as this frame arrives.
  if ((spelling === "new" && scope.pending) || (!section && isExtendedGoalSpelling(spelling)))
    return { kind: "blocked", reason: "Wait for this session’s commands to load" };
  const local = consoleWord(spelling, section);
  const exact = scope.exact.get(spelling);
  const row = exact ?? scope.aliases.get(spelling);
  const refusal = restricted(row);
  if (refusal) return refusal;
  const reserved =
    local === "goal" ||
    local === "voice" ||
    local === "workflow" ||
    spelling === "clear" ||
    spelling === "reset" ||
    (spelling === "new" && !exact);
  const custom =
    row?.kind === "command" &&
    (row.declaration !== undefined
      ? row.declaration.builtin !== true
      : row.scope === "project" || row.scope === "user");
  if (!reserved && (custom || row?.kind === "skill")) return { kind: "typed" };
  const name = row?.kind === "command" && row.declaration?.builtin ? row.name : spelling;
  const routes = section?.commandRoutes;
  const route = routes && Object.hasOwn(routes, name) ? routes[name] : undefined;
  if (route === "unavailable")
    return { kind: "blocked", reason: "This command isn’t available here" };
  if (route === "answer" && !reserved) return { kind: "answer", word: name };
  const word = local ?? (route === "review" ? "review" : consoleWord(name, section));
  // A hard-coded shortcut cannot re-enable a restricted primary spelling.
  if (word !== undefined && word !== spelling) {
    const primary = restricted(scope.exact.get(word) ?? scope.aliases.get(word));
    if (primary) return primary;
  }
  if (word === "review") {
    for (const [target, operation] of Object.entries(routes ?? {})) {
      if (operation !== "review") continue;
      const review = restricted(scope.exact.get(target));
      if (review) return review;
    }
  }
  if (word !== undefined && word !== "fast") return { kind: "control", word };
  if (word === "fast" && scope.speed?.press) return { kind: "control", word };
  if (word === undefined && routes?.["fast"] === "serviceTier" && row?.kind !== "command") {
    const choices = scope.speed?.shortcuts;
    const choice =
      choices?.find((entry) => entry.name === spelling) ??
      choices?.find((entry) => entry.aliases?.includes(spelling));
    if (choice) return restricted(scope.exact.get(choice.name)) ?? { kind: "speed", choice };
  }
  if (word === "fast" || route === "serviceTier")
    return { kind: "blocked", reason: "This output speed isn’t available for the current model" };
  return { kind: "typed" };
}

/** Refuse in place, without invoking a palette action or sending the line as text. */
export function commandUnavailable(
  word: string,
  reason = "This command can’t run here with that input",
): Extract<CommandOutcome, { status: "refused" }> {
  return {
    status: "refused",
    refusal: commandFailedRefusal(
      CONSOLE_COMMAND_REFUSAL_ORIGIN,
      { title: "run /" + word },
      reason,
    ),
  };
}

/** A secondary sender cannot invoke lead controls or silently turn one into prose. */
export function blockedCommand(
  line: string,
  reason: string,
  recognized: (name: string) => boolean,
): Refusal | undefined {
  const name = readSlashCommandName(line);
  return name && recognized(name) ? commandUnavailable(name, reason).refusal : undefined;
}

/** Scratch messages and steers can address a native goal, but have no lead controls. */
export function blockedSecondaryCommand(
  line: string,
  provider: ProviderSection | undefined,
  reason: string,
): Refusal | undefined {
  const name = readSlashCommandName(line);
  if (!name) return undefined;
  const match = resolveCommand(name, commandScope(provider?.provider, provider));
  if (match.kind === "typed" || (match.kind === "control" && match.word === "goal"))
    return undefined;
  return commandUnavailable(name, match.kind === "blocked" ? match.reason : reason).refusal;
}

type CommandRow = SessionProviderCommandList["commands"][number];

function restricted(row: CommandRow | undefined): CommandResolution | undefined {
  if (row?.scope === "terminal")
    return { kind: "blocked", reason: "Use the provider’s terminal for this command" };
  if (row?.enabled === false)
    return { kind: "blocked", reason: "The provider disabled this command" };
  return undefined;
}
