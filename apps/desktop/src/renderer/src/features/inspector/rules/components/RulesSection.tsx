import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { RememberedRule, RememberedRuleId } from "@ai-sidekicks/contracts/approval";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectWaitingChanges } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { RememberedRules } from "./RememberedRules.js";
import type { RevokeRuleCommandInput } from "../contributions/commands.js";

/** Hide a revoked rule at the press and put it back if the background service refuses. */
export function RulesSection({
  session,
  rules,
  frameStore,
  refresh,
}: {
  readonly session: SessionStore;
  readonly rules: readonly RememberedRule[];
  readonly frameStore: WindowStore;
  readonly refresh: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const waiting = useSessionStore(session, selectWaitingChanges);
  const mounted = useRef<SessionStore | undefined>(undefined);
  useLayoutEffect(() => {
    mounted.current = session;
    return () => {
      mounted.current = undefined;
    };
  }, [session]);
  const listed = useLatestRef(rules);
  const [failures, setFailures] = useState<ReadonlyMap<RememberedRuleId, Refusal>>(() => new Map());
  const [hidden, setHidden] = useState<ReadonlySet<RememberedRuleId>>(() => new Set());
  const visible = useMemo(() => rules.filter((rule) => !hidden.has(rule.ruleId)), [rules, hidden]);
  useEffect(() => {
    const ids = new Set(rules.map((rule) => rule.ruleId));
    setFailures((previous) => {
      const kept = new Map([...previous].filter(([id]) => ids.has(id)));
      return kept.size === previous.size ? previous : kept;
    });
    // A successful press stays hidden until a fresh listing no longer carries the rule.
    setHidden((previous) => {
      if (!previous.size) return previous;
      const kept = new Set([...previous].filter((id) => ids.has(id)));
      return kept.size === previous.size ? previous : kept;
    });
  }, [rules]);
  const revoke: RevokeRuleCommandInput["onRevoke"] = (ruleId, source) => {
    if (mounted.current !== session || !listed.current.some((rule) => rule.ruleId === ruleId))
      return;
    const actions = frameStore.toasts.pendingActs(session.sessionId);
    const claim = actions.claim(frameStore, `revoke:${ruleId}`);
    if (!claim) return;
    setHidden((previous) => new Set(previous).add(ruleId));
    setFailures((previous) => {
      if (!previous.has(ruleId)) return previous;
      const next = new Map(previous);
      next.delete(ruleId);
      return next;
    });
    void callDaemon(bridge, "approval.rule.revoke", { ruleId }).then((reply) => {
      if (!claim.isCurrent) return;
      const here = mounted.current === session;
      claim.release();
      // A rule removed elsewhere already has the requested state.
      const failure =
        reply.status === "refused" &&
        reply.refusal.code !== "approval.rule.alreadyRevoked" &&
        reply.refusal.code !== "approval.rule.notFound"
          ? reply.refusal
          : undefined;
      const local =
        here && source === "row" && listed.current.some((rule) => rule.ruleId === ruleId);
      if (failure && here) {
        setHidden((previous) => {
          const next = new Set(previous);
          next.delete(ruleId);
          return next;
        });
        if (local) {
          const detail = refusedActWords("revoke rule", failure);
          setFailures((previous) => new Map(previous).set(ruleId, { ...failure, detail }));
        }
      }
      frameStore.reportAct(
        "revoke rule",
        source === "palette" ? failure : undefined,
        session.sessionId,
        ruleId,
      );
      if (here) refresh();
    });
  };
  return (
    <RememberedRules rules={visible} waiting={waiting} failures={failures} onRevoke={revoke} />
  );
}
