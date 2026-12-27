import { useSyncExternalStore, type ReactNode } from "react";
import type { DeviceListReading } from "@ai-sidekicks/contracts/device";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatClockTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import type { DevicesPageProps } from "#renderer/registries/devices.js";
import { useDeviceList } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { WebAccount } from "#renderer/services/web/account.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { machineName } from "#renderer/services/platform/hooks/useMachineName.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { remoteConnectionWords } from "#renderer/store/window/main-process-state.js";
import { DeviceCard, MachineCard } from "./Cards.js";
import { DeviceLink } from "./DeviceLink.js";
import { SharedPorts } from "./SharedPorts.js";

/** The service follows changes only while enabled. Off gives one dated read per request. */
export function Devices(props: DevicesPageProps): ReactNode {
  if (props.standalone && !("daemon" in props.source))
    return <AccountList page={props} account={props.source} />;
  return <Connected {...props} />;
}

function AccountList({
  page,
  account,
}: {
  readonly page: DevicesPageProps;
  readonly account: WebAccount;
}): ReactNode {
  const reading = useSyncExternalStore(account.subscribe, account.reading);
  if (reading.type === "unread")
    return (
      <InlineRefusal
        code="devices-unread"
        detail="Couldn't load devices"
        isQuiet
        onTryAgain={account.retry}
      />
    );
  return <List {...page} reading={reading} refresh={account.retry} />;
}

function Connected(props: DevicesPageProps): ReactNode {
  const clock = props.clock;
  const { reply, retry } = useDeviceList(props.remoteControl);
  const bridge = usePlatformBridge();
  const reading =
    bridge.web && props.browserConnection === "displaced"
      ? bridge.web.account.reading(true)
      : reply?.status === "served"
        ? reply.value
        : undefined;
  return (
    <>
      {(reading?.displaced || props.browserConnection === "anotherTab") && (
        <Reconnect
          anotherTab={props.browserConnection === "anotherTab"}
          asOf={reading?.displaced && reading.type === "held" ? reading.asOf : undefined}
        />
      )}
      {props.remoteControl &&
        "daemon" in props.source &&
        (!reading ||
          reading.type === "unread" ||
          !reading.list.machines.some(({ machineId }) => machineId === props.here)) && (
          <article className="meridian-settings-page__block">
            <strong>This computer</strong>
            {props.localControls}
          </article>
        )}
      {!reply ? (
        <LoadingNotice clock={clock} title="Loading…" />
      ) : reading === undefined || reading.type === "unread" ? (
        <InlineRefusal
          code={reply.status === "refused" ? reply.refusal.code : "devices-unread"}
          detail="Couldn't load devices"
          isQuiet
          onTryAgain={
            reply.status === "refused" && reply.retryStanding === "retrying" ? undefined : retry
          }
        />
      ) : (
        <List
          {...props}
          portOwner={bridge.remote?.machineId ?? props.here}
          reading={reading}
          refresh={retry}
        />
      )}
    </>
  );
}

function Reconnect({
  asOf,
  anotherTab,
}: {
  readonly asOf: string | undefined;
  readonly anotherTab: boolean;
}): ReactNode {
  const bridge = usePlatformBridge();
  const edit = useRowEdit();
  const locale = useClockLocale();
  const web = bridge.web;
  const at = asOf ? formatClockTime(asOf, locale, "minute") : undefined;
  const words = web
    ? remoteConnectionWords(
        anotherTab ? "anotherTab" : "displaced",
        machineName(web, web.machine.machineId),
      )
    : "This computer is connected somewhere else too, so other devices cannot reach it.";
  return (
    <div className="meridian-settings-page__actions">
      <AnnouncedLine
        element="span"
        words={web && at ? `${words} Last updated ${at}.` : words}
        politeness="polite"
      >
        {words}
        {web && at && asOf && (
          <>
            {" "}
            Last updated <WireFigure value={at} hoverLabel={formatZonedDateTime(asOf, locale)} />.
          </>
        )}
      </AnnouncedLine>
      <button
        className="meridian-action-button"
        type="button"
        disabled={edit.pending}
        onClick={() =>
          web
            ? void web.machine.reconnect()
            : edit.submit(() => callDaemon(bridge.desktop?.local ?? bridge, "relay.reconnect", {}))
        }
      >
        Connect here
      </button>
      {edit.refusal && (
        <InlineRefusal
          code={edit.refusal.code}
          detail={refusedActWords("connect here", edit.refusal)}
          isQuiet
        />
      )}
    </div>
  );
}

function List({
  reading,
  refresh,
  portOwner,
  ...page
}: DevicesPageProps & {
  readonly portOwner?: string | undefined;
  readonly reading: Exclude<DeviceListReading, { type: "unread" }>;
  readonly refresh: () => void;
}): ReactNode {
  const { clock, locale } = page;
  const { machines, devices, statementHead } = reading.list;
  const selected = machines.find((entry) => entry.machineId === portOwner);
  const now = useRelativeTimesNow(
    clock,
    [...machines, ...devices].flatMap(({ lastSeenAt }) =>
      lastSeenAt === null ? [] : [lastSeenAt],
    ),
  );
  const at = reading.type === "held" ? formatClockTime(reading.asOf, locale, "minute") : "";
  const historical =
    reading.type === "held" ? (
      <WireFigure value={at} hoverLabel={formatZonedDateTime(reading.asOf, locale)} />
    ) : undefined;
  const changed = (): void => {
    if (reading.type === "held" && page.browserConnection !== "displaced") refresh();
  };
  const common = { page, statementHead, now, historical, changed };
  const revoked = new Map(
    devices
      .filter((device) => device.revokedAt !== null)
      .map((device) => [device.deviceId, device.name]),
  );
  const names = new Map(machines.map((machine) => [machine.machineId, machine.name]));
  const replacements = new Map(
    reading.keyReplacements.map((event) => [event.machineId, event.statement]),
  );
  return (
    <>
      {reading.type === "held" && !reading.displaced && reading.reason === "unreachable" && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words={`The relay cannot be reached. Last updated ${at}.`}
          politeness="polite"
        >
          The relay cannot be reached. Last updated {historical}.
        </AnnouncedLine>
      )}
      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">Computers</h3>
        <p className="meridian-settings-page__aside">Computers that run sessions.</p>
        {machines.map((machine) => (
          <MachineCard
            key={machine.machineId}
            {...common}
            machine={machine}
            replacement={replacements.get(machine.machineId)}
          />
        ))}
      </section>
      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">Devices</h3>
        <p className="meridian-settings-page__aside">
          Phones and browsers you've linked to reach sessions remotely.
        </p>
        <DeviceLink
          clock={clock}
          source={page.source}
          Address={page.Address}
          anchor={page.anchor}
          link={page.link}
          changed={changed}
        />
        {devices
          .filter((device) => device.revokedAt === null)
          .map((device) => (
            <DeviceCard
              key={device.deviceId}
              {...common}
              device={device}
              revoked={revoked}
              names={names}
            />
          ))}
        {revoked.size > 0 && (
          <>
            <h4 className="meridian-settings-page__section-head">Revoked</h4>
            {devices
              .filter((device) => device.revokedAt !== null)
              .map((device) => (
                <DeviceCard
                  key={device.deviceId}
                  {...common}
                  device={device}
                  revoked={revoked}
                  names={names}
                />
              ))}
          </>
        )}
      </section>
      {page.renderPasskeys(statementHead, changed)}
      {selected && (
        <SharedPorts
          key={selected.machineId}
          machine={selected.name}
          ports={page.ports}
          anchor={page.anchor}
        />
      )}
    </>
  );
}
