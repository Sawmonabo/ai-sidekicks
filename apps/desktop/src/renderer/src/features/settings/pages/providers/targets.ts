import {
  ACCOUNT_SWITCH_DEFAULTS,
  type AccountSwitchPolicy,
} from "@ai-sidekicks/contracts/machine/settings";
import type { Place } from "@ai-sidekicks/contracts/place";
import type {
  ProviderAccountListResponse,
  ProviderReadiness,
  ProviderCredentialRemedy,
  ProviderAccountId,
  ProviderAccount,
} from "@ai-sidekicks/contracts/provider/account/record";
import type {
  ProviderRow,
  ProviderSettingControl,
} from "@ai-sidekicks/contracts/provider/declaration";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { listedAccountRegistry } from "#renderer/store/provider-accounts/fold.js";
import { commandControlId, renewalControlId, voiceControlId } from "#renderer/routing/readers.js";
import type { SettingsControl, SettingsControlWith } from "../../types.js";
import { hasPastedCredential } from "./account-readout.js";
import { placeName } from "#renderer/lib/place.js";
import { installationState, installationWords } from "./command/place.js";
import type { VoiceKind } from "@ai-sidekicks/contracts/voice";
import { readinessForProvider } from "./quota-rows.js";

/** Settings shared by the section's controls and the search index. */
export function sectionControls(section: ProviderSection): Readonly<{
  available: SettingsControlWith<"heading">;
  settings: SettingsControlWith<"heading">;
  parallel: Required<SettingsControl>;
  depth: Required<SettingsControl>;
  compact: Required<SettingsControl>;
  rules: SettingsControlWith<"heading">;
  standing: SettingsControlWith<"heading">;
  protected: Required<SettingsControl>;
}> {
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
      hint: `Read-only · Credential files and paths blocked by global or project settings · ${name} resolves overlaps`,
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
export function declaredPlaces(
  row: ProviderRow,
):
  | Extract<ProviderRow, { kind: "action" }>["places"]
  | Extract<ProviderSettingControl, { control: "switch" }>["places"]
  | undefined {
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
export function voiceControl(section: ProviderSection, kind: VoiceKind): Required<SettingsControl> {
  return {
    id: voiceControlId(kind, section.provider),
    label: kind === "call" ? "Speaking voice" : "Dictation language",
    heading: section.name,
    hint:
      kind === "call"
        ? `Follows ${section.name}`
        : `Also the language ${section.name} replies in. Applies to sessions started later.`,
  };
}

/** The initial action opens the import preview. */
export function importControl(provider: ProviderId, heading: string): Required<SettingsControl> {
  return {
    id: `import-${provider}`,
    heading,
    label: "Import sessions",
    hint: "Imports copies · import again for newer sessions",
  };
}

/** Heading shared by the registry and the list in each section. */
export const ACCOUNT_HEADING = "Accounts";

/** Distinguish identical names in registry order, before the switching picker reorders them. */
export function sectionAccounts(
  accounts: readonly ListedProviderAccount[],
  provider: ProviderId,
): ListedProviderAccount[] {
  const listed = accounts.filter((account) => account.provider === provider);
  const counts = new Map<string, number>();
  const repeated = new Set<string>();
  for (const { label } of listed) {
    if (counts.has(label)) repeated.add(label);
    counts.set(label, 0);
  }
  if (!repeated.size) return listed;
  return listed.map((account) => {
    const { label } = account;
    if (!repeated.has(label)) return account;
    const position = (counts.get(label) ?? 0) + 1;
    counts.set(label, position);
    return { ...account, label: `${label} · Account ${formatCount(position)}` };
  });
}

/** One searchable group per provider, separate from selecting an account now. */
export function accountSwitchControls(
  { provider, name }: ProviderSection,
  accounts: readonly ListedProviderAccount[],
  policies: readonly AccountSwitchPolicy[] | undefined,
): Readonly<{
  controls: Readonly<
    Record<"panel" | keyof typeof ACCOUNT_SWITCH_DEFAULTS, SettingsControlWith<"heading">>
  >;
  expected: AccountSwitchPolicy | null;
  rows: readonly (Pick<ListedProviderAccount, "accountId" | "label"> & {
    readonly included: boolean;
    readonly control: SettingsControl;
  })[];
}> {
  const available = accounts.filter((account) => showsUsageControls(account, false));
  const expected = policies?.find((saved) => saved.provider === provider) ?? null;
  const byId = new Map(available.map((account) => [account.accountId, account]));
  const ordered: ListedProviderAccount[] = [];
  for (const id of expected?.accounts ?? ACCOUNT_SWITCH_DEFAULTS.accounts) {
    const account = byId.get(id);
    if (account) {
      ordered.push(account);
      byId.delete(id);
    }
  }
  const hint = policies && switchAccountHint(available, ordered);
  const panel = { id: `switching-${provider}`, label: "Account switching", heading: name };
  const heading = `${name} › ${panel.label}`;
  const controls = {
    panel,
    enabled: {
      id: `switch-automatically-${provider}`,
      label: "Switch accounts automatically",
      hint: "Changes the default at either usage threshold",
      heading,
    },
    accounts: {
      id: `switch-accounts-${provider}`,
      label: "Accounts to use",
      ...(hint && { hint }),
      heading,
    },
    preference: { id: `switch-preference-${provider}`, label: "Preferred order", heading },
    shortThreshold: { id: `switch-short-${provider}`, label: "Short window usage", heading },
    weeklyThreshold: { id: `switch-weekly-${provider}`, label: "Weekly usage", heading },
    autoContinue: {
      id: `continue-automatically-${provider}`,
      label: "Continue chats automatically",
      hint: "After a usage limit, one message explains why work can resume",
      heading,
    },
  } satisfies Record<string, SettingsControl>;
  // The picker draws no individual switches until the saved order is known.
  const rows =
    policies === undefined
      ? []
      : [...ordered, ...byId.values()].map(({ accountId, label, isDefault }, index) => {
          const included = index < ordered.length;
          const control: SettingsControl = {
            id: `switch-account-${accountId}`,
            heading: `${heading} › ${controls.accounts.label}`,
            label: `${included ? formatCount(index + 1) + " · " : ""}${label}${isDefault ? " · Default" : ""}`,
          };
          return { accountId, label, included, control };
        });
  return { controls, expected, rows };
}

function switchAccountHint(
  available: readonly ListedProviderAccount[],
  selected: readonly ListedProviderAccount[],
): string | undefined {
  if (available.length === 0) return "Sign in to two accounts with usage windows";
  if (available.length === 1) return "Sign in to another account with usage windows";
  if (!available.some((account) => account.isDefault))
    return "Set an account with usage windows as the default";
  if (selected.length === 0) return "Include the default and at least one other account";
  if (!selected.some((account) => account.isDefault)) return "Include the default account";
  if (selected.length === 1) return "Include at least one more account";
  return undefined;
}

/** Prompt on the masked field for a new or replacement token. */
export const TOKEN_PROMPT = "Paste the token you minted at the provider";

/** Label for an account that signs in through the provider. */
export const SIGN_IN_LABEL = "Sign in";

/** A service remedy outranks a previous refusal and the usual control for this account. */
export function renewalControl(
  account: ProviderAccount,
  readiness: ProviderReadiness | undefined,
  refused?: ProviderCredentialRemedy,
): SettingsControl & {
  readonly kind: ProviderCredentialRemedy["kind"];
  readonly offered: boolean;
} {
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
export function accountControls(
  id: ProviderAccountId,
): Readonly<
  Record<
    "settings" | "check" | "makeDefault" | "billing" | "rename" | "signOut" | "remove",
    SettingsControl
  >
> {
  return {
    settings: { id: `account-settings-${id}`, label: "Account settings" },
    check: { id: `check-${id}`, label: "Check now" },
    makeDefault: { id: `default-${id}`, label: "Set as default" },
    billing: { id: `billing-${id}`, label: "Billing" },
    rename: { id: `rename-${id}`, label: "Rename" },
    signOut: { id: `sign-out-${id}`, label: "Sign out" },
    remove: { id: `remove-${id}`, label: "Remove" },
  };
}

/** A memory import names the provider whose terminal memories are available. */
export function memoryControl(
  account: ProviderAccount,
  providerName: string,
): SettingsControl | undefined {
  if (account.memoryImport !== null && account.memoryImport.outcome !== "unassigned")
    return undefined;
  const label =
    account.memoryImport === null
      ? `Import memories from ${providerName} in the terminal`
      : "Try importing again";
  return { id: `memories-${account.accountId}`, label };
}

/** A provider offers redemption only on the kind of login it supports. */
export function resetControl(
  section: ProviderSection,
  account: ProviderAccount,
): SettingsControl | undefined {
  if (
    section.resetAuthMode === undefined ||
    account.healthState !== "authenticated" ||
    account.observedAuthMode !== section.resetAuthMode
  )
    return undefined;
  return { id: `usage-resets-${account.accountId}`, label: "Redeem reset" };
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
  policies: readonly AccountSwitchPolicy[] | undefined,
): SettingsControl[] {
  const registry = accounts && listedAccountRegistry(accounts, sections);
  return sections.flatMap((section) =>
    controlsForSection(
      section,
      registry,
      accounts && readinessForProvider(accounts.readiness, section.provider),
      policies,
    ),
  );
}

function controlsForSection(
  section: ProviderSection,
  registry: ReturnType<typeof listedAccountRegistry> | undefined,
  readiness: ProviderReadiness | undefined,
  policies: readonly AccountSwitchPolicy[] | undefined,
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
  const accounts = sectionAccounts(registry.accounts, section.provider);
  for (const account of accounts) {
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
    const resets = resetControl(section, account);
    if (resets) actions.push(resets);
    if (account.displayLabel !== undefined) actions.push(rows.rename);
    const memories = memoryControl(account, section.name);
    if (memories) actions.push(memories);
    if (showsSignOut(account)) actions.push(rows.signOut);
    actions.push(rows.remove);
    for (const action of actions) result.push({ ...action, heading: `${heading} › ${label}` });
  }
  const {
    rows: switches,
    controls: { panel, enabled, accounts: group, ...remaining },
  } = accountSwitchControls(section, accounts, policies);
  result.push(
    registrationControl(section, accounts.length > 0),
    tokenControl(section.provider, section.name),
    panel,
    enabled,
    group,
    ...switches.map((row) => row.control),
    ...Object.values(remaining),
  );
  return result;
}
