// The machine settings as a window holds them: the service's last answer, the members a write
// is in flight for, and the members whose last write was refused. Pure values;
// `store.ts` folds answers into them and `holder.ts` owns a
// store's lifetime.

import {
  MACHINE_SETTINGS_DEFAULTS,
  type AccountSwitchPolicy,
  type MachineSettings,
  type MachineSettingsChange,
  type MachineSettingsReading,
  type MailboxChange,
  type NotificationKind,
  type NotificationSettingsChange,
} from "@ai-sidekicks/contracts/machine/settings";

import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";

/**
 * One member a settings write changes. The provider members are written through the provider's
 * own update, so they are no member here.
 */
export type MachineSettingsMember = keyof MachineSettingsChanges;

/** Each provider's switching policy is edited independently, including refusals and retry. */
export type MachineSettingKey = Exclude<MachineSettingsMember, "accountSwitching"> | PolicyKey;

/** The value each control sends. Backup, notifications and voice carry the edited field. */
export type MachineSettingsChanges = {
  [Change in MachineSettingsChange as keyof Change]: Change[keyof Change];
};

/** Identifies the affected row without copying mailbox data onto a refusal. */
export type NotificationField =
  | Exclude<NotificationSettingsChange["field"], "mailbox">
  | MailboxChange["field"];

/** A refusal follows the control that sent the change even after the page reopens. */
export interface MachineSettingsWriteRefusal extends Refusal {
  readonly accountSwitching?: MachineSettingsChanges["accountSwitching"];
  readonly backupField?: keyof MachineSettings["backup"];
  readonly notificationField?: NotificationField;
  readonly notificationKind?: NotificationKind;
  readonly voiceField?: keyof MachineSettings["voice"];
}

/** Everything a settings row needs, rebuilt on transition and held by identity. */
export interface MachineSettingsSnapshot {
  /** The service's last answer, or `undefined` before its feed first delivered. */
  readonly reading: MachineSettingsReading | undefined;
  /** Every member whose write is in flight; a set, since two quick writes are independent. */
  readonly pendingMembers: ReadonlySet<MachineSettingKey>;
  /** The refusal each member's last write was answered with, dropped when it is written again. */
  readonly refusalByMember: ReadonlyMap<MachineSettingKey, MachineSettingsWriteRefusal>;
  /** Why the feed could not be opened, until it opens again or delivers. */
  readonly readRefusal: Refusal | undefined;
  /**
   * Where the feed stands after a refusal: still retried by itself, or its retries spent;
   * `undefined` until a refusal and again once it delivers.
   */
  readonly readRetryStanding: RetryStanding | undefined;
}

/**
 * What a window reads before its store has been acquired or answered. The binding renders it
 * while the acquiring effect settles, so it must equal the store's own opening snapshot.
 */
export const NOTHING_CHOSEN: MachineSettingsSnapshot = {
  reading: undefined,
  pendingMembers: new Set(),
  refusalByMember: new Map(),
  readRefusal: undefined,
  readRetryStanding: undefined,
};

/** The settings a row shows: the service's answer, or the defaults before it answered. */
export function effectiveSettings(snapshot: MachineSettingsSnapshot): MachineSettings {
  return snapshot.reading?.settings ?? MACHINE_SETTINGS_DEFAULTS;
}

/** The row key for one provider in the settings file. */
export function accountSwitchingKey(provider: AccountSwitchPolicy["provider"]): PolicyKey {
  return `${POLICY_PREFIX}${provider}`;
}

/** Whether this edit replaces one provider policy. */
export function isPolicyKey(key: MachineSettingKey): key is PolicyKey {
  return key.startsWith(POLICY_PREFIX);
}

/** The saved value a stale editor or a standing retry would replace. */
export function savedSetting(
  reading: MachineSettingsReading | undefined,
  key: MachineSettingKey,
): unknown {
  return isPolicyKey(key)
    ? reading?.settings.accountSwitching.find(
        (policy) => accountSwitchingKey(policy.provider) === key,
      )
    : reading?.settings[key];
}

const POLICY_PREFIX = "accountSwitching:";
type PolicyKey = `${typeof POLICY_PREFIX}${AccountSwitchPolicy["provider"]}`;
