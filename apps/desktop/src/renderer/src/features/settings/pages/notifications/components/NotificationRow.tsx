import type { ReactNode } from "react";
import type { NotificationKind } from "@ai-sidekicks/contracts/machine/settings";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { MachineSettingRow } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import type { SettingsControl } from "#renderer/features/settings/types.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { NotificationField } from "#renderer/services/machine-settings/snapshot.js";

/** One settings reading and one loading delay for the whole page. */
export interface NotificationFile {
  readonly preferences: MachineSettingsBinding;
  readonly isPastLoadingDelay: boolean;
}

/** Keep a control's label and hint during either read. Retry a write only at its own row. */
export function NotificationRow(props: {
  readonly file: NotificationFile;
  readonly control: SettingsControl;
  readonly field?: NotificationField;
  readonly kind?: NotificationKind;
  readonly waiting?: ReactNode;
  readonly children: ReactNode;
}): React.JSX.Element {
  const { preferences, isPastLoadingDelay } = props.file;
  const { control, field, kind, waiting } = props;
  const descriptionLines = control.hint ? [control.hint] : [];
  const refusal = preferences.refusalFor("notifications");
  const own =
    field && refusal?.notificationField === field && refusal.notificationKind === kind
      ? refusal
      : undefined;
  return (
    <MachineSettingRow
      preferences={{ ...preferences, refusalFor: () => own }}
      member="notifications"
      control={control}
      descriptionLines={descriptionLines}
      isPastLoadingDelay={isPastLoadingDelay}
      {...(own?.code === "attention.delivery.notConfigured" && {
        renderWriteRefusal: () => (
          <InlineRefusal
            isQuiet
            code={own.code}
            detail="Mailbox changed · review the address and server"
          />
        ),
      })}
      renderControlRow={() =>
        waiting === undefined ? (
          props.children
        ) : (
          <PreferenceRow
            control={control}
            controlElementId={undefined}
            descriptionLines={descriptionLines}
            changedFromDefault={undefined}
            renderControl={() => waiting}
          />
        )
      }
    />
  );
}
