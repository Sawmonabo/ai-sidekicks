import { callDevice } from "#renderer/services/daemon/devices.js";
import { useEffect, useRef, useState } from "react";
import type { LinkComparison, StartedLink } from "@ai-sidekicks/contracts/device";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DevicesPageProps } from "#renderer/registries/devices.js";
import { useTimeLeftOn } from "#renderer/services/platform/hooks/useTimeLeft.js";

/** One deliberate start. Only the bounded proposal read repeats, never a decision. */
export function useDeviceLink(
  { source, clock }: Pick<DevicesPageProps, "source" | "clock">,
  changed: () => void,
): {
  readonly state: Link;
  readonly remaining: number | undefined;
  readonly start: () => Promise<void>;
  readonly stop: () => void;
  readonly confirm: () => Promise<void>;
} {
  const current = useRef<AbortController | undefined>(undefined);
  const [state, setState] = useState<Link>({ kind: "idle" });
  const remaining = useTimeLeftOn(clock, state.kind === "active" ? state.expiresAt : undefined);
  useEffect(
    () => () => {
      current.current?.abort();
      current.current = undefined;
    },
    [source],
  );
  useEffect(() => {
    if (remaining === 0 && state.kind === "active") {
      current.current?.abort();
      current.current = undefined;
      setState({ kind: "idle" });
    }
  }, [state, remaining]);

  async function start(): Promise<void> {
    if (current.current || state.kind !== "idle") return;
    const turn = new AbortController();
    current.current = turn;
    setState({ kind: "starting" });
    const opened = await callDevice(source, {
      procedure: "device.link.start",
      input: {},
    });
    if (opened.status === "refused") {
      if (!turn.signal.aborted) {
        current.current = undefined;
        setState({ kind: "idle", refusal: opened.refusal });
      }
      return;
    }
    const { pairingId, expiresAt, url } = opened.value;
    // If the view left during start, abandon only the pairing that start actually created.
    const cancel = (): void => {
      void callDevice(source, {
        procedure: "device.link.cancel",
        input: { pairingId },
      });
    };
    if (turn.signal.aborted) {
      cancel();
      return;
    }
    turn.signal.addEventListener("abort", cancel, { once: true });
    setState({ kind: "active", pairingId, expiresAt, step: { type: "scan", url } });
    while (!turn.signal.aborted) {
      const read = await callDevice(source, {
        procedure: "device.link.read",
        input: { pairingId },
      });
      if (turn.signal.aborted) return;
      if (read.status === "refused") {
        turn.abort();
        current.current = undefined;
        setState({ kind: "idle", refusal: read.refusal });
        return;
      }
      if (read.value.type === "ready") {
        setState({ kind: "active", pairingId, expiresAt, step: read.value });
        return;
      }
    }
  }

  function stop(): void {
    if (!current.current || state.kind === "confirming") return;
    current.current.abort();
    current.current = undefined;
    setState({ kind: "idle", declined: state.kind === "active" && state.step.type === "ready" });
  }

  async function confirm(): Promise<void> {
    if (
      state.kind !== "active" ||
      state.step.type !== "ready" ||
      remaining === 0 ||
      !current.current
    )
      return;
    // Once handed to the service, a confirmation outlives this screen. Never cancel or replay it.
    current.current = undefined;
    setState({ kind: "confirming" });
    const reply = await callDevice(source, {
      procedure: "device.link.confirm",
      input: { pairingId: state.pairingId, digits: state.step.digits },
    });
    changed();
    setState(
      reply.status === "served" ? { kind: "idle" } : { kind: "idle", refusal: reply.refusal },
    );
  }
  return { state, remaining, start, stop, confirm };
}

type Link =
  | { readonly kind: "idle"; readonly declined?: boolean; readonly refusal?: ExtendedRefusal }
  | { readonly kind: "starting" | "confirming" }
  | (Pick<StartedLink, "pairingId" | "expiresAt"> & {
      readonly kind: "active";
      readonly step:
        | { readonly type: "scan"; readonly url: StartedLink["url"] }
        | Extract<LinkComparison, { type: "ready" }>;
    });
