import { useState, type ReactNode } from "react";
import "./AccountSwitching.css";
import {
  ACCOUNT_SWITCH_DEFAULTS,
  ACCOUNT_SWITCH_PREFERENCES,
  ACCOUNT_SWITCH_THRESHOLD_MAX,
  ACCOUNT_SWITCH_THRESHOLD_MIN,
  MACHINE_ACCOUNT_SWITCHING_CHANGED_CODE,
  type AccountSwitchPolicy,
  type AccountSwitchPreference,
} from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import { NumberSlider } from "#renderer/components/NumberSlider/NumberSlider.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { ChangedFromDefaultMark } from "#renderer/features/settings/components/ChangedFromDefaultMark.js";
import {
  MachineSettingRow,
  MachineSettingsReadFailure,
} from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useSettingsFileLoadingDelay } from "#renderer/features/settings/hooks/useSettingsFileLoadingDelay.js";
import type { SettingsControl, SettingsControlWith } from "#renderer/features/settings/types.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { formatCount, formatExactPercent } from "#renderer/lib/wire/figures.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { accountSwitchingKey } from "#renderer/services/machine-settings/snapshot.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { accountSwitchControls, switchingAccountControl } from "../targets.js";
import { ProviderDisclosure } from "./ProviderDisclosure.js";

const preferenceLabels: Record<AccountSwitchPreference, string> = {
  soonestReset: "Soonest weekly reset",
  accountOrder: "Account order",
};
const choices = ACCOUNT_SWITCH_PREFERENCES.map((value) => ({
  value,
  label: preferenceLabels[value],
}));

/** Each change replaces only this provider's policy. Resuming chats is a separate opt-in. */
export function AccountSwitching({
  section,
  accounts,
  preferences,
}: {
  readonly section: ProviderSection;
  readonly accounts: readonly ListedProviderAccount[];
  readonly preferences: MachineSettingsBinding;
}): ReactNode {
  const { provider } = section;
  const { controls, available } = accountSwitchControls(section, accounts);
  const delayed = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const key = accountSwitchingKey(provider);
  const pending = preferences.isPending(key);
  const expected =
    preferences.settings.accountSwitching.find((saved) => saved.provider === provider) ?? null;
  const policy: AccountSwitchPolicy = expected ?? {
    ...ACCOUNT_SWITCH_DEFAULTS,
    provider,
    accounts: [...ACCOUNT_SWITCH_DEFAULTS.accounts],
  };

  function change(edit: Partial<AccountSwitchPolicy>): void {
    if (!pending && preferences.isUnchanged(key))
      preferences.choose("accountSwitching", { expected, policy: { ...policy, ...edit } });
  }
  function row(
    field: Exclude<keyof AccountSwitchPolicy, "provider">,
    content: ReactNode,
  ): ReactNode {
    const control: SettingsControl = controls[field];
    return (
      <MachineSettingRow
        key={field}
        preferences={{
          ...preferences,
          refusalFor: (member) => {
            const failure = preferences.refusalFor(member);
            const attempted = failure?.accountSwitching;
            return attempted?.policy.provider === provider &&
              !deepEqual(
                attempted.policy[field],
                (attempted.expected ?? ACCOUNT_SWITCH_DEFAULTS)[field],
              )
              ? failure
              : undefined;
          },
        }}
        member={key}
        control={control}
        descriptionLines={control.hint ? [control.hint] : []}
        isPastLoadingDelay={delayed}
        renderControlRow={() => content}
        renderWriteRefusal={(refusal) =>
          refusal.code === MACHINE_ACCOUNT_SWITCHING_CHANGED_CODE ? (
            <>
              <InlineRefusal
                isQuiet
                code={refusal.code}
                detail="Account settings changed elsewhere. Review them and choose again."
              />
              <MachineSettingsReadFailure preferences={preferences} />
            </>
          ) : (
            <InlineRefusal
              code={refusal.code}
              detail={refusedActWords("save account settings", refusal)}
              onTryAgain={() => preferences.retry(key)}
            />
          )
        }
      />
    );
  }
  function toggle(field: "enabled" | "autoContinue"): ReactNode {
    const control = controls[field];
    return row(
      field,
      <PreferenceToggleRow
        control={control}
        descriptionLines={[control.hint]}
        checked={policy[field]}
        checkedByDefault={ACCOUNT_SWITCH_DEFAULTS[field]}
        isPending={pending}
        onCheckedChange={(value) => change({ [field]: value })}
      />,
    );
  }

  return (
    <ProviderDisclosure control={controls.panel}>
      {toggle("enabled")}
      {row(
        "accounts",
        <SwitchAccounts
          control={controls.accounts}
          accounts={available}
          selected={policy.accounts}
          pending={pending}
          onChange={(accounts) => change({ accounts })}
        />,
      )}
      {row(
        "preference",
        <PreferenceChoiceRow
          control={controls.preference}
          value={policy.preference}
          defaultOption={{
            value: ACCOUNT_SWITCH_DEFAULTS.preference,
            label: preferenceLabels[ACCOUNT_SWITCH_DEFAULTS.preference],
          }}
          options={choices}
          isPending={pending}
          onChoose={(value) => {
            const preference = ACCOUNT_SWITCH_PREFERENCES.find((choice) => choice === value);
            if (preference !== undefined) change({ preference });
          }}
        />,
      )}
      {(["shortThreshold", "weeklyThreshold"] as const).map((field) =>
        row(
          field,
          <UsageThreshold
            control={controls[field]}
            defaultValue={ACCOUNT_SWITCH_DEFAULTS[field]}
            saved={policy[field]}
            pending={pending}
            onChange={(value) => change({ [field]: value })}
          />,
        ),
      )}
      {toggle("autoContinue")}
    </ProviderDisclosure>
  );
}

function SwitchAccounts({
  control,
  accounts,
  selected,
  pending,
  onChange,
}: {
  readonly control: SettingsControlWith<"heading">;
  readonly accounts: readonly ListedProviderAccount[];
  readonly selected: AccountSwitchPolicy["accounts"];
  readonly pending: boolean;
  readonly onChange: (accounts: AccountSwitchPolicy["accounts"]) => void;
}): ReactNode {
  const byId = new Map(accounts.map((account) => [account.accountId, account]));
  const ordered: ListedProviderAccount[] = [];
  for (const id of selected) {
    const account = byId.get(id);
    if (account) {
      ordered.push(account);
      byId.delete(id);
    }
  }
  const ids = ordered.map((account) => account.accountId);
  function move(from: number, to: number): void {
    const moved = [...ids];
    moved.splice(from, 1);
    moved.splice(to, 0, ids[from]!);
    onChange(moved);
  }
  return (
    <div
      className="meridian-accounts__controls"
      role="group"
      aria-label={control.label}
      {...settingsControlAnchor(control, "self")}
    >
      <div>
        <h4 className="meridian-settings-page__section-head">{control.label}</h4>
        <p className="meridian-settings-page__aside">{control.hint}</p>
      </div>
      {[...ordered, ...byId.values()].map((account, index) => {
        const { accountId, label, isDefault } = account;
        const included = index < ids.length;
        return (
          <div
            key={accountId}
            className="meridian-settings-page__actions"
            tabIndex={-1}
            {...settingsControlAnchor(switchingAccountControl(account, control))}
          >
            <Switch
              label={`${included ? formatCount(index + 1) + " · " : ""}${label}${isDefault ? " · Default" : ""}`}
              checked={included}
              disabled={pending}
              onCheckedChange={(checked) =>
                onChange(checked ? [...ids, accountId] : ids.filter((id) => id !== accountId))
              }
            />
            {included && <ChangedFromDefaultMark isOnByDefault={false} />}
            {included && ids.length > 1 && (
              <>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  aria-label={`Move ${label} up`}
                  disabled={pending || index === 0}
                  onClick={() => move(index, index - 1)}
                >
                  Move up
                </button>
                <button
                  type="button"
                  className="meridian-clickable-word"
                  aria-label={`Move ${label} down`}
                  disabled={pending || index === ids.length - 1}
                  onClick={() => move(index, index + 1)}
                >
                  Move down
                </button>
              </>
            )}
          </div>
        );
      })}
    </div>
  );
}

function UsageThreshold({
  control,
  defaultValue,
  saved,
  pending,
  onChange,
}: {
  readonly control: SettingsControl;
  readonly defaultValue: number;
  readonly saved: number;
  readonly pending: boolean;
  readonly onChange: (value: number) => void;
}): ReactNode {
  const [preview, setPreview] = useState<number>();
  const percent = preview ?? saved;
  const valueText = formatExactPercent(percent);
  return (
    <PreferenceRow
      control={control}
      controlElementId={undefined}
      descriptionLines={[]}
      changedFromDefault={
        saved === defaultValue
          ? undefined
          : {
              defaultDescription: `${formatExactPercent(defaultValue)} by default`,
            }
      }
      renderControl={() => (
        <div className="meridian-settings-switch-threshold">
          <NumberSlider
            label={control.label}
            valueText={valueText}
            minimum={ACCOUNT_SWITCH_THRESHOLD_MIN}
            maximum={ACCOUNT_SWITCH_THRESHOLD_MAX}
            step={1}
            value={percent}
            disabled={pending}
            onPreview={setPreview}
            onCancel={() => setPreview(undefined)}
            onReset={() => {
              setPreview(undefined);
              if (saved !== defaultValue) onChange(defaultValue);
            }}
            onCommit={(value) => {
              setPreview(undefined);
              if (value !== saved) onChange(value);
            }}
          />
          <span aria-hidden="true">{valueText}</span>
        </div>
      )}
    />
  );
}
