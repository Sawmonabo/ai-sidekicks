import { useId, useMemo } from "react";
import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import { VOICE_DICTATION_LANGUAGES, type VoiceKind } from "@ai-sidekicks/contracts/voice";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { MachineSettingRow } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import { useSettingsFileLoadingDelay } from "#renderer/features/settings/hooks/useSettingsFileLoadingDelay.js";
import { VOICE_CONTROLS } from "../controls.js";

const names = new Intl.DisplayNames("en", { type: "language" });
const languages = VOICE_DICTATION_LANGUAGES.map((code) => names.of(code) ?? code).sort(
  (left, right) => left.localeCompare(right),
);

/** Only the open panel needs the provider's next-call setting. Dictation is a local choice. */
export function VoiceChoice({
  kind,
  section,
  accountId,
}: VoiceSettings & { readonly kind: VoiceKind }): React.JSX.Element {
  return kind === "call" ? (
    <SpeakingVoice section={section} accountId={accountId} />
  ) : (
    <DictationLanguage section={section} />
  );
}

interface VoiceSettings {
  readonly section: ProviderSection;
  readonly accountId: ProviderAccountId | undefined;
}

function SpeakingVoice({ section, accountId }: VoiceSettings): React.JSX.Element {
  const bridge = usePlatformBridge();
  const id = useId();
  const read = useMemo(
    () =>
      accountId === undefined
        ? undefined
        : (signal: AbortSignal) =>
            callDaemon(bridge, "voice.list", { provider: section.provider, accountId }, { signal }),
    [accountId, bridge, section.provider],
  );
  const { reply } = useDaemonRead(read);
  const name = reply?.status === "served" ? reply.value.selectedName : null;
  return (
    <PreferenceRow
      control={VOICE_CONTROLS.call}
      controlElementId={id}
      descriptionLines={[]}
      changedFromDefault={undefined}
      renderControl={() => (
        <output id={id} tabIndex={0}>
          {name !== null && (
            <>
              {name}
              <br />
            </>
          )}
          <span className="meridian-settings-page__aside">Follows {section.name}</span>
        </output>
      )}
    />
  );
}

function DictationLanguage({ section }: { readonly section: ProviderSection }): React.JSX.Element {
  const bridge = usePlatformBridge();
  const preferences = useMachineSettings(bridge);
  const delayed = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const voice = preferences.settings.voice;
  const value = voice.dictationLanguage ?? "";
  const defaultOption = { value: "", label: `Follow ${section.name}` };
  const descriptionLines = [
    `Also the language ${section.name} replies in. Applies to sessions started later.`,
  ];
  const control = VOICE_CONTROLS.dictation;
  return (
    <MachineSettingRow
      preferences={preferences}
      member="voice"
      control={control}
      descriptionLines={descriptionLines}
      isPastLoadingDelay={delayed}
      renderControlRow={() => (
        <PreferenceChoiceRow
          control={control}
          descriptionLines={descriptionLines}
          value={value}
          defaultOption={defaultOption}
          isPending={preferences.isPending("voice")}
          options={[
            defaultOption,
            ...(value !== "" && !languages.includes(value)
              ? [{ label: value, value, isDisabled: true }]
              : []),
            ...languages.map((option) => ({ label: option, value: option })),
          ]}
          onChoose={(selected) =>
            preferences.choose("voice", {
              ...voice,
              dictationLanguage: selected === "" ? null : selected,
            })
          }
        />
      )}
    />
  );
}
