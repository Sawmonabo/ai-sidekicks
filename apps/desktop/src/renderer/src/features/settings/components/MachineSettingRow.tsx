// One control kept in the machine's settings file, drawn from the first frame. Until the file has
// been read the row stands with its label and its lines and, once the page's one loading delay has
// run out, `Loading…` in the control's place, so it never shows a value it does not hold and the
// page does not move when the read lands; a read that failed puts `Couldn't load settings` there
// instead, in the quiet look while the app retries by itself, and `Try again` joins it once those
// retries are spent. Once read, the caller draws the control's own row, and a refused write
// draws its strip under it with `Try again` sending the same change again.

import { useState, type ReactNode } from "react";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { MachineSettingsMember } from "#renderer/services/machine-settings/snapshot.js";
import type { SettingsControl } from "../types.js";
import { PreferenceRow } from "./PreferenceRow.js";

/** Props for {@link MachineSettingRow}. */
export interface MachineSettingRowProps {
  /** The window's machine settings, which say whether the file has been read. */
  readonly preferences: Pick<
    MachineSettingsBinding,
    "snapshot" | "refusalFor" | "retry" | "readAgain"
  >;
  /** The member the control writes, whose refused write the row draws. */
  readonly member: MachineSettingsMember;
  /** The findable control the row draws, whose label stands while the file is unread. */
  readonly control: SettingsControl;
  /** The lines under the label while the file is unread, as the control's own row draws them. */
  readonly descriptionLines: readonly ReactNode[];
  /** Whether the page's one loading delay has run out, so the unread row reads `Loading…`. */
  readonly isPastLoadingDelay: boolean;
  /** Include project or place details, when a setting's refusal names one. */
  readonly renderWriteRefusal?: (refusal: ExtendedRefusal) => ReactNode;
  /** Draws the control's own row, once the file has been read. */
  readonly renderControlRow: () => ReactNode;
}

/**
 * A settings-file control's row: its loading or failed line until the file is read, then the
 * control's own row.
 */
export function MachineSettingRow(props: MachineSettingRowProps): React.JSX.Element {
  const { preferences, member } = props;
  const { reading, readRefusal } = preferences.snapshot;
  if (reading === undefined) {
    return (
      <PreferenceRow
        control={props.control}
        controlElementId={undefined}
        descriptionLines={props.descriptionLines}
        changedFromDefault={undefined}
        renderControl={() =>
          readRefusal === undefined ? (
            <LoadingNotice
              isPastDelay={props.isPastLoadingDelay}
              placement="inline"
              title="Loading…"
            />
          ) : (
            <MachineSettingsReadFailure preferences={preferences} />
          )
        }
      />
    );
  }
  const writeRefusal = preferences.refusalFor(member);
  return (
    <>
      {props.renderControlRow()}
      {writeRefusal === undefined ? null : props.renderWriteRefusal !== undefined ? (
        props.renderWriteRefusal(writeRefusal)
      ) : (
        <InlineRefusal
          code={writeRefusal.code}
          detail={writeRefusal.detail}
          onTryAgain={() => {
            preferences.retry(member);
          }}
        />
      )}
    </>
  );
}

/** The feed decides when a row or a dependent action can offer a manual retry. */
export function MachineSettingsReadFailure({
  preferences,
}: {
  readonly preferences: Pick<MachineSettingsBinding, "snapshot" | "readAgain">;
}): React.JSX.Element | null {
  // A synchronous reopen can fail with the same words. Count each press once.
  const [readAgainCount, setReadAgainCount] = useState(0);
  const { readRefusal, readRetryStanding } = preferences.snapshot;
  if (!readRefusal) return null;
  return (
    <InlineRefusal
      code={readRefusal.code}
      detail="Couldn't load settings"
      isQuiet
      onTryAgain={
        readRetryStanding === "spent"
          ? () => {
              setReadAgainCount((count) => count + 1);
              preferences.readAgain();
            }
          : undefined
      }
      attempt={readAgainCount}
    />
  );
}
