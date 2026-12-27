// The chat's `Attach a repo` flow in the composer card: one line saying what will happen, a typed
// path the daemon checks, and `Cancel` beside `Convert to project`. A refusal stands under the
// field; a conversion closes the form, and the session's own listing then reads as a project.

import { useId, useLayoutEffect, useRef, useState } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { AttachWarning } from "#renderer/components/AttachConfirm/AttachWarning.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { canConvertSession, listedSessionOf } from "#renderer/store/session/directory/state.js";

/** What the form converts and how it closes. */
export interface ConvertToProjectFormProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly initialPath?: string;
  readonly onClose: () => void;
}

/** The conversion form starts with the destination of a drop, if any. */
export function ConvertToProjectForm(props: ConvertToProjectFormProps): React.JSX.Element {
  return <ConversionFields key={JSON.stringify([props.sessionId, props.initialPath])} {...props} />;
}

function ConversionFields(props: ConvertToProjectFormProps): React.JSX.Element {
  const [path, setPath] = useState(props.initialPath ?? "");
  const [refusal, setRefusal] = useState<ExtendedRefusal | undefined>(undefined);
  const [isConverting, setIsConverting] = useState(false);
  // Retry the same request with its original key until the person changes the destination.
  const [idempotencyKey, setIdempotencyKey] = useState(() => crypto.randomUUID());
  const warningId = useId();
  const field = useRef<HTMLInputElement>(null);
  const feed = sessionDirectoryFeedFor(props.bridge);
  const directory = useSessionDirectory(feed);
  const session = listedSessionOf(directory, props.sessionId);
  const canConvert =
    !isConverting &&
    path.trim().length > 0 &&
    session !== undefined &&
    canConvertSession(session) &&
    sessionDirectoryFeeds.isCurrent(feed, directory);
  useLayoutEffect(() => {
    field.current?.focus();
  }, []);
  return (
    <form
      className="meridian-composer-convert"
      aria-label="Convert to project"
      onKeyDown={(event) => {
        if (event.key === "Escape" && !event.defaultPrevented) {
          event.preventDefault();
          event.stopPropagation();
          if (!isConverting) {
            props.onClose();
          }
        }
      }}
      onSubmit={(event) => {
        event.preventDefault();
        if (!canConvert || !sessionDirectoryFeeds.isCurrent(feed, directory)) {
          return;
        }
        const submittedField = field.current;
        setIsConverting(true);
        setRefusal(undefined);
        void callDaemon(props.bridge, "session.convert", {
          sessionId: props.sessionId,
          path,
          clientIdempotencyKey: idempotencyKey,
        }).then((reply) => {
          // The committed event can already have moved this row to its project. Only the
          // still-mounted form owns this reply. The transcript owns the durable receipt.
          if (!submittedField || submittedField !== field.current) return;
          setIsConverting(false);
          if (reply.status === "refused") {
            setRefusal(reply.refusal);
            return;
          }
          props.onClose();
        });
      }}
    >
      <p className="meridian-composer-convert__line">Copies chat files to the repo</p>
      <input
        className="meridian-form__input meridian-form__input--wire meridian-composer-convert__path"
        ref={field}
        aria-label="Project folder"
        autoComplete="off"
        spellCheck={false}
        readOnly={isConverting}
        value={path}
        onChange={(event) => {
          if (refusal !== undefined) {
            setRefusal(undefined);
            setIdempotencyKey(crypto.randomUUID());
          }
          setPath(event.target.value);
        }}
      />
      <div className="meridian-composer-convert__line">
        <AttachWarning id={warningId} count={1} />
      </div>
      {refusal === undefined ? null : refusal.reason === "folderInAnotherPlace" &&
        refusal.place !== undefined ? (
        <InlineRefusal
          code={refusal.code}
          attempt={refusal}
          isQuiet
          detail={
            refusal.place === "windows"
              ? "This chat runs on Windows, so its project folder must be on Windows too."
              : `This chat runs in ${refusal.place.distro}, so its project folder must be in ${refusal.place.distro} too.`
          }
        />
      ) : (
        <InlineRefusal {...refusal} />
      )}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={isConverting}
        onClick={props.onClose}
      >
        Cancel
      </button>
      <button
        type="submit"
        className="meridian-clickable-word"
        aria-describedby={warningId}
        disabled={!canConvert}
      >
        Convert to project
      </button>
    </form>
  );
}
