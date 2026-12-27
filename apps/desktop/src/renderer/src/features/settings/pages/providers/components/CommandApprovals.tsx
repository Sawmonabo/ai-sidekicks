import "./CommandApprovals.css";

import {
  MACHINE_SETTINGS_DEFAULTS,
  SHARED_SHELL_MODES,
  type CommandApprovalSettings,
  type SharedShellMode,
} from "@ai-sidekicks/contracts/machine/settings";
import { ProviderDisclosure } from "./ProviderDisclosure.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { MachineSettingRow } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useSettingsFileLoadingDelay } from "#renderer/features/settings/hooks/useSettingsFileLoadingDelay.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  COMMAND_APPROVALS,
  GIT_APPROVAL_CONTROLS,
  GIT_APPROVAL_HEADING,
  RESET_APPROVALS,
  SHARED_SHELL_CONTROL,
  YOLO_APPROVAL_CONTROLS,
  YOLO_APPROVAL_HEADING,
} from "../controls.js";

/** Machine-wide approval preferences, independent of the account list and provider sign-in. */
export function CommandApprovals(): React.JSX.Element {
  const preferences = useMachineSettings(usePlatformBridge());
  const delayed = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const settings = preferences.settings.commandApprovals;
  const isPending = preferences.isPending("commandApprovals");
  const resetDisabled = isPending || !hasChanges(settings);
  const choose = (change: Partial<CommandApprovalSettings>): void => {
    preferences.choose("commandApprovals", { ...settings, ...change });
  };

  return (
    <section className="meridian-settings-page__block">
      <MachineSettingRow
        preferences={preferences}
        member="commandApprovals"
        control={COMMAND_APPROVALS}
        descriptionLines={[COMMAND_APPROVALS.hint]}
        isPastLoadingDelay={delayed}
        renderWriteRefusal={(refusal) => (
          <div className="meridian-settings-approvals__refusal">
            <InlineRefusal
              code={refusal.code}
              detail={refusedActWords("save command approvals", refusal)}
              onTryAgain={() => preferences.retry("commandApprovals")}
            />
          </div>
        )}
        renderControlRow={() => (
          <ProviderDisclosure control={COMMAND_APPROVALS}>
            <p className="meridian-settings-page__aside">
              These settings apply to all providers on this computer. Provider and organization
              policies still take precedence.
            </p>
            <PreferenceChoiceRow
              control={SHARED_SHELL_CONTROL}
              descriptionLines={[
                SHELL_OPTIONS[settings.sharedShell].description,
                SHARED_SHELL_CONTROL.hint,
              ]}
              options={SHELL_CHOICES}
              value={settings.sharedShell}
              defaultOption={SHELL_OPTIONS[DEFAULTS.sharedShell]}
              isPending={isPending}
              onChoose={(value) => {
                const sharedShell = SHARED_SHELL_MODES.find((mode) => mode === value);
                if (sharedShell !== undefined) {
                  choose({ sharedShell });
                }
              }}
            />
            <h3 className="meridian-settings-page__section-head">{YOLO_APPROVAL_HEADING}</h3>
            <p className="meridian-settings-page__aside">
              Choose “{SHELL_OPTIONS.byLevel.label}” to show the selected warnings on the terminal
              approval card. The Git switch applies to workflows in every terminal mode.
            </p>
            {YOLO_APPROVAL_CONTROLS.map((control) => (
              <PreferenceToggleRow
                key={control.id}
                control={control}
                descriptionLines={[control.hint]}
                checked={settings[control.member]}
                checkedByDefault={DEFAULTS[control.member]}
                isPending={
                  isPending ||
                  (settings.sharedShell !== "byLevel" && control.member !== "yoloConfirmGit")
                }
                onCheckedChange={(checked) => choose({ [control.member]: checked })}
              />
            ))}
            <h3 className="meridian-settings-page__section-head">{GIT_APPROVAL_HEADING}</h3>
            <p className="meridian-settings-page__aside">
              At Read-only and Ask, confirm selected commands each time a provider asks, even with a
              saved allow rule. Shared terminal requests also flag these Git operations. Turning a
              switch off lets existing rules apply. It never grants permission.
            </p>
            {GIT_APPROVAL_CONTROLS.map((control) => (
              <PreferenceToggleRow
                key={control.id}
                control={control}
                descriptionLines={[<code key="command">{control.hint}</code>]}
                checked={settings.git[control.member]}
                checkedByDefault={DEFAULTS.git[control.member]}
                isPending={isPending}
                onCheckedChange={(checked) =>
                  choose({ git: { ...settings.git, [control.member]: checked } })
                }
              />
            ))}
            <div
              className="meridian-settings-page__actions"
              role="group"
              aria-label={RESET_APPROVALS.label}
              {...(resetDisabled ? settingsControlAnchor(RESET_APPROVALS, "self") : {})}
            >
              <button
                type="button"
                className="meridian-action-button meridian-settings-page__action"
                {...(resetDisabled ? {} : settingsControlAnchor(RESET_APPROVALS))}
                disabled={resetDisabled}
                onClick={() => choose(DEFAULTS)}
              >
                {RESET_APPROVALS.label}
              </button>
            </div>
          </ProviderDisclosure>
        )}
      />
    </section>
  );
}

const DEFAULTS = MACHINE_SETTINGS_DEFAULTS.commandApprovals;

const SHELL_OPTIONS = {
  byLevel: {
    value: "byLevel",
    label: "Ask with YOLO warnings",
    description: "At YOLO, the approval card can flag file deletion and unknown commands.",
  },
  ask: {
    value: "ask",
    label: "Ask without YOLO warnings",
    description: "Skip the warnings about file deletion and unknown commands.",
  },
  disabled: {
    value: "disabled",
    label: "Disabled",
    description:
      "Sidekicks can’t see terminal details, read output or run commands in shared terminals. You can still use them.",
  },
} satisfies { [Mode in SharedShellMode]: { value: Mode; label: string; description: string } };

const SHELL_CHOICES = SHARED_SHELL_MODES.map((mode) => SHELL_OPTIONS[mode]);

function hasChanges(settings: CommandApprovalSettings): boolean {
  return (
    settings.sharedShell !== DEFAULTS.sharedShell ||
    YOLO_APPROVAL_CONTROLS.some(({ member }) => settings[member] !== DEFAULTS[member]) ||
    GIT_APPROVAL_CONTROLS.some(({ member }) => settings.git[member] !== DEFAULTS.git[member])
  );
}
