import { useEffect, useMemo, useRef, useState } from "react";
import type { RememberedRule, RememberedRuleId } from "@ai-sidekicks/contracts/approval";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectWaitingChanges } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { RememberedRules } from "./RememberedRules.js";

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
  const pending = useRef(new Set<RememberedRuleId>());
  const [hidden, setHidden] = useState<ReadonlySet<RememberedRuleId>>(() => new Set());
  const visible = useMemo(() => rules.filter((rule) => !hidden.has(rule.ruleId)), [rules, hidden]);
  useEffect(() => {
    // A successful press stays hidden until a fresh listing no longer carries the rule.
    setHidden((previous) => {
      if (!previous.size) return previous;
      const kept = new Set(
        rules.filter((rule) => previous.has(rule.ruleId)).map((rule) => rule.ruleId),
      );
      return kept.size === previous.size ? previous : kept;
    });
  }, [rules]);
  function revoke(ruleId: RememberedRuleId): void {
    if (pending.current.has(ruleId)) return;
    pending.current.add(ruleId);
    setHidden((previous) => new Set(previous).add(ruleId));
    void callDaemon(bridge, "approval.rule.revoke", { ruleId }).then((reply) => {
      pending.current.delete(ruleId);
      if (reply.status === "refused") {
        setHidden((previous) => {
          const next = new Set(previous);
          next.delete(ruleId);
          return next;
        });
        frameStore.showToast({
          title: refusedActWords("revoke rule", reply.refusal),
          ink: "refused",
          leaving: { kind: "fade" },
        });
      }
      refresh();
    });
  }
  return <RememberedRules rules={visible} waiting={waiting} onRevoke={revoke} />;
}
