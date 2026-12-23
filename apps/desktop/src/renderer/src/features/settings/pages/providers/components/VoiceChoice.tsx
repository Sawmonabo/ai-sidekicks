import { useCallback } from "react";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { VOICE_DICTATION_LANGUAGES, type VoiceKind } from "@ai-sidekicks/contracts/voice";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { MachineSettingRow } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { useSettingsFileLoadingDelay } from "#renderer/features/settings/hooks/useSettingsFileLoadingDelay.js";
import { VOICE_CONTROLS } from "../controls.js";

const names = new Intl.DisplayNames("en", { type: "language" });
const languages = VOICE_DICTATION_LANGUAGES.map((code) => names.of(code) ?? code).sort(
  (left, right) => left.localeCompare(right),
);

/** An unset choice follows this provider, even if the provider later changes its own default. */
export function VoiceChoice({
  section,
  kind,
  hasAccounts,
  hasDefault,
}: {
  readonly section: ProviderSection;
  readonly kind: VoiceKind;
  readonly hasAccounts: boolean;
  readonly hasDefault: boolean;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const preferences = useMachineSettings(bridge);
  const delayed = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const read = useCallback(
    (signal: AbortSignal) =>
      callDaemon(bridge, "voice.list", { provider: section.provider }, { signal }),
    [bridge, section.provider],
  );
  // The live voice list comes from the default account. Dictation languages are local.
  const { reply, retry } = useDaemonRead(kind === "call" && hasDefault ? read : undefined);
  const list = reply?.status === "served" ? reply.value : undefined;
  const member = kind === "call" ? "callVoice" : "dictationLanguage";
  const voice = preferences.settings.voice;
  const value = voice[member] ?? "";
  const choices = kind === "call" ? (list?.voices ?? []) : languages;
  const defaultOption = {
    value: "",
    label:
      list === undefined
        ? `Follow ${section.name}`
        : `Follow ${section.name} · ${list.defaultVoice}`,
  };
  const description =
    kind === "dictation"
      ? `Also the language ${section.name} replies in. Applies to sessions started later.`
      : hasDefault
        ? "Applies from the next call."
        : hasAccounts
          ? `Set a default account for ${section.name} to choose a voice.`
          : `Sign in to ${section.name} under Register an account to choose a voice.`;
  const descriptionLines = [description];
  const control = VOICE_CONTROLS[kind];
  return (
    <MachineSettingRow
      preferences={preferences}
      member="voice"
      control={control}
      descriptionLines={descriptionLines}
      isPastLoadingDelay={delayed}
      renderControlRow={() => (
        <>
          <PreferenceChoiceRow
            control={control}
            descriptionLines={descriptionLines}
            value={value}
            defaultOption={defaultOption}
            isPending={preferences.isPending("voice") || (kind === "call" && !list)}
            options={[
              defaultOption,
              ...(value !== "" && !choices.includes(value)
                ? [{ label: value, value, isDisabled: true }]
                : []),
              ...choices.map((option) => ({ label: option, value: option })),
            ]}
            onChoose={(selected) =>
              preferences.choose("voice", { ...voice, [member]: selected === "" ? null : selected })
            }
          />
          {reply?.status === "refused" ? (
            <InlineRefusal
              code={reply.refusal.code}
              detail={refusedActWords("load voices", reply.refusal)}
              onTryAgain={retry}
            />
          ) : null}
        </>
      )}
    />
  );
}
