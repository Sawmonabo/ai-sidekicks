import { useState, type ReactNode } from "react";
import type { DeviceEntry, MachineEntry } from "@ai-sidekicks/contracts/device";
import { MACHINE_OR_DEVICE_NAME_MAX_LEN } from "@ai-sidekicks/contracts/trust-statement";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatDate, formatRelativeTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import type { DevicesPageProps } from "#renderer/registries/devices.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** The local switches are settings on this machine. Another machine can only be switched off. */
export function MachineCard({
  machine,
  replacement,
  page,
  statementHead,
  now,
  historical,
  changed,
}: CardProps & {
  readonly machine: MachineEntry;
  readonly replacement: string | undefined;
}): ReactNode {
  const { machineId, name } = machine;
  const local = machineId === page.here;
  return (
    <article className="meridian-settings-page__block" {...page.anchor(machineId)}>
      <div className="meridian-settings-page__actions">
        <strong>
          <bdi>{name}</bdi>
        </strong>
        {local && <span>This computer</span>}
      </div>
      <p className="meridian-settings-page__state">
        <bdi>{machine.platform}</bdi> · version <WireFigure value={machine.serviceVersion} /> ·{" "}
        <Presence row={machine} now={now} historical={historical} />
      </p>
      {replacement !== undefined && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words={`The key for ${name} changed. The old key no longer works.`}
          politeness="polite"
          attempt={replacement}
        />
      )}
      {local && page.localControls}
      {statementHead !== null && (
        <Actions
          key={statementHead}
          page={page}
          row={machine}
          statementHead={statementHead}
          changed={changed}
        />
      )}
    </article>
  );
}

/** Revocation leaves descendants linked, so preserve both the warning and pending computers. */
export function DeviceCard({
  device,
  page,
  statementHead,
  now,
  historical,
  changed,
  revoked,
  names,
}: CardProps & {
  readonly device: DeviceEntry;
  readonly revoked: ReadonlyMap<DeviceEntry["deviceId"], string>;
  readonly names: ReadonlyMap<MachineEntry["machineId"], string>;
}): ReactNode {
  const locale = useClockLocale();
  const { deviceId, name, linkedAt, linkedBy } = device;
  const active = device.revokedAt === null;
  const source = linkedBy.signer === "device" ? revoked.get(linkedBy.deviceId) : undefined;
  return (
    <article className="meridian-settings-page__block" {...page.anchor(deviceId)}>
      <strong>
        <bdi>{name}</bdi>
      </strong>
      <p className="meridian-settings-page__state">
        <bdi>{device.platform}</bdi>
        {device.appVersion !== null && (
          <>
            {" "}
            · <WireFigure value={device.appVersion} />
          </>
        )}
        {active && (
          <>
            {" "}
            · <Presence row={device} now={now} historical={historical} />
          </>
        )}
        {" · Linked "}
        <WireFigure
          value={formatDate(linkedAt, locale, "monthDay")}
          hoverLabel={formatZonedDateTime(linkedAt, locale)}
        />
      </p>
      {active && device.seenInTwoPlaces && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words="Seen in two places at once. Revoke it if you did not expect this."
          politeness="polite"
        />
      )}
      {active && source !== undefined && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words={`Linked from ${source}, which you revoked. Revoke it if that device was lost.`}
          politeness="polite"
        />
      )}
      {!active &&
        device.revokePendingOnMachineIds.map((id) => {
          const machine = names.get(id);
          return (
            machine !== undefined && (
              <p key={id} className="meridian-settings-page__state">
                <bdi>{machine}</bdi> drops it when it next connects.
              </p>
            )
          );
        })}
      {statementHead !== null && (
        <Actions
          key={statementHead}
          page={page}
          row={device}
          statementHead={statementHead}
          changed={changed}
        />
      )}
    </article>
  );
}

interface CardProps {
  readonly page: DevicesPageProps;
  readonly now: number;
  readonly historical: ReactNode;
  readonly statementHead: string | null;
  readonly changed: () => void;
}

function Presence({
  row,
  now,
  historical,
}: Pick<CardProps, "now" | "historical"> & {
  readonly row: MachineEntry | DeviceEntry;
}): ReactNode {
  const locale = useClockLocale();
  const machine = "machineId" in row;
  if (machine ? row.reachable : row.connected) {
    if (historical !== undefined)
      return (
        <>
          {machine ? "Reachable" : "Connected"} at {historical}
        </>
      );
    return machine ? "Reachable" : "Connected now";
  }
  if (row.lastSeenAt === null) return machine ? "Not reachable" : "Not connected";
  return (
    <>
      {machine ? "Not reachable · last seen " : "Last seen "}
      <WireFigure
        value={formatRelativeTime(row.lastSeenAt, now, locale)}
        hoverLabel={formatZonedDateTime(row.lastSeenAt, locale)}
      />
    </>
  );
}

// A change to the verified head replaces the action group, including any unsubmitted confirmation.
function Actions({
  row,
  statementHead,
  page,
  changed,
}: Pick<CardProps, "page" | "changed"> & {
  readonly row: MachineEntry | DeviceEntry;
  readonly statementHead: string;
}): ReactNode {
  const bridge = usePlatformBridge();
  const [confirming, ask] = useState(false);
  const edit = useRowEdit();
  const { Rename } = page;
  const machine = "machineId" in row;
  const revoked = !machine && row.revokedAt !== null;
  const action = machine ? "Remove" : revoked ? "Forget" : "Revoke";
  const question = machine
    ? `Remove ${row.name}? Linked devices stop reaching it. Its sessions stay on it.`
    : `Revoke ${row.name}? It is signed out everywhere and cannot link again.`;

  async function rename(name: string): Promise<DaemonReply<unknown>> {
    const result = machine
      ? await callDaemon(bridge, "controlPlane.call", {
          procedure: "machine.rename",
          input: { machineId: row.machineId, statementHead, name },
        })
      : await callDaemon(bridge, "controlPlane.call", {
          procedure: "device.rename",
          input: { deviceId: row.deviceId, statementHead, name },
        });
    changed();
    return result;
  }

  function remove(): void {
    edit.submit(
      async () => {
        const result = machine
          ? await callDaemon(bridge, "controlPlane.call", {
              procedure: "machine.remove",
              input: { machineId: row.machineId, statementHead },
            })
          : await callDaemon(bridge, "controlPlane.call", {
              procedure: revoked ? "device.forget" : "device.revoke",
              input: { deviceId: row.deviceId, statementHead },
            });
        changed();
        return result;
      },
      () => ask(false),
    );
  }

  const other =
    machine && page.here !== undefined && row.machineId !== page.here && row.remoteControl;
  return (
    <>
      {other &&
        page.renderRemoteOff(row.machineId, edit.pending || confirming, () =>
          edit.submit(async () => {
            const result = await callDaemon(bridge, "controlPlane.call", {
              procedure: "machine.remoteControl.update",
              input: { machineId: row.machineId, statementHead },
            });
            changed();
            return result;
          }),
        )}
      {confirming ? (
        <Confirmation
          action={action}
          question={question}
          pending={edit.pending}
          cancel={() => {
            if (!edit.pending) {
              ask(false);
              edit.clear();
            }
          }}
          accept={remove}
        />
      ) : (
        <div className="meridian-settings-page__actions">
          {!revoked && (
            <Rename
              name={row.name}
              label={machine ? "Computer name" : "Device name"}
              rename={rename}
              canSubmit={(draft) =>
                draft.trim() !== "" && Array.from(draft).length <= MACHINE_OR_DEVICE_NAME_MAX_LEN
              }
            />
          )}
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={edit.pending}
            onClick={() => {
              edit.clear();
              if (revoked) remove();
              else ask(true);
            }}
          >
            {action}
          </button>
        </div>
      )}
      {edit.refusal && (
        <InlineRefusal
          code={edit.refusal.code}
          isQuiet
          detail={refusedActWords(
            confirming || revoked
              ? `${action.toLowerCase()} ${machine ? "computer" : "device"}`
              : "turn off Remote Control",
            edit.refusal,
          )}
          attempt={edit.refusal}
        />
      )}
    </>
  );
}

function Confirmation({
  action,
  question,
  pending,
  cancel,
  accept,
}: {
  readonly action: string;
  readonly question: string;
  readonly pending: boolean;
  readonly cancel: () => void;
  readonly accept: () => void;
}): ReactNode {
  const confirm = useInlineConfirm(cancel, "last-button");
  return (
    <div {...confirm} role="group" aria-label={question}>
      <AnnouncedLine
        element="p"
        className="meridian-settings-page__state"
        words={question}
        politeness="polite"
      />
      <div className="meridian-settings-page__actions">
        <button
          type="button"
          className="meridian-action-button"
          disabled={pending}
          onClick={cancel}
        >
          Cancel
        </button>
        <button
          type="button"
          className="meridian-action-button meridian-settings-page__action--destructive"
          disabled={pending}
          onClick={accept}
        >
          {action}
        </button>
      </div>
    </div>
  );
}
