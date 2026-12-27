// The daemon methods the desktop calls and opens, one list per channel, which every request is held
// to before the addon sees it: a method off its channel's list, or called as the other kind, is
// refused as `request.methodNotAllowed`, in the wire's error shape a daemon refusal takes, under
// the category the contracts file the code in. A window's list comes from its bindings. Only
// main changes the service lifecycle, erases data and starts exports to a chosen destination.
// The addon checks the params against the method's whole contract.

import {
  ATTENTION_METHOD_DESCRIPTORS,
  type AttentionMethodTypes,
} from "@ai-sidekicks/contracts/attention";
import {
  DAEMON_APP_DIAGNOSTIC_METHOD_DESCRIPTORS,
  type DaemonAppDiagnosticMethodTypes,
} from "@ai-sidekicks/contracts/daemon/app-diagnostic";
import {
  DAEMON_DATA_METHOD_DESCRIPTORS,
  type DaemonDataMethodTypes,
} from "@ai-sidekicks/contracts/daemon/data";
import {
  DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS,
  type DaemonIdleRestartMethodTypes,
} from "@ai-sidekicks/contracts/daemon/idle-restart";
import {
  DAEMON_LIFECYCLE_METHOD_DESCRIPTORS,
  type DaemonLifecycleMethodTypes,
} from "@ai-sidekicks/contracts/daemon/lifecycle";
import {
  PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS,
  type PreviewPageLinkMethodTypes,
} from "@ai-sidekicks/contracts/preview/page-host";
import {
  PREVIEW_METHOD_DESCRIPTORS,
  type PreviewMethodTypes,
} from "@ai-sidekicks/contracts/preview/methods";
import {
  REPO_METHOD_DESCRIPTORS,
  type RepoMethodTypes,
} from "@ai-sidekicks/contracts/repo/methods";
import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import { REFUSAL_CODE_CATEGORIES, type RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import {
  MACHINE_SETTINGS_METHOD_DESCRIPTORS,
  type MachineSettingsMethodTypes,
} from "@ai-sidekicks/contracts/machine/settings";
import {
  PRESENCE_METHOD_DESCRIPTORS,
  type PresenceMethodTypes,
} from "@ai-sidekicks/contracts/presence";

import {
  REMOTE_MACHINE_METHODS,
  WINDOW_METHOD_DESCRIPTORS,
  type WindowMethodDescriptor,
  type WindowMethodTypes,
} from "#shared/daemon/method-bindings.js";

/** Who sends a request: main over the parentPort, or a window over the port main handed it. */
export type ClientHelperChannelKind = "main" | "window" | "remote";

/**
 * The params, result and emission types of every method main calls or opens, by its wire name:
 * a window's, and those only main sends.
 */
export type MainMethodTypes = WindowMethodTypes &
  DaemonDataMethodTypes &
  Pick<AttentionMethodTypes, "attention.banner.settle"> &
  DaemonLifecycleMethodTypes &
  DaemonIdleRestartMethodTypes &
  DaemonAppDiagnosticMethodTypes &
  MachineSettingsMethodTypes &
  Pick<RepoMethodTypes, "machine.folder.nativePath"> &
  PreviewPageLinkMethodTypes &
  Pick<PreviewMethodTypes, "preview.signInPage.close"> &
  PresenceMethodTypes;

/** Every method a window calls or opens: the generated tables the window's bindings name. */
const WINDOW_METHODS: Readonly<Record<string, WindowMethodDescriptor>> = WINDOW_METHOD_DESCRIPTORS;

/**
 * Every method main calls or opens, including the privileged operations it supervises.
 */
const MAIN_METHODS: Readonly<Record<string, WindowMethodDescriptor>> = Object.freeze({
  ...WINDOW_METHODS,
  ...DAEMON_DATA_METHOD_DESCRIPTORS,
  "attention.banner.settle": ATTENTION_METHOD_DESCRIPTORS["attention.banner.settle"],
  ...DAEMON_LIFECYCLE_METHOD_DESCRIPTORS,
  ...DAEMON_IDLE_RESTART_METHOD_DESCRIPTORS,
  ...DAEMON_APP_DIAGNOSTIC_METHOD_DESCRIPTORS,
  ...MACHINE_SETTINGS_METHOD_DESCRIPTORS,
  "machine.folder.nativePath": REPO_METHOD_DESCRIPTORS["machine.folder.nativePath"],
  ...PREVIEW_PAGE_LINK_METHOD_DESCRIPTORS,
  "preview.signInPage.close": PREVIEW_METHOD_DESCRIPTORS["preview.signInPage.close"],
  ...PRESENCE_METHOD_DESCRIPTORS,
});

/** Each channel's list. */
const ALLOWED_METHODS_BY_CHANNEL: Readonly<
  Record<ClientHelperChannelKind, Readonly<Record<string, WindowMethodDescriptor>>>
> = Object.freeze({
  main: MAIN_METHODS,
  window: WINDOW_METHODS,
  remote: { ...WINDOW_METHODS, ...REMOTE_MACHINE_METHODS },
});

/**
 * Why a request for `method` from `channel` may not go to the addon, in the wire's error shape, or
 * `undefined` when it may: a method off the channel's list or made as the other kind
 * (`isSubscription` says which the asker makes).
 */
export function requestRefusal(
  channel: ClientHelperChannelKind,
  method: string,
  isSubscription: boolean,
  params?: unknown,
): JsonRpcError | undefined {
  if (
    channel !== "main" &&
    method === "attention.subscribe" &&
    typeof params === "object" &&
    params !== null &&
    "bannerPoster" in params
  ) {
    return refusal(
      JsonRpcErrorCode.DomainRefusal,
      "request.methodNotAllowed",
      "Only the desktop can hold the banner subscription",
    );
  }
  const allowedMethods = ALLOWED_METHODS_BY_CHANNEL[channel];
  if (!Object.hasOwn(allowedMethods, method)) {
    return refusal(
      JsonRpcErrorCode.DomainRefusal,
      "request.methodNotAllowed",
      `The app does not call ${method}`,
    );
  }
  const allowed = allowedMethods[method]!;
  return (allowed.procedureType === "subscription") !== isSubscription
    ? refusal(
        JsonRpcErrorCode.DomainRefusal,
        "request.methodNotAllowed",
        `${method} is not called this way`,
      )
    : undefined;
}

/** A refusal in the wire's error shape, under the category the contracts file `type` in. */
export function refusal(
  code: number,
  type: Extract<RefusalCode, "request.methodNotAllowed" | "preview.editRefused">,
  message: string,
): JsonRpcError {
  return { code, message, data: { type, category: REFUSAL_CODE_CATEGORIES[type] } };
}
