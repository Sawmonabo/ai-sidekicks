import type {
  ProviderWorkspaceEmailKind,
  ProviderWorkspaceEmailRequest,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { RunFailureCause } from "@ai-sidekicks/contracts/run/failure-cause";
import type { ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useWorkspaceNudge } from "#renderer/services/provider-accounts/hooks/useWorkspaceNudge.js";

/** A failed turn names the original workspace payer. Only members can notify an owner. */
export function WorkspaceLimitActions({
  cause,
}: {
  readonly cause: Extract<
    RunFailureCause,
    { cause: "planAllowanceExhausted" | "workspaceCreditsDepleted" }
  >;
}): ReactNode {
  if (cause.workspaceRole !== "member") return null;
  const kind = cause.cause === "workspaceCreditsDepleted" ? "notifyOwner" : "requestIncrease";
  return (
    <>
      {" · "}
      <WorkspaceEmail
        account={{
          accountId: cause.providerAccountId,
          credentialGeneration: cause.credentialGeneration,
        }}
        kind={kind}
        label={EMAIL[kind].label}
      />
    </>
  );
}

/** The provider can also offer this action under its own label in a usage notice. */
export function WorkspaceEmail({
  account,
  kind,
  label,
}: ProviderWorkspaceEmailRequest & { readonly label: string }): ReactNode {
  const { state, send } = useWorkspaceNudge({ account, kind });
  const words = EMAIL[kind];
  return (
    <span>
      {state === "sent" || state === "cooldownActive" ? (
        <AnnouncedLine element="span" words={words[state]} politeness="polite" />
      ) : (
        <>
          {state === "failed" && (
            <>
              <AnnouncedLine element="span" words={words.failed} politeness="assertive" />{" "}
            </>
          )}
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={state === "sending"}
            onClick={() => void send()}
          >
            {label}
          </button>
        </>
      )}
    </span>
  );
}

const EMAIL = {
  notifyOwner: {
    label: "Notify owner",
    sent: "Workspace owner notified.",
    cooldownActive: "Workspace owner was already notified recently.",
    failed: "Could not notify your workspace owner.",
  },
  requestIncrease: {
    label: "Request increase",
    sent: "Limit increase requested.",
    cooldownActive: "A limit increase was already requested recently.",
    failed: "Could not request a limit increase.",
  },
} satisfies Record<
  ProviderWorkspaceEmailKind,
  Record<"label" | "sent" | "cooldownActive" | "failed", string>
>;
