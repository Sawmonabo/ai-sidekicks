import { createContext } from "react";
import { answerLost, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** A press only identifies this window when its device agrees with the committed answer. */
export class AnswerPress {
  readonly #frame: WindowStore;
  #deviceId: string | undefined;
  #approvalId: string | undefined;

  constructor(frame: WindowStore) {
    this.#frame = frame;
  }

  public matches(deviceId: string, approvalId?: string): boolean {
    return (
      this.#deviceId === deviceId &&
      (this.#approvalId === undefined || this.#approvalId === approvalId)
    );
  }

  public track<T>(reply: Promise<DaemonReply<T>>, approvalId?: string): Promise<DaemonReply<T>> {
    this.#deviceId = this.#frame.getState().mainProcessState.deviceId;
    this.#approvalId = approvalId;
    return reply.then((result) => {
      // A lost reply can still be followed by this device's committed answer on reconnect.
      if (result.status === "refused" && approvalId === undefined && !answerLost(result))
        this.#deviceId = undefined;
      return result;
    });
  }
}

/** The workflow page uses its own frame. Composer callers supply their tracked card directly. */
export const AnswerFrame = createContext<WindowStore | undefined>(undefined);
export const AnsweringCard = createContext<(() => AnswerPress | undefined) | undefined>(undefined);
