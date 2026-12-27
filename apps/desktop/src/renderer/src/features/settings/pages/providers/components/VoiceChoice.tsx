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
import { voiceControl } from "../targets.js";

const names = new Intl.DisplayNames("en", { type: "language" });
const languages = VOICE_DICTATION_LANGUAGES.map((code) => names.of(code) ?? code).sort(
  (left, right) => left.localeCompare(right),
);

/** Only the open panel needs the provider's next-call setting. Dictation is a local choice. */
export function VoiceChoice({
  kind,
  section,
  accountId,
  destination,
}: VoiceSettings & {
  readonly kind: VoiceKind;
  readonly destination: string | undefined;
}): React.JSX.Element {
  const row = voiceControl(section, kind);
  const control = destination === undefined ? row : { ...row, id: destination };
  return kind === "call" ? (
    <SpeakingVoice section={section} accountId={accountId} control={control} />
  ) : (
    <DictationLanguage section={section} control={control} />
  );
}

interface VoiceSettings {
  readonly section: ProviderSection;
  readonly accountId: ProviderAccountId | undefined;
}

function SpeakingVoice({
  section,
  accountId,
  control,
}: VoiceSettings & { readonly control: ReturnType<typeof voiceControl> }): React.JSX.Element {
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
      control={control}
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
          <span className="meridian-settings-page__aside">{control.hint}</span>
        </output>
      )}
    />
  );
}

function DictationLanguage({
  section,
  control,
}: {
  readonly section: ProviderSection;
  readonly control: ReturnType<typeof voiceControl>;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const preferences = useMachineSettings(bridge);
  const delayed = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const voice = preferences.settings.voice;
  const value = voice.dictationLanguage ?? "";
  const defaultOption = { value: "", label: `Follow ${section.name}` };
  const descriptionLines = [control.hint];
  return (
    <MachineSettingRow
      preferences={{
        ...preferences,
        refusalFor: (member) => {
          const refusal = preferences.refusalFor(member);
          return refusal?.voiceField === "dictationLanguage" ? refusal : undefined;
        },
      }}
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
              dictationLanguage: selected === "" ? null : selected,
            })
          }
        />
      )}
    />
  );
}
