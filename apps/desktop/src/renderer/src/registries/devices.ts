import type { ComponentType, HTMLAttributes, ReactNode } from "react";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** Settings supplies its usual row controls to the Devices page contributed by Remote Control. */
export interface DevicesPageProps {
  readonly here: string | undefined;
  readonly remoteControl: boolean | undefined;
  readonly localControls: ReactNode;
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
    readonly address: string;
    readonly label: string;
    readonly copyLabel: string;
  }>;
}
