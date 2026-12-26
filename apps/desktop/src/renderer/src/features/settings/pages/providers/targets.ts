import type { Place } from "@ai-sidekicks/contracts/place";
import type {
  ProviderAccountListResponse,
  ProviderReadiness,
  ProviderCredentialRemedy,
  ProviderAccountId,
  ProviderAccount,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderRow } from "@ai-sidekicks/contracts/provider/declaration";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { listedAccountRegistry } from "#renderer/store/provider-accounts/fold.js";
import { commandControlId, renewalControlId } from "#renderer/routing/readers.js";
import type { SettingsControl } from "../../types.js";
import { hasPastedCredential } from "./account-readout.js";
import { installationState, installationWords, placeName } from "./command/place.js";
import type { VoiceKind } from "@ai-sidekicks/contracts/voice";
import { readinessForProvider } from "./quota-rows.js";
import { VOICE_CONTROLS } from "./controls.js";

/** Settings shared by the section's controls and the search index. */
export function sectionControls(section: ProviderSection) {
  const { provider, name, autoCompactPercent } = section;
  const state = installationState(section);
  const reason =
    state === "notInstalled"
      ? `Install the ${name} command to turn this on.`
      : installationWords(state);
  const heading = name;
  return {
    available: {
      id: provider + "-available",
      label: "Available for new sessions",
      heading,
      ...(state === "installed" ? {} : { hint: reason }),
    },
    settings: { id: `${provider}-settings`, label: "Session settings", heading },
    parallel: {
      id: provider + "-parallel",
      label: "Max parallel sidekicks",
      heading,
      hint: "Set to 0 to disable sidekicks.",
    },
    depth: {
      id: provider + "-depth",
      label: "Max sidekick depth",
      heading,
      hint: "Set to 1 to prevent sidekicks from starting their own sidekicks.",
    },
    compact: {
      id: provider + "-compact",
      label: "Compact automatically",
      heading,
      hint:
        autoCompactPercent === null
          ? "Available after the first reply."
          : "To change this for one session, use its context ring.",
    },
    rules: { id: `${provider}-rules`, label: "Standing rules and protected paths", heading },
    standing: { id: provider + "-standing", label: "Standing rules", heading },
    protected: {
      id: provider + "-protected",
      label: "Protected paths",
      heading,
      hint: `This read-only list includes protected credential files and paths blocked by your global and project settings. ${name} decides which rules apply when they overlap.`,
    },
  };
}

/** A system without a build has no command field unless it has locations to choose from. */
export function showsCommands(section: ProviderSection): boolean {
  return section.places[0].place !== undefined || installationState(section) !== "noBuildForSystem";
}

/** A command label carries its location, never a configured executable path. */
export function commandControl(
  section: ProviderSection,
  place: Place | undefined,
): SettingsControl {
  return {
    id: commandControlId(section.provider, place),
    heading: section.name,
    label: place === undefined ? "Command" : `Command · ${placeName(place)}`,
    hint:
      place === undefined
        ? "The command is checked again when the path changes."
        : "Sessions use the command installed where the project folder lives.",
  };
}

/** The installation-specific rows have one destination for each switch. */
export function declaredPlaces(row: ProviderRow) {
  if (row.kind === "action") return row.places;
  if (row.kind === "setting" && row.control.control === "switch") return row.control.places;
  return undefined;
}

/** Use the driver's visible words and stable row id for declared controls. */
export function declaredControl(
  section: ProviderSection,
  row: ProviderRow,
  place?: Place,
): SettingsControl {
  return {
    id: `row-${commandControlId(section.provider, place)}-${row.id}`,
    heading: section.name,
    label: place === undefined ? row.label : `${row.label} · ${placeName(place)}`,
    ...(row.line === undefined ? {} : { hint: row.line }),
  };
}

/** The language and voice choices explain which provider uses each setting. */
export function voiceControl(section: ProviderSection, kind: VoiceKind) {
  return {
    ...VOICE_CONTROLS[kind],
    heading: section.name,
    hint:
      kind === "call"
        ? `Follows ${section.name}`
        : `Also the language ${section.name} replies in. Applies to sessions started later.`,
  };
}

/** The initial action opens the import preview. */
export function importControl(provider: ProviderId, heading: string) {
  return {
    id: `import-${provider}`,
    heading,
    label: "Import sessions",
    hint: "Copy sessions. Import again to add new ones.",
  };
}

/** Heading shared by the registry and the list in each section. */
export const ACCOUNT_HEADING = "Accounts";

/** Prompt on the masked field for a new or replacement token. */
export const TOKEN_PROMPT = "Paste the token you minted at the provider";

/** Label for an account that signs in through the provider. */
export const SIGN_IN_LABEL = "Sign in";

/** A service remedy outranks a previous refusal and the usual control for this account. */
export function renewalControl(
  account: ProviderAccount,
  readiness: ProviderReadiness | undefined,
  refused?: ProviderCredentialRemedy,
) {
  const providerRemedy =
    readiness?.resolvedAccountId === account.accountId && readiness.state !== "authenticated"
      ? readiness.remedy.kind
      : undefined;
  const remedy =
    providerRemedy === "signIn" || providerRemedy === "pasteToken" ? providerRemedy : refused?.kind;
  const pasted = hasPastedCredential(account);
  const kind = remedy ?? (pasted ? "pasteToken" : "signIn");
  const offered =
    remedy !== undefined ||
    account.healthState === "reauthRequired" ||
    account.healthState === "homeMissing" ||
    (pasted && account.healthState === "indeterminate");
  return {
    id: renewalControlId(account.accountId),
    label: kind === "pasteToken" ? TOKEN_PROMPT : SIGN_IN_LABEL,
    kind,
    offered,
  };
}

/** This is always the new-account control, even if this provider has a default account. */
export function registrationControl(
  section: ProviderSection,
  hasAccounts: boolean,
): SettingsControl {
  return {
    id: `register-${section.provider}`,
    heading: `${section.name} › ${ACCOUNT_HEADING}`,
    label: hasAccounts ? "Add account" : SIGN_IN_LABEL,
  };
}

/** A token registration may already be open on return. */
export function tokenControl(provider: ProviderId, heading: string): SettingsControl {
  return {
    id: `token-${provider}`,
    heading: `${heading} › ${ACCOUNT_HEADING}`,
    label: "Paste a token instead",
    hint: TOKEN_PROMPT,
  };
}

/** The account's id remains stable when its displayed name changes. */
export function accountControls(id: ProviderAccountId) {
  return {
    settings: { id: `account-settings-${id}`, label: "Account settings" },
    check: { id: `check-${id}`, label: "Check now" },
    makeDefault: { id: `default-${id}`, label: "Set as default" },
    billing: { id: `billing-${id}`, label: "Billing" },
    probe: { id: `probe-${id}`, label: "Keep this account fresh" },
    start: { id: `start-window-${id}`, label: "Start each usage window as soon as it opens" },
    wake: { id: `wake-${id}`, label: "Wake this computer for it" },
    rename: { id: `rename-${id}`, label: "Rename" },
    signOut: { id: `sign-out-${id}`, label: "Sign out" },
    remove: { id: `remove-${id}`, label: "Remove" },
  };
}

/** Descriptions reflect the active parent switch and the account's authentication mode. */
export function usageControls(account: ProviderAccount, provider: string) {
  const rows = accountControls(account.accountId);
  return {
    probe: {
      ...rows.probe,
      hint: !account.probeEnabled
        ? "Automatic checks are off. You can still use Check now."
        : account.observedAuthMode === "oauthToken"
          ? "Checks limits every five minutes with a short message on the smallest model. Each check counts toward this account’s spend."
          : `Checks limits every five minutes without spending a turn, signing in or accessing credentials.${hasPastedCredential(account) ? "" : ` ${provider} can renew your login during a check.`}`,
    },
    start: {
      ...rows.start,
      hint: account.probeEnabled
        ? "Sends one short message on the smallest model at each reset. This costs about one small turn per window."
        : "Turn on Keep this account fresh to start windows automatically.",
    },
    wake: {
      ...rows.wake,
      hint:
        account.probeEnabled && account.windowStartEnabled
          ? "Wakes this computer for a reset so the new window starts on time."
          : "Turn on automatic window starts to wake this computer.",
    },
  };
}

/** A memory import names the provider whose terminal memories are available. */
export function memoryControl(id: ProviderAccountId, providerName: string) {
  return { id: `memories-${id}`, label: `Import memories from ${providerName} in the terminal` };
}

/** API keys only show the limit controls when usage windows are available. */
export function showsUsageControls(account: ProviderAccount, hasQuotas: boolean): boolean {
  return account.observedAuthMode !== "apiKey" || hasQuotas;
}

/** An ended login can only be cleared if this account has a saved token. */
export function showsSignOut(account: ProviderAccount): boolean {
  return (
    hasPastedCredential(account) ||
    (account.healthState !== "reauthRequired" && account.healthState !== "homeMissing")
  );
}

/** Index only rows drawn by this service. No account or credential values are searched beyond the displayed name. */
export function providerControlsFor(
  sections: readonly ProviderSection[],
  accounts: ProviderAccountListResponse | undefined,
): SettingsControl[] {
  const registry = accounts && listedAccountRegistry(accounts, sections);
  return sections.flatMap((section) =>
    controlsForSection(
      section,
      registry,
      accounts && readinessForProvider(accounts.readiness, section.provider),
    ),
  );
}

function controlsForSection(
  section: ProviderSection,
  registry: ReturnType<typeof listedAccountRegistry> | undefined,
  readiness: ProviderReadiness | undefined,
): SettingsControl[] {
  const controls = sectionControls(section);
  const result: SettingsControl[] = [controls.available];
  if (showsCommands(section)) {
    for (const { place } of section.places) result.push(commandControl(section, place));
  }
  result.push(controls.settings, controls.parallel);
  if (section.helperDepth !== undefined) result.push(controls.depth);
  result.push(controls.compact);
  for (const row of section.rows) {
    const places = declaredPlaces(row);
    if (places === undefined) result.push(declaredControl(section, row));
    else for (const { place } of places) result.push(declaredControl(section, row, place));
  }
  for (const kind of section.voiceKinds) result.push(voiceControl(section, kind));
  result.push(
    controls.rules,
    controls.standing,
    controls.protected,
    importControl(section.provider, section.name),
  );
  if (!registry) return result;
  let hasAccounts = false;
  for (const account of registry.accounts) {
    if (account.provider !== section.provider) continue;
    hasAccounts = true;
    const { accountId, label } = account;
    const heading = `${section.name} › ${ACCOUNT_HEADING}`;
    result.push({ id: accountId, label, heading });
    const rows = accountControls(accountId);
    const actions: SettingsControl[] = [
      renewalControl(account, readiness),
      rows.settings,
      rows.check,
    ];
    if (!account.isDefault) actions.push(rows.makeDefault);
    actions.push(rows.billing);
    if (
      showsUsageControls(
        account,
        registry.usageWindows.some((window) => window.accountId === accountId),
      )
    )
      actions.push(...Object.values(usageControls(account, section.name)));
    if (account.displayLabel !== undefined) actions.push(rows.rename);
    if (account.memoryImport === null) actions.push(memoryControl(accountId, section.name));
    if (showsSignOut(account)) actions.push(rows.signOut);
    actions.push(rows.remove);
    for (const action of actions) result.push({ ...action, heading: `${heading} › ${label}` });
  }
  result.push(
    registrationControl(section, hasAccounts),
    tokenControl(section.provider, section.name),
  );
  return result;
}
