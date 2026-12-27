// The browser's local identity is independent of the computer selected to run a session.
import type { ChannelLinks } from "@ai-sidekicks/channel";
import type { SiteOrigin } from "@ai-sidekicks/contracts/browser";
import type {
  DeviceListReading,
  DeviceListSnapshot,
  DevicePushAddressUpdateRequest,
} from "@ai-sidekicks/contracts/device";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { DevicePushKeyReadResponse } from "@ai-sidekicks/contracts/push";
import type { RelayNegotiationResponse } from "@ai-sidekicks/contracts/relay/negotiation";
import type {
  DeviceId,
  TrustStatement,
  TrustStatementHash,
} from "@ai-sidekicks/contracts/trust-statement";

import type { BrowserSettings } from "./account/settings.js";

export interface WebAccount {
  readonly settings: BrowserSettings;
  retry(): void;
  readonly issuer: SiteOrigin;
  readonly justLinked: boolean;
  statementsAfter(head: TrustStatementHash | null): readonly TrustStatement[] | undefined;
  refreshStatements(head: TrustStatementHash, signal: AbortSignal): Promise<boolean>;
  readonly deviceId: DeviceId;
  readonly key: CryptoKey;
  /** Only ending the sign-in or losing authorization clears local notification keys. */
  readonly signal: AbortSignal;
  links(machineId: MachineId): ChannelLinks | undefined;
  current(links: ChannelLinks): boolean;
  negotiate(machineId: MachineId, signal: AbortSignal): Promise<RelayNegotiationResponse>;
  subscribe(listener: () => void): () => void;
  snapshot(): DeviceListSnapshot;
  reading(displaced?: boolean): DeviceListReading;
  statementHead(): TrustStatementHash | null;
  feed(): "online" | "offline" | "unverified";
  pushKey(): Promise<DevicePushKeyReadResponse>;
  pushAddress(request: DevicePushAddressUpdateRequest): Promise<void>;
}
