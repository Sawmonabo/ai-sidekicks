import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { accountControls, memoryControl, showsSignOut } from "../../targets.js";
import {
  PROVIDER_ACCOUNT_CREDENTIAL_DESTROY_REFUSED_CODE,
  PROVIDER_ACCOUNT_MEMORY_ALREADY_IMPORTED_CODE,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type { ProviderAccountMemoryImportOutcome } from "@ai-sidekicks/contracts/provider/account/record";
import { useState, type ReactNode } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Rename } from "#renderer/features/settings/components/Rename.js";
import { useRowEdit } from "#renderer/features/settings/hooks/useRowEdit.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatCount, formatDate } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";
import { hasPastedCredential } from "../../account-readout.js";
import { nameRefusalLine, readRegistrationFields } from "../../sign-in/flow.js";

/** Each action names its own account and leaves the provider's default alone. */
export function AccountActions({
  account,
  accounts,
  onChanged,
}: {
  readonly account: ListedProviderAccount;
  readonly accounts: readonly ListedProviderAccount[];
  readonly onChanged: () => void;
}): ReactNode {
  const bridge = usePlatformBridge();
  const { accountId, provider } = account;
  const providerName = useProviderName(provider);
  const signOut = useRowEdit();
  const memory = useRowEdit();
  const [imported, setImported] = useState<ProviderAccountMemoryImportOutcome>();
  const outcome = account.memoryImport ?? imported;
  const controls = accountControls(accountId);
  const memories = memoryControl(accountId, providerName);
  const pasted = hasPastedCredential(account);
  const alreadyImported = memory.refusal?.code === PROVIDER_ACCOUNT_MEMORY_ALREADY_IMPORTED_CODE;
  const busy = signOut.pending || memory.pending;

  function importMemories(): void {
    memory.submit(async () => {
      const reply = await callDaemon(bridge, "provider.account.memory.import", { accountId });
      // Another window can finish the one import before this one.
      if (
        reply.status === "served" ||
        reply.refusal.code === PROVIDER_ACCOUNT_MEMORY_ALREADY_IMPORTED_CODE
      ) {
        onChanged();
      }
      return reply;
    }, setImported);
  }

  function endLogin(): void {
    signOut.submit(async () => {
      const reply = await callDaemon(bridge, "provider.account.credentialHome.reset", {
        accountId,
      });
      // Cleanup can fail or time out after the credential has already changed.
      onChanged();
      return reply;
    });
  }

  return (
    <div className="meridian-accounts__controls" role="group" aria-label={account.label}>
      {account.displayLabel !== undefined && (
        <Rename
          control={controls.rename}
          name={account.displayLabel}
          label="Name"
          rename={async (displayLabel) => {
            const reading = readRegistrationFields(
              { displayLabel, provider, providerName },
              accounts.filter((other) => other.accountId !== accountId),
            );
            if (reading.kind === "refused") return { status: "refused", refusal: reading.refusal };
            return callDaemon(bridge, "provider.account.update", {
              accountId,
              displayLabel: reading.fields.displayLabel,
            });
          }}
          refusalDetail={(refusal) =>
            nameRefusalLine(refusal, providerName) ?? refusedActWords("rename the account", refusal)
          }
          onRenamed={onChanged}
        />
      )}
      {outcome === undefined ? (
        <button
          className="meridian-clickable-word"
          type="button"
          disabled={busy || alreadyImported}
          {...settingsControlAnchor(memories)}
          onClick={importMemories}
        >
          {memory.pending ? "Importing…" : memories.label}
        </button>
      ) : (
        <MemoryReceipt outcome={outcome} />
      )}
      {outcome === undefined && memory.refusal && !alreadyImported && (
        <InlineRefusal
          isQuiet
          code={memory.refusal.code}
          detail={refusedActWords("import memories", memory.refusal)}
          attempt={memory.refusal}
        />
      )}
      {(showsSignOut(account) || signOut.pending) && (
        <>
          <p className="meridian-settings-page__aside">
            {pasted
              ? "This clears the saved credential. The account stays on this list. Paste a new token or API key to use it again."
              : "This ends the login. The account stays on this list, and Sign in brings it back."}
          </p>
          <button
            className="meridian-clickable-word"
            type="button"
            disabled={busy}
            {...settingsControlAnchor(controls.signOut)}
            onClick={endLogin}
          >
            {signOut.pending ? "Signing out…" : controls.signOut.label}
          </button>
        </>
      )}
      {signOut.refusal && (
        <InlineRefusal
          isQuiet
          code={signOut.refusal.code}
          detail={signOutFailure(signOut.refusal)}
          attempt={signOut.refusal}
          action={
            <button type="button" className="meridian-clickable-word" onClick={signOut.clear}>
              Dismiss
            </button>
          }
        />
      )}
    </div>
  );
}

function signOutFailure(refusal: ExtendedRefusal): string {
  if (refusal.code === PROVIDER_ACCOUNT_CREDENTIAL_DESTROY_REFUSED_CODE) {
    const cause = refusal.cause === "locked" ? "Unlock the keychain" : "Check Settings › Runtime";
    if (refusal.signOutOutcome === "confirmed") {
      return `Credential cleared · Couldn't finish keychain cleanup · ${cause}`;
    }
    return refusal.signOutOutcome === "uncertain"
      ? `Couldn't confirm credential deletion · ${cause}`
      : `Couldn't clear the credential · ${cause}`;
  }
  if (refusal.signOutOutcome === "uncertain") return refusedActWords("confirm sign-out", refusal);
  if (refusal.signOutOutcome === "confirmed") {
    return `Sign-out confirmed · ${refusedActWords("finish cleanup", refusal)}`;
  }
  return refusedActWords("sign out", refusal);
}

function MemoryReceipt({
  outcome,
}: {
  readonly outcome: ProviderAccountMemoryImportOutcome;
}): ReactNode {
  const locale = useClockLocale();
  const words =
    outcome.outcome === "nothingToImport"
      ? "Nothing to import"
      : `Imported ${formatCount(outcome.count)} ${outcome.count === 1 ? "memory" : "memories"}` +
        ` on ${formatDate(outcome.importedAt, locale, "monthDay")}`;
  return <AnnouncedLine element="p" words={words} politeness="polite" />;
}
