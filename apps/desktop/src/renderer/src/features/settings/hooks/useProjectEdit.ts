import { useRef, useState } from "react";

import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** A row serializes its own edits. The project feed supplies the resulting values. */
export function useProjectEdit(): {
  readonly pending: boolean;
  readonly refusal: ExtendedRefusal | undefined;
  readonly clear: () => void;
  readonly submit: <T>(send: () => Promise<DaemonReply<T>>, accepted?: (value: T) => void) => void;
} {
  const sending = useRef(false);
  const [pending, setPending] = useState(false);
  const [refusal, setRefusal] = useState<ExtendedRefusal>();
  return {
    pending,
    refusal,
    clear: () => setRefusal(undefined),
    submit: (send, accepted) => {
      if (sending.current) return;
      sending.current = true;
      setPending(true);
      setRefusal(undefined);
      void send().then((reply) => {
        sending.current = false;
        setPending(false);
        if (reply.status === "refused") setRefusal(reply.refusal);
        else accepted?.(reply.value);
      });
    },
  };
}
