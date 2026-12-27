import type { ReactNode } from "react";

import { ACCOUNT_SIGN_IN_STREAM } from "#shared/daemon/streams.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import { useLatestFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SettingsPageContext } from "../../types.js";
import { findSettingsPageBody } from "../body-registry.js";
import { AccountSignIn } from "./AccountSignIn.js";
import { Passkeys } from "./Passkeys.js";

const THIS_COMPUTER = {};

/** Devices follows this computer's account only while the background service answers. */
export function Body({ mainProcessState, bridge }: SettingsPageContext): ReactNode {
  return mainProcessState.connection.kind === "connected" ? <Account bridge={bridge} /> : null;
}

function Account({ bridge }: Pick<SettingsPageContext, "bridge">): ReactNode {
  const clock = useClock();
  const { reply, retry } = useLatestFrame(bridge, ACCOUNT_SIGN_IN_STREAM, THIS_COMPUTER);
  if (reply === undefined) return <LoadingNotice clock={clock} title="Loading…" />;
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail="Couldn't load the account"
        onTryAgain={retry}
        isQuiet
      />
    );
  }
  const state = reply.value;
  const Devices = findSettingsPageBody("devices");
  return (
    <StandingContent>
      <div className="meridian-settings-page">
        {state.state === "signedIn" ? (
          <>
            <AnnouncedLine
              element="p"
              className="meridian-settings-page__state"
              words={`Signed in as ${formatWireString(state.displayName)}`}
              politeness="polite"
            >
              Signed in as <WireFigure value={state.displayName} />
            </AnnouncedLine>
            {Devices !== undefined && <Devices />}
            {state.relayOrigin !== null && (
              <Passkeys
                key={structuralKey([state.relayOrigin, state.userId])}
                account={{ expectedRelayOrigin: state.relayOrigin, expectedUserId: state.userId }}
              />
            )}
          </>
        ) : (
          <AccountSignIn bridge={bridge} state={state} />
        )}
      </div>
    </StandingContent>
  );
}
