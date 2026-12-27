import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { Fragment, type ReactNode } from "react";
import type { ProviderUsageAccount } from "@ai-sidekicks/contracts/provider/account/methods";
import type { UsageLimitAction } from "@ai-sidekicks/contracts/session/controls/events";
import { UsageResets } from "#renderer/components/UsageResets/UsageResets.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useUsageResets } from "#renderer/services/provider-accounts/hooks/useUsageResets.js";
import { WorkspaceEmail } from "../../components/WorkspaceLimitActions.js";
import type { SystemMessageContent } from "../content.js";
import { LimitButton } from "./LimitAction.js";

/** The current notice owns its original payer and labels even when another account is selected. */
export function UsageActions({
  event,
}: {
  readonly event: NonNullable<SystemMessageContent["usage"]>;
}): ReactNode {
  const bridge = usePlatformBridge();
  const locked = useConversationLock() !== undefined;
  const { account, card, occurrence } = event.notice;
  if (!card || (!card.canContinue && card.actions.length === 0)) return null;
  return (
    <div className="meridian-system-message__detail">
      {card.actions.map((action, index) => (
        <Fragment key={`${action.label}-${action.target.action}-${index}`}>
          {index > 0 && " · "}
          <UsageAction account={account} action={action} />
        </Fragment>
      ))}
      {card.canContinue && (
        <LimitButton
          first={card.actions.length === 0}
          label="Continue with Luna Reserve"
          disabled={locked}
          act={async () => {
            const reply = await callDaemon(bridge, "session.usage.respond", {
              sessionId: event.sessionId,
              answer: { action: "continue", account, occurrence },
            });
            return reply.status === "refused"
              ? refusedActWords("continue with Luna Reserve", reply.refusal)
              : undefined;
          }}
        />
      )}
    </div>
  );
}

function UsageAction({
  account,
  action: { target, label },
}: {
  readonly account: ProviderUsageAccount;
  readonly action: UsageLimitAction;
}): ReactNode {
  const bridge = usePlatformBridge();
  switch (target.action) {
    case "open":
      return (
        <LimitButton
          first
          label={label}
          act={async () => {
            try {
              await bridge.native.openExternal(target.address);
              return undefined;
            } catch {
              return "Couldn't open the page";
            }
          }}
        />
      );
    case "notify":
      return <WorkspaceEmail account={account} kind={target.kind} label={label} />;
    case "reset":
      return <Reset account={account} label={label} />;
  }
}

function Reset({
  account,
  label,
}: {
  readonly account: ProviderUsageAccount;
  readonly label: string;
}): ReactNode {
  const resets = useUsageResets(account);
  return (
    <UsageResets {...resets} label={label} className="meridian-clickable-word" disabled={false} />
  );
}
