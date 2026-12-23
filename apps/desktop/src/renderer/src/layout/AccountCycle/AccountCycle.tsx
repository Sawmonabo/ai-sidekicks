import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import "./AccountCycle.css";

/** The choice previewed by a held shortcut. The mark is provisional until release. */
export interface AccountMark {
  readonly accounts: readonly ListedProviderAccount[];
  readonly index: number;
}

/** A transient list that leaves the caret and the next keystroke in the original view. */
export function AccountCycle(props: AccountMark): React.JSX.Element {
  return (
    <div className="meridian-account-cycle" role="status" aria-label="Cycle accounts">
      {props.accounts.map((account, index) => (
        <div key={account.accountId} aria-current={index === props.index}>
          {account.label}
          {index === props.index ? <strong>Default</strong> : null}
        </div>
      ))}
    </div>
  );
}
