// Main's asks of the client helper that reach past the link: ending the service through the
// addon, which runs the ending's whole sequence, and reading a process's identity. Each is
// answered once, an ask that threw as failed, so main's ask settles.

import { validateServiceStatusFile } from "@ai-sidekicks/contracts/daemon/service-status";
import type { ProcessIdentity } from "@ai-sidekicks/contracts/process-identity";

import type { WhileSignedOut } from "#shared/daemon/status-topic.js";
import { describeFailure } from "#shared/failure-message.js";

import type { ClientHelperAddon } from "./addon.js";
import type { ClientHelperServiceAnswer, ClientHelperServiceAsk } from "./messages.js";

/** The answer to one of main's service asks, made through `addon`; never rejects. */
export async function answerServiceAsk(
  addon: ClientHelperAddon,
  ask: ClientHelperServiceAsk,
): Promise<ClientHelperServiceAnswer> {
  try {
    switch (ask.kind) {
      case "daemon.readStatusFile": {
        const status = await addon.instance.readServiceStatus();
        if (status !== null && !validateServiceStatusFile(status)) {
          throw new Error("The background service's saved status does not match its contract.");
        }
        return {
          kind: "daemon.statusFile",
          askId: ask.askId,
          status: status ?? undefined,
        };
      }
      case "daemon.readInstallerUpdate":
        return {
          kind: "daemon.installerUpdate",
          askId: ask.askId,
          installer: await addon.readInstallerUpdate(ask.program),
        };
      case "daemon.readManualStop":
        return {
          kind: "daemon.manualStop",
          askId: ask.askId,
          lastStop: await addon.instance.readManualStop(ask.previous),
        };
      case "daemon.startScheduled":
        return {
          kind: "daemon.scheduled",
          askId: ask.askId,
          didStart: await addon.instance.startScheduledService(ask.program, ask.lastStop),
        };
      case "daemon.setUpdateHold":
        await addon.instance.setUpdateHold(ask.acquire);
        return { kind: "daemon.updateHoldSet", askId: ask.askId };
      case "daemon.loginAgent":
        return {
          kind: "daemon.agentState",
          askId: ask.askId,
          status: await addon.instance.loginAgent(ask.action, ask.lastStop),
        };
      case "daemon.whileSignedOut":
        return {
          kind: "daemon.signedOutStatus",
          askId: ask.askId,
          status: ((await addon.instance.whileSignedOut()) as WhileSignedOut | null) ?? undefined,
        };
      case "banner.withdraw":
        await addon.instance.withdrawBanner(ask.momentId, ask.groupId);
        return { kind: "banner.withdrawn", askId: ask.askId };
      case "daemon.end":
        return {
          kind: "daemon.ended",
          askId: ask.askId,
          outcome: await addon.instance.endDaemon(
            ask.request,
            ask.presentsToken,
            ask.selected && JSON.stringify(ask.selected),
          ),
        };
      case "daemon.endProcess":
        return {
          kind: "daemon.ended",
          askId: ask.askId,
          outcome: await addon.endDaemonProcess(JSON.stringify(ask.identity), ask.afterIdleRestart),
        };
      case "daemon.waitForErase":
        return {
          kind: "daemon.ended",
          askId: ask.askId,
          outcome: await addon.waitForDaemonErase(JSON.stringify(ask.identity)),
        };
      case "process.identityRead":
        return processIdentityAnswer(addon, ask.askId, ask.processId);
    }
  } catch (failure) {
    return { kind: "service.askFailed", askId: ask.askId, error: describeFailure(failure) };
  }
}

function processIdentityAnswer(
  addon: ClientHelperAddon,
  askId: number,
  processId: number,
): ClientHelperServiceAnswer {
  let identity: string | null;
  try {
    identity = addon.readProcessIdentity(processId);
  } catch (failure) {
    return { kind: "process.identityRefused", askId, error: describeFailure(failure) };
  }
  return {
    kind: "process.identity",
    askId,
    // The addon writes the contract's own identity.
    identity: identity === null ? undefined : (JSON.parse(identity) as ProcessIdentity),
  };
}
