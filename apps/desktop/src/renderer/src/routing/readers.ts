import type { AppLinkTarget } from "@ai-sidekicks/contracts/app-link/target";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { Place } from "@ai-sidekicks/contracts/place";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { VoiceKind } from "@ai-sidekicks/contracts/voice";
// What a caller asks of a route once it has one. `routes.ts` owns the grammar; this module owns
// the questions, so a caller never narrows the union's arms by hand and two callers cannot
// disagree about the same route.

import { SKILL_ENTRY_PATH } from "#renderer/lib/skill-entry.js";
import type { AppRoute } from "./routes.js";

/**
 * Destinations on the icon rail, in rail order. Closed; the rail renders exactly these.
 * A tuple rather than a union so the rail's entry table can be checked against it at runtime.
 */
export const RAIL_DESTINATIONS = [
  "sessions",
  "sidekicks",
  "skills",
  "workflows",
  "settings",
] as const;

/** One icon-rail destination, derived from the tuple above. */
export type RailDestination = (typeof RAIL_DESTINATIONS)[number];

/**
 * Which rail destination is current, or `undefined` where the route lights none.
 *
 * Not one-to-one: a session is reached from the sessions destination, so the session screen
 * lights `sessions`, and `Browse plugins` lights `sidekicks`. The rail has no icon for either.
 */
export function railDestinationFor(route: AppRoute): RailDestination | undefined {
  switch (route.kind) {
    case "sessions":
    case "draft":
    case "session":
      return "sessions";
    case "sidekicks":
    case "sidekicks-plugins":
      return "sidekicks";
    case "skills":
      return "skills";
    case "workflows":
      return "workflows";
    case "settings":
      return "settings";
    case "pane-harness":
    case "not-found":
      return undefined;
  }
}

/**
 * The page-scoped selection a settings address carries, or `undefined` where none is.
 * `selection` exists on only one settings arm, so callers read it here instead of narrowing.
 */
export function settingsSelection(route: AppRoute): string | undefined {
  return route.kind === "settings" && route.page !== undefined ? route.selection : undefined;
}

/**
 * The settings address for one page, scoped to a selection where the caller has one.
 * Omits the `selection` key when there is none, which the parse round trip depends on.
 */
export function settingsRoute(page: string, selection: string | undefined): AppRoute {
  return selection === undefined
    ? { kind: "settings", page }
    : { kind: "settings", page, selection };
}

/**
 * The run a workflows address opens, or `undefined` where it names none. `runId` exists on only
 * the Runs tab's arm, so callers read it here instead of narrowing.
 */
export function workflowsRunId(route: AppRoute): string | undefined {
  return route.kind === "workflows" && route.tab === "runs" ? route.runId : undefined;
}

/**
 * The Runs tab's address, on one run's page where the caller names one. Omits the `runId` key
 * when there is none, which the parse round trip depends on.
 */
export function workflowRunsRoute(runId: string | undefined): AppRoute {
  return runId === undefined
    ? { kind: "workflows", tab: "runs" }
    : { kind: "workflows", tab: "runs", runId };
}

/**
 * The saved agent definition a sidekicks address opens, or `undefined` where it names none.
 * `definitionId` exists on only one sidekicks arm, so callers read it here instead of narrowing.
 */
export function routeAgentDefinitionId(route: AppRoute): string | undefined {
  return route.kind === "sidekicks" && route.definition === "saved"
    ? route.definitionId
    : undefined;
}

/**
 * The skill folder a skills address opens, or `undefined` where it names none. `skillId` exists
 * on only one skills arm, so callers read it here instead of narrowing.
 */
export function routeSkillId(route: AppRoute): string | undefined {
  return route.kind === "skills" && route.folder === "existing" ? route.skillId : undefined;
}

/**
 * The address of one skill folder, opened at the file the caller names, relative to the folder,
 * or at its entry file without one. Omits the `filePath` key when there is none, which the parse
 * round trip depends on.
 */
export function skillRoute(skillId: string, filePath: string | undefined): AppRoute {
  return filePath === undefined || filePath === SKILL_ENTRY_PATH
    ? { kind: "skills", folder: "existing", skillId }
    : { kind: "skills", folder: "existing", skillId, filePath };
}

/**
 * The message a session address opens at, as its event cursor, or `undefined` where it names
 * none. `messageAnchorCursor` exists on only the session arm, so callers read it here.
 */
export function sessionMessageAnchorCursor(route: AppRoute): string | undefined {
  return route.kind === "session" ? route.messageAnchorCursor : undefined;
}

/**
 * The address of one session, opened at the message whose event cursor the caller names, such
 * as the one a workflow run's `startedBy` carries. Without a cursor it opens the session as
 * usual; a cursor the session's log does not hold opens it the same way. Omits the
 * `messageAnchorCursor` key when there is none, which the parse round trip depends on.
 */
export function sessionRoute(sessionId: string, messageAnchorCursor: string | undefined): AppRoute {
  return messageAnchorCursor === undefined
    ? { kind: "session", sessionId }
    : { kind: "session", sessionId, messageAnchorCursor };
}

/**
 * The session a route is scoped to, or `undefined` where it names none.
 * `sessionId` exists on only some arms, so callers read it here instead of narrowing.
 */
export function routeSessionId(route: AppRoute): string | undefined {
  switch (route.kind) {
    case "session":
    case "pane-harness":
      return route.sessionId;
    case "sessions":
    case "draft":
    case "sidekicks":
    case "sidekicks-plugins":
    case "skills":
    case "workflows":
    case "settings":
    case "not-found":
      return undefined;
  }
}

/** Structural route comparison, so an unchanged hash costs no transition. */
export function routesAreEqual(left: AppRoute, right: AppRoute): boolean {
  if (left.kind !== right.kind) {
    return false;
  }
  switch (left.kind) {
    case "sessions":
    case "sidekicks-plugins":
      return true;
    case "sidekicks":
      return (
        right.kind === "sidekicks" &&
        left.definition === right.definition &&
        routeAgentDefinitionId(left) === routeAgentDefinitionId(right)
      );
    case "skills":
      return (
        right.kind === "skills" &&
        left.folder === right.folder &&
        routeSkillId(left) === routeSkillId(right) &&
        routeSkillFilePath(left) === routeSkillFilePath(right)
      );
    case "workflows":
      return (
        right.kind === "workflows" &&
        left.tab === right.tab &&
        workflowsRunId(left) === workflowsRunId(right) &&
        (left.tab !== "builder" ||
          (right.tab === "builder" && left.definitionId === right.definitionId))
      );
    case "draft":
      return right.kind === "draft" && left.draftId === right.draftId;
    case "session":
      return (
        right.kind === "session" &&
        left.sessionId === right.sessionId &&
        left.messageAnchorCursor === right.messageAnchorCursor
      );
    case "pane-harness":
      return (
        right.kind === "pane-harness" &&
        left.paneKind === right.paneKind &&
        left.sessionId === right.sessionId
      );
    case "settings":
      return (
        right.kind === "settings" &&
        left.page === right.page &&
        settingsSelection(left) === settingsSelection(right)
      );
    case "not-found":
      return right.kind === "not-found" && left.attempted === right.attempted;
  }
}

/** A command address keeps the installation's location without exposing its executable path. */
export function commandControlId(provider: ProviderId, place: Place | undefined): string {
  return typeof place === "object" ? `${provider}:${place.distro}` : provider;
}

/** A renewal address reveals the account's login controls without authorizing a sign-in. */
export function renewalControlId(accountId: ProviderAccountId): string {
  return `renew-${accountId}`;
}

/** The provider's default account, or its registration controls when there is no account. */
export function providerAccountControlId(provider: ProviderId): string {
  return `accounts-${provider}`;
}

/** Open the model picker's provider, keeping its registration control reachable if a pin is gone. */
export function providerAccountsRoute(
  provider?: ProviderId,
  accountId?: ProviderAccountId | null,
): AppRoute {
  if (provider === undefined) return settingsRoute("providers", undefined);
  const control = providerAccountControlId(provider);
  return settingsRoute("providers", accountId == null ? control : `${control}:${accountId}`);
}

/** Resolve the provider part of an account address. The account id stays opaque to the client. */
export function providerAccountTarget(
  selection: string | undefined,
  sections: readonly ProviderSection[],
): { readonly provider: ProviderId; readonly accountId: string | undefined } | undefined {
  if (selection === undefined) return undefined;
  for (const { provider } of sections) {
    const control = providerAccountControlId(provider);
    if (selection === control) return { provider, accountId: undefined };
    if (selection.startsWith(`${control}:`)) {
      return { provider, accountId: selection.slice(control.length + 1) };
    }
  }
  return undefined;
}

/** The Providers row that configures this kind of speech. */
export function voiceControlId(kind: VoiceKind, provider: ProviderId): string {
  const control = kind === "call" ? "call-voice" : "dictation-language";
  return `${control}:${provider}`;
}

/** A draft opens the global row. A session follows its own conversation’s sign-in. */
export function voiceSettingsRoute(
  kind: VoiceKind,
  provider: ProviderId,
  sessionId: string | undefined,
): AppRoute {
  const control = voiceControlId(kind, provider);
  return settingsRoute("providers", sessionId === undefined ? control : `${control}:${sessionId}`);
}

/** Read only a voice control declared by the addressed provider. */
export function voiceSettingsTarget(
  selection: string | undefined,
  section: ProviderSection,
): { kind: VoiceKind; sessionId: string; id: string } | undefined {
  if (!selection) return undefined;
  for (const kind of section.voiceKinds) {
    const prefix = `${voiceControlId(kind, section.provider)}:`;
    if (selection.startsWith(prefix))
      return { kind, sessionId: selection.slice(prefix.length), id: selection };
  }
  return undefined;
}

/** The address the app opens for a link or a notification. */
export function navigationRoute(target: AppLinkTarget): AppRoute {
  return target.kind === "session"
    ? sessionRoute(target.sessionId, undefined)
    : workflowRunsRoute(target.workflowRunId);
}

// The file a skill folder's address opens, relative to the folder, or `undefined` where the
// folder opens at its entry file or the address names no folder.
function routeSkillFilePath(route: AppRoute): string | undefined {
  return route.kind === "skills" && route.folder === "existing" ? route.filePath : undefined;
}
