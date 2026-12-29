import { useMemo, type ReactNode } from "react";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { OpenLoginItems } from "#renderer/components/OpenLoginItems/OpenLoginItems.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import {
  DAEMON_PASSWORD_OUT_OF_DATE,
  DAEMON_SECRETS_PLAIN,
  DAEMON_WSL_SESSIONS_WAIT,
} from "@ai-sidekicks/contracts/daemon/status";
import type { Clock } from "#renderer/lib/clock.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  UNREPORTED_DAEMON_NOTICE,
  describeCannotStart,
  describeDaemonConnection,
} from "#renderer/store/window/main-process-state.js";
import { SettingsFact } from "../../components/SettingsFact.js";
import type { SettingsPageContext } from "../../types.js";
import { BackupsBlock } from "./backups/BackupsBlock.js";
import { DaemonOperationsBlocks } from "./DaemonOperationsBlocks.js";
import { EraseBlock } from "./data/EraseBlock.js";
import { ExportBlock } from "./data/ExportBlock.js";
import { RetentionBlock } from "./data/RetentionBlock.js";
import { PackageCache } from "./PackageCache.js";
import { RuntimeLimits } from "./RuntimeLimits.js";
import { useRuntimeConfig } from "./hooks/useRuntimeResource.js";
import { WorkflowPort } from "./WorkflowPort.js";
import { backupRecovery, RUNTIME_CONTROLS, supervisorControls } from "./controls.js";
import type { DaemonOperations } from "./daemon-status-read.js";
import { MountedFoldersBlock } from "./mounted-folders/MountedFoldersBlock.js";

/** What the Runtime page is handed. */
export interface RuntimePageProps {
  readonly context: SettingsPageContext;
  /** The status read and main-process operations for this service. */
  readonly operations?: DaemonOperations;
}

/** The page: what the supervisor reports about the service, and its folders. */
export function RuntimePage(props: RuntimePageProps): ReactNode {
  const clock = useClock();
  const { bridge, mainProcessState } = props.context;
  const operations = useMemo<DaemonOperations>(
    () => ({
      readStatus: async (signal) =>
        unwrapDaemonReply(await callDaemon(bridge, "daemon.status.read", {}, { signal })),
      ...supervisorControls(bridge.daemon),
    }),
    [bridge],
  );
  const available = props.operations ?? operations;
  return (
    <section className="meridian-settings-page" aria-label="Runtime">
      {available.stop && available.restart && (
        <section className="meridian-settings-page__block">
          <dl className="meridian-settings-page__facts">
            {renderSupervisorFacts(props.context, clock)}
          </dl>
        </section>
      )}

      <DaemonOperationsBlocks context={props.context} operations={available} />
      {mainProcessState.connection.kind === "connected" ? (
        <ConnectedRuntime context={props.context} />
      ) : backupRecovery(bridge.daemon) ? (
        <BackupsBlock context={props.context} />
      ) : null}
    </section>
  );
}

// A reconnect remounts the reads and abandons the old service's replies.
function ConnectedRuntime({ context }: { readonly context: SettingsPageContext }): ReactNode {
  const config = useRuntimeConfig();
  return (
    <>
      <MountedFoldersBlock context={context} />
      <RetentionBlock>
        <PackageCache config={config} />
      </RetentionBlock>
      <BackupsBlock context={context} />
      {context.bridge.native.exportData && <ExportBlock />}
      {context.bridge.daemon.requestErase && (
        <EraseBlock eraseAll={context.bridge.daemon.requestErase} />
      )}
      <WorkflowPort config={config} />
      <RuntimeLimits config={config} />
    </>
  );
}

/**
 * The supervisor's own numbers. Before main's first report the state row reads its loading line
 * only after the short delay, so a report that comes at once draws no flash of words.
 *
 * The attempt count appears only on the two arms that have one, which is why the connection
 * is a union.
 */
function renderSupervisorFacts(
  { mainProcessState: state, bridge }: SettingsPageContext,
  clock: Clock,
): ReactNode {
  const { connection, whileSignedOut } = state;
  const failure =
    state.cannotStart === undefined ? undefined : describeCannotStart(state.cannotStart);
  return (
    <>
      <SettingsFact control={RUNTIME_CONTROLS.state}>
        {failure !== undefined ? (
          <>
            <div>Could not start.</div>
            <div>
              {failure.title}
              {state.cannotStart?.reason === "turnedOffInLoginItems" ? (
                <>
                  {" "}
                  <OpenLoginItems native={bridge.native} />
                </>
              ) : null}
            </div>
            {failure.detail === undefined ? null : <div>{failure.detail}</div>}
          </>
        ) : connection.kind === "unreported" ? (
          <LoadingNotice clock={clock} placement="inline" title={UNREPORTED_DAEMON_NOTICE.title} />
        ) : (
          <span>
            {connection.kind === "connected" ? "Connected" : describeDaemonConnection(connection)}
          </span>
        )}
      </SettingsFact>
      {failure?.folder === undefined ? null : (
        <SettingsFact term="Folder">
          <WireFigure value={failure.folder} />
        </SettingsFact>
      )}
      {whileSignedOut === "passwordOutOfDate" || whileSignedOut === "wslSessionsWait" ? (
        <SettingsFact term="While signed out">
          {whileSignedOut === "passwordOutOfDate"
            ? DAEMON_PASSWORD_OUT_OF_DATE
            : DAEMON_WSL_SESSIONS_WAIT}
        </SettingsFact>
      ) : null}
      {whileSignedOut === "turnedOffInLoginItems" ? (
        <>
          <SettingsFact term="While logged out">
            The background service no longer runs while you are logged out, because it is turned off
            in Login Items &amp; Extensions. Turn it on in System Settings › General › Login Items
            &amp; Extensions, under App Background Activity.{" "}
            <OpenLoginItems native={bridge.native} />
          </SettingsFact>
          <SettingsFact term={DAEMON_SECRETS_PLAIN}>
            Run sidekicks daemon uninstall to move them to the keychain.
          </SettingsFact>
        </>
      ) : null}
      {failure === undefined && connection.kind === "transient_disconnect" ? (
        <SettingsFact term="Attempt">
          <span>
            {formatCount(connection.attempt)} of {formatCount(connection.attemptLimit)}
          </span>
        </SettingsFact>
      ) : null}
      {failure === undefined && connection.kind === "degraded" ? (
        <SettingsFact term="Attempts spent">
          <span>
            {formatCount(connection.attemptLimit)} of {formatCount(connection.attemptLimit)}
          </span>
        </SettingsFact>
      ) : null}
      {failure === undefined &&
      (connection.kind === "degraded" || connection.kind === "unknown") ? (
        <SettingsFact term="Last error">
          {connection.lastError === undefined ? (
            <Nothing kind="not-checked" placement="inline" title="No error recorded" />
          ) : (
            <WireFigure value={connection.lastError} />
          )}
        </SettingsFact>
      ) : null}
    </>
  );
}
