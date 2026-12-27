import { DEVICE_METHOD_DESCRIPTORS, type DeviceMethodTypes } from "@ai-sidekicks/contracts/device";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import {
  PRESENCE_METHOD_DESCRIPTORS,
  type PresenceHeartbeatSendRequest,
} from "@ai-sidekicks/contracts/presence";
import {
  PREVIEW_PORT_METHOD_DESCRIPTORS,
  PREVIEW_PORT_TICKET_BYTES,
  PREVIEW_PORT_TICKET_PATH,
  validatePreviewPortTicketIssueResponse,
  type PreviewPortTicketIssueRequest,
} from "@ai-sidekicks/contracts/preview/port";
import type { TerminalOutputSubscribeRequest } from "@ai-sidekicks/contracts/terminal";
import type { DaemonSubscriptionEnd } from "#shared/daemon/forwarding.js";
import {
  DAEMON_METHOD_BINDINGS,
  WINDOW_METHOD_DESCRIPTORS,
  canAbandonDaemonCall,
  type WindowMethodDescriptor,
} from "#shared/daemon/method-bindings.js";
import {
  DAEMON_STATUS_TOPIC,
  NOT_ANSWERING_MESSAGE,
  type MainProcessState,
} from "#shared/daemon/status-topic.js";
import { TERMINAL_OUTPUT_STREAM } from "#shared/daemon/streams.js";
import type { DaemonWire, PreloadApi } from "#shared/preload-api.js";
import { localServerPort } from "#renderer/lib/text/printed-address.js";
import { remoteEditors, remoteSettings } from "../platform/remote.js";
import { TransportReconnectSignal } from "../transport/reconnect.js";
import type { WebAccount } from "./account.js";
import { MachineLink } from "./channel/link.js";
import { ShellInputs } from "./channel/shell.js";

/** The selected computer supplies the ordinary daemon wire. Local preferences,
 * account authority and the service supervisor stay outside that wire. */
export class WebMachine {
  public readonly machineId: MachineId;
  public readonly transportReconnect: TransportReconnectSignal = new TransportReconnectSignal();
  public readonly daemon: Pick<
    DaemonWire,
    "call" | "subscribe" | "openShellInput" | "requestStart"
  >;
  public readonly machineSettings: PreloadApi["machineSettings"];
  readonly #link: MachineLink;
  readonly #shells = new ShellInputs();
  /** Connect here is the only action allowed to displace another owner. */
  public readonly reconnect = (): Promise<void> => {
    this.#link.reconnect(true);
    return Promise.resolve();
  };

  public constructor(account: WebAccount, machineId: MachineId) {
    this.machineId = machineId;
    this.#link = new MachineLink(account, machineId);
    this.daemon = {
      call: (method, params, signal) =>
        this.#link.call(
          DAEMON_METHOD_BINDINGS[method],
          params,
          canAbandonDaemonCall(method) ? signal : undefined,
        ),
      subscribe: (event, params, handler, onEnded, onOpened) => {
        if (event === DAEMON_STATUS_TOPIC)
          return this.#link.watch((state) =>
            (handler as (state: MainProcessState, attachments: readonly Uint8Array[]) => void)(
              state,
              [],
            ),
          );
        return this.#subscribe(
          WINDOW_METHOD_DESCRIPTORS[event]!,
          params,
          handler as Delivery,
          onEnded,
          onOpened,
        );
      },
      openShellInput: (id, handler) => this.#shells.open(id, handler),
      requestStart: () => {
        this.#link.reconnect(false);
        return Promise.resolve();
      },
    };
    this.machineSettings = remoteSettings(
      this.#link.call.bind(this.#link),
      (descriptor, deliver, onEnded) => this.#subscribe(descriptor, {}, deliver, onEnded),
    );
  }

  public get portZone(): string | undefined {
    return this.#link.delegation?.zone;
  }

  /** Only open the checked ticket on this device's live, delegated port host. */
  public async issuePortTicket(
    port: PreviewPortTicketIssueRequest["port"],
    signal: AbortSignal,
    destination?: URL,
  ): Promise<string> {
    const current = this.#link.current;
    const delegation = this.#link.delegation;
    const unavailable = new Error("The web address for this port isn’t available.");
    if (
      !current ||
      !delegation ||
      !Number.isInteger(port) ||
      (destination && localServerPort(destination) !== port)
    )
      throw unavailable;
    signal.throwIfAborted();
    const request: PreviewPortTicketIssueRequest = {
      port,
      ...(destination ? { path: destination.href.slice(destination.origin.length) } : {}),
    };
    const { value } = await current.call<unknown>(
      PREVIEW_PORT_METHOD_DESCRIPTORS["preview.portTicket.issue"],
      request,
      signal,
    );
    signal.throwIfAborted();
    if (
      current !== this.#link.current ||
      this.#link.delegation !== delegation ||
      !validatePreviewPortTicketIssueResponse(value)
    )
      throw unavailable;
    const prefix = `https://${port}.${delegation.zone}${PREVIEW_PORT_TICKET_PATH}`;
    const ticket = value.address.slice(prefix.length);
    if (
      !value.address.startsWith(prefix) ||
      ticket.length !== PREVIEW_PORT_TICKET_BYTES * 2 ||
      !/^[a-f0-9]+$/u.test(ticket)
    )
      throw unavailable;
    return value.address;
  }

  public listEditors(): ReturnType<typeof remoteEditors> {
    return remoteEditors(this.#link.call.bind(this.#link));
  }

  public async sendPresence(params: PresenceHeartbeatSendRequest): Promise<void> {
    await this.#link.call(PRESENCE_METHOD_DESCRIPTORS["presence.heartbeat.send"], params);
  }

  public async updateNotificationSettings(
    params: NotificationUpdate["params"],
  ): Promise<NotificationUpdate["result"]> {
    return (
      await this.#link.call<NotificationUpdate["result"]>(
        DEVICE_METHOD_DESCRIPTORS["device.notificationSettings.update"],
        params,
      )
    ).value;
  }

  public close(): void {
    this.#link.close();
  }

  #subscribe(
    descriptor: WindowMethodDescriptor,
    params: unknown,
    deliver: Delivery,
    onEnded?: (end: DaemonSubscriptionEnd) => void,
    onOpened?: (id: SubscriptionId) => void,
  ): () => void {
    const current = this.#link.current;
    if (!current) {
      // While booting, the first connected reading is not a reconnect. Keep
      // a subscription until this first attempt answers or fails.
      if (this.#link.connecting) {
        let waiting = true;
        let release = this.#link.watch((state) => {
          if (!waiting || state.connection.kind === "connecting") return;
          waiting = false;
          release();
          release = this.#subscribe(descriptor, params, deliver, onEnded, onOpened);
        });
        return () => {
          waiting = false;
          release();
        };
      }
      let closed = false;
      queueMicrotask(() => {
        if (!closed) onEnded?.({ reason: "failed", message: NOT_ANSWERING_MESSAGE });
      });
      return () => {
        closed = true;
      };
    }
    let unbind: (() => void) | undefined;
    const cancel = current.subscribe(descriptor, params, {
      opened: (id) => {
        if (descriptor.method === TERMINAL_OUTPUT_STREAM)
          unbind = this.#shells.bind(current, id, params as TerminalOutputSubscribeRequest);
        onOpened?.(id);
      },
      deliver,
      end: (reason) => {
        unbind?.();
        onEnded?.(reason);
      },
    });
    return () => {
      unbind?.();
      cancel();
    };
  }
}

type NotificationUpdate = DeviceMethodTypes["device.notificationSettings.update"];
type Delivery = (value: unknown, attachments: readonly Uint8Array[]) => void;
