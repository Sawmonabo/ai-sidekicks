import { createContext, type Context } from "react";
import type { PlatformBridge } from "../../platform/bridge.js";
import { PushDrivenRead, type PushDrivenReadOptions } from "#renderer/store/reads/push-driven.js";

/** Every answer, including a shortcut or a deferred submit, checks the displayed reading. */
export interface CardAccess {
  readonly notice: string | undefined;
  /** Desktop can follow this older computer, but only the computer can answer its approvals. */
  readonly approvalWait?: string;
  readonly current: () => boolean;
}

/** Embedded workflow controls belong to the question or approval that opened them. */
export const AnswerAccess: Context<CardAccess | undefined> = createContext<CardAccess | undefined>(
  undefined,
);

/** The read and the connection on which it began. */
export interface CardBatch<T> {
  readonly connection: symbol;
  readonly result: T;
}

/** Capture before dispatch, including the first page of an approval list. A late result from
 * the lost connection can still explain the question but cannot enable an answer. */
export function cardRead<T>(
  bridge: PlatformBridge,
  options: PushDrivenReadOptions<T>,
): PushDrivenRead<CardBatch<T>> {
  const { read, isPartlyFailed, ...rest } = options;
  return new PushDrivenRead<CardBatch<T>>({
    ...rest,
    ...(isPartlyFailed && {
      isPartlyFailed: (batch: CardBatch<T>) => isPartlyFailed(batch.result),
    }),
    read: async (signal, reasons) => ({
      connection: bridge.transportReconnect.connection,
      result: await read(signal, reasons),
    }),
  });
}
