import type { ComponentType, HTMLAttributes, ReactNode } from "react";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import type { RemoteState } from "#shared/daemon/status-topic.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { DeviceSource } from "#renderer/services/daemon/devices.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** Settings supplies its usual row controls to the Devices page contributed by Remote Control. */
export interface DevicesPageProps {
  readonly source: DeviceSource;
  readonly clock: Clock;
  readonly locale: string;
  readonly standalone?: boolean;
  readonly browserConnection?: RemoteState | undefined;
  readonly here: string | undefined;
  readonly remoteControl: boolean | undefined;
  readonly localControls: ReactNode;
  readonly renderLinkedAwake: (machine: MachineEntry) => ReactNode;
  readonly renderRemoteOff: (id: string, pending: boolean, turnOff: () => void) => ReactNode;
  readonly renderPasskeys: (head: string | null, changed: () => void) => ReactNode;
  readonly anchor: (id: string) => HTMLAttributes<HTMLElement>;
  readonly link: { readonly id: string; readonly label: string };
  readonly ports: { readonly id: string; readonly label: string };
  readonly Rename: ComponentType<{
    readonly name: string;
    readonly label: string;
    readonly rename: (name: string) => Promise<DaemonReply<unknown>>;
    readonly canSubmit: (draft: string) => boolean;
  }>;
  readonly Address: ComponentType<{
    readonly clock: Clock;
    readonly address: string;
    readonly label: string;
    readonly copyLabel: string;
  }>;
}
