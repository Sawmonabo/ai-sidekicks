import "./ArtifactReader.css";

import type { ArtifactPictureSize } from "@ai-sidekicks/contracts/artifacts/operations";
import { useCallback, useLayoutEffect, useRef, useState } from "react";
import { readStoredPlan, type StoredPlan } from "#renderer/services/artifacts/plan.js";
import { NO_PREVIEW_LINE } from "#renderer/lib/no-preview.js";
import { PicturePreview } from "#renderer/components/PicturePreview/PicturePreview.js";
import { FileReaderDialog } from "#renderer/components/FileReaderDialog/FileReaderDialog.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { FileReadFailure } from "#renderer/components/Nothing/FileReadFailure.js";
import { artifactSave } from "#renderer/services/artifacts/save.js";
import { SaveArtifact } from "#renderer/components/SaveArtifact/SaveArtifact.js";
import { PlanDocument } from "#renderer/components/PlanDocument/PlanDocument.js";
import { usePlanDocument } from "#renderer/registries/screens/hooks/usePlanDocument.js";
import {
  readArtifactPage,
  type ArtifactReadCall,
  type SelectedArtifact,
} from "#renderer/services/artifacts/payload-read.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { ReaderRequest } from "#renderer/store/window/pane-open-requests.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** The conversation stays mounted while the inspector can open another document in its place. */
export function ArtifactReader({
  session,
  frameStore,
  bridge,
}: ReaderProps): React.JSX.Element | null {
  const [request, setRequest] = useState<ReaderRequest>();
  useLayoutEffect(
    () => frameStore.paneOpenRequests.onArtifact(session.sessionId, setRequest),
    [frameStore, session],
  );
  const close = useCallback(() => setRequest(undefined), []);
  if (request?.sessionId !== session.sessionId) return null;
  if ("diagram" in request) {
    return (
      <FileReaderDialog key={request.visit} name={request.name} close={close}>
        <PicturePreview name={request.name} diagram={request.diagram} />
      </FileReaderDialog>
    );
  }
  return (
    <ReaderDialog
      key={"read" in request ? request.visit : request.artifactId}
      request={request}
      session={session}
      bridge={bridge}
      close={close}
    />
  );
}

interface ReaderProps {
  readonly session: SessionStore;
  readonly frameStore: WindowStore;
  readonly bridge: PlatformBridge;
}

/** Only stored artifacts and Review pictures require a daemon read. */
type ReadRequest = Exclude<ReaderRequest, { diagram: string }>;

type Contents =
  | StoredPlan
  | {
      readonly kind: "picture";
      readonly selected?: SelectedArtifact;
      readonly bytes: Uint8Array;
      readonly before?: Uint8Array | undefined;
      readonly pageCount: number | undefined;
      readonly naturalSize: ArtifactPictureSize | undefined;
    };

async function readContents(
  read: ArtifactReadCall,
  request: ReadRequest,
  signal: AbortSignal,
): Promise<DaemonReply<Contents>> {
  if ("read" in request) {
    const result = await request.read(signal);
    return result.status === "refused"
      ? result
      : {
          status: "served",
          value: { kind: "picture", ...result.value, naturalSize: undefined, pageCount: undefined },
        };
  }
  if (request.plan === true) return readStoredPlan(read, request.artifactId);
  const result = await readArtifactPage(read, request.artifactId, 0, undefined);
  if (result.status === "refused") return result;
  const { body, reply } = result.value;
  const { manifest, versionNumber } = reply;
  return {
    status: "served",
    value:
      body.kind === "picture"
        ? {
            kind: "picture",
            selected: { manifest, versionNumber },
            bytes: body.bytes,
            naturalSize: reply.naturalSize,
            pageCount: reply.pdfPreview?.pageCount,
          }
        : { kind: "unavailable", manifest, versionNumber },
  };
}

interface DialogProps extends Pick<ReaderProps, "session" | "bridge"> {
  readonly request: ReadRequest;
  readonly close: () => void;
}

function ReaderDialog({ request, session, bridge, close }: DialogProps): React.JSX.Element {
  const clock = useClock();
  const restoreFocus = useRef(true);
  const read = useCallback(
    (signal: AbortSignal) =>
      readContents(
        (params) => callDaemon(bridge, "artifact.read", params, { signal }),
        request,
        signal,
      ),
    [bridge, request],
  );
  const { reply, retry } = useDaemonRead(read);
  const stored = reply?.status === "served" ? reply.value : undefined;
  const selected = stored?.kind === "picture" ? stored.selected : stored;

  return (
    <FileReaderDialog
      name={request.name}
      close={close}
      plan={request.plan}
      restoreFocus={request.restoreFocus}
      canRestoreFocus={restoreFocus}
    >
      {reply === undefined ? (
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      ) : reply.status === "refused" ? (
        <FileReadFailure failure={reply.refusal} retry={retry} />
      ) : reply.value.kind === "plan" ? (
        <ReadPlan
          session={session}
          contents={reply.value}
          leave={() => {
            restoreFocus.current = false;
            close();
          }}
        />
      ) : reply.value.kind === "picture" ? (
        <PicturePreview
          naturalSize={reply.value.naturalSize}
          bytes={reply.value.bytes}
          before={reply.value.before}
          name={request.name}
          pageCount={reply.value.pageCount}
          cover={request.cover}
        />
      ) : (
        <p>{request.plan ? NO_PREVIEW_LINE : request.name}</p>
      )}
      {selected && !request.cover && (
        <SaveArtifact
          action={artifactSave(
            bridge,
            request.sessionId,
            selected,
            request.plan ? request.name + ".md" : request.name,
          )}
        />
      )}
    </FileReaderDialog>
  );
}

function ReadPlan({
  session,
  contents,
  leave,
}: {
  readonly session: SessionStore;
  readonly contents: Extract<Contents, { kind: "plan" }>;
  readonly leave: () => void;
}): React.JSX.Element {
  const plan = usePlanDocument(session, contents.manifest);
  return (
    <div className="meridian-reader__plan">
      <PlanDocument
        text={contents.text}
        {...plan}
        onQuote={(quote) => {
          leave();
          plan.onQuote(quote);
        }}
      />
    </div>
  );
}
