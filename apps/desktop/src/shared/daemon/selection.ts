import type { MachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";

/** Only the grant and statement head that opened the port can receive its callbacks. */
export function selectionKey({
  account,
  machineId,
  statementHead,
}: MachineConnectionSubscribeRequest): string {
  return JSON.stringify([
    account.expectedRelayOrigin,
    account.expectedUserId,
    machineId,
    statementHead,
  ]);
}
