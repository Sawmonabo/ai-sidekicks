import { Fragment } from "react";
import type { SessionHookListResponse } from "@ai-sidekicks/contracts/session/inspector";
import { hookEventWords } from "#renderer/lib/hook-events.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { SourcePath, type SourceFiles } from "./SourcePath.js";

/** Preserve the provider's grouping and its warnings, including hooks disabled by policy. */
export function HookListing({
  listing,
  fileRefs,
}: {
  readonly listing: SessionHookListResponse;
  readonly fileRefs: SourceFiles;
}): React.JSX.Element {
  const providers = useProviderSections();
  if (listing.kind === "listedAtNextStart")
    return <span className="meridian-inspection__note">Listed from the next message</span>;
  if (listing.kind === "byFolder") {
    const empty = listing.folders.every(
      ({ hooks, errors, warnings }) => !hooks.length && !errors.length && !warnings.length,
    );
    return (
      <>
        {empty ? <span className="meridian-inspection__note">No hooks on this session</span> : null}
        {listing.folders.map((folder) => (
          <Fragment key={folder.folder}>
            {folder.hooks.map((hook) => (
              <HookRow
                key={hook.key}
                event={hook.event}
                handler={hook.handlerType}
                disabled={!hook.enabled}
                file={hook.sourcePath}
                fileRefs={fileRefs}
              />
            ))}
            {folder.errors.map(({ path, message }, index) => (
              <span key={index} className="meridian-inspection__note">
                {path} · {message}
              </span>
            ))}
            {folder.warnings.map((warning, index) => (
              <span key={index} className="meridian-inspection__note">
                {warning}
              </span>
            ))}
          </Fragment>
        ))}
      </>
    );
  }
  return (
    <>
      {listing.policy.managedOnly ? (
        <span className="meridian-inspection__note">
          This computer's hooks for {providerNameOf(providers, listing.provider)} are set by an
          organization policy.
        </span>
      ) : null}
      {!listing.policy.managedOnly && !listing.hooks.length && !listing.errors.length ? (
        <span className="meridian-inspection__note">No hooks on this session</span>
      ) : null}
      {listing.hooks.map((hook, index) => (
        <HookRow
          key={index}
          event={hook.event}
          handler={hook.type}
          disabled={hook.disabled || listing.policy.allDisabled}
          file={hook.sourcePath}
          plugin={hook.pluginName}
          fileRefs={fileRefs}
        />
      ))}
      {listing.errors.map(({ file, path, message }, index) => (
        <span key={index} className="meridian-inspection__note">
          {[file, path, message].filter(Boolean).join(" · ")}
        </span>
      ))}
    </>
  );
}

function handlerLabel(handler: string): string {
  switch (handler) {
    case "mcpTool":
    case "mcp_tool":
      return "MCP tool";
    case "http":
      return "HTTP";
    default:
      return handler;
  }
}

function HookRow({
  event,
  handler,
  disabled,
  fileRefs,
  file,
  plugin,
}: {
  readonly event: string;
  readonly handler: string;
  readonly disabled: boolean;
  readonly fileRefs: SourceFiles;
  readonly file: string | undefined;
  readonly plugin?: string | undefined;
}): React.JSX.Element {
  return (
    <div className="meridian-inspection__hook" data-disabled={disabled}>
      <span>
        {hookEventWords(event)} · {handlerLabel(handler)}
      </span>
      {file === undefined ? (
        <span>{plugin ?? "Session"}</span>
      ) : (
        <SourcePath key={file} path={file} fileRefs={fileRefs} />
      )}
    </div>
  );
}
