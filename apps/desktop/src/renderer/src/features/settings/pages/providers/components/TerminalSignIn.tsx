import "./TerminalSignIn.css";

import type { ReactNode } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { failedRead } from "#renderer/store/providers/lead.js";
import { useTerminalSignIn } from "../hooks/useTerminalSignIn.js";

/** Discovery can offer a new sign-in. Only the provider's eventual reply identifies the payer. */
export function TerminalSignIn({
  provider,
  accounts,
}: {
  readonly provider: ProviderId;
  readonly accounts: readonly ListedProviderAccount[];
}): ReactNode {
  const discovery = useTerminalSignIn(provider, accounts);
  const failure = failedRead(discovery, "Couldn't check terminal sign-in");
  if (failure) return <InlineRefusal {...failure} />;
  const result = discovery.state.kind === "loaded" ? discovery.state.value : undefined;
  const matched =
    result?.status === "matched"
      ? accounts.find((account) => account.accountId === result.providerAccountId)
      : undefined;
  const words =
    result?.status === "candidate"
      ? ["Terminal", result.email, result.orgName, "Choose an account in the browser"]
          .filter(Boolean)
          .join(" · ")
      : matched
        ? `Terminal · Saved as ${matched.label}`
        : result?.status === "ambiguous"
          ? "Terminal sign-in · No unique match"
          : undefined;
  return (
    <StandingContent isOpening={result === undefined}>
      {words && (
        <AnnouncedLine
          element="span"
          className="meridian-settings-page__aside meridian-settings-terminal-sign-in"
          politeness="polite"
          words={words}
        />
      )}
    </StandingContent>
  );
}
