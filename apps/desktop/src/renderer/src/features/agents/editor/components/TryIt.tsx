import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useDraftProviderFailure } from "#renderer/store/providers/hooks/useProviderSections.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useState } from "react";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type {
  AgentQueueItemCreateResponse,
  AgentQueueItemCreateRequest,
} from "@ai-sidekicks/contracts/run/queue";
import type { SessionCreateResponse } from "@ai-sidekicks/contracts/session/directory";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { scratchControls } from "#renderer/registries/composer/registry.js";
import { sessionRoute } from "#renderer/routing/readers.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { useActiveSessionStore } from "#renderer/store/session/hooks/useActiveSessionStore.js";
import type { BindingCatalog } from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import { BindingAxes } from "./ProviderBindings.js";

/** Keep the session and its resolved binding through a failed send. Retry only the failed request. */
export function TryIt(props: {
  readonly definition: AgentDefinitionListEntry | undefined;
  readonly isUnavailable: boolean;
  readonly dirty: boolean;
  readonly context: ScreenContext;
  readonly interrupt: React.RefObject<(() => void) | undefined>;
  readonly reading: BindingCatalog;
}): React.JSX.Element {
  const { definition, reading, context } = props;
  const { bridge, frameStore, sessionStoreRegistry } = context;
  const controls = scratchControls.renderer();
  const sections =
    useDraftProviderFailure() || !context.hasServiceAnswered ? undefined : reading.sections;
  const live = useLatestRef(sections);
  const [content, setContent] = useState("");
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<{ detail: string; retry?: Attempt }>();
  const [scratch, setScratch] = useState<SessionCreateResponse>();
  const [item, setItem] = useState<AgentQueueItemCreateResponse>();
  const activeId = context.hasServiceAnswered ? scratch?.sessionId : undefined;
  const sessionStore = useActiveSessionStore(sessionStoreRegistry, activeId);
  const sessions = useSessionDirectory(sessionDirectoryFeedFor(bridge), activeId !== undefined);
  const scroll = useDrawOverlayScrollbar<HTMLElement>();
  const binding = scratch?.resolvedConfiguration?.resolvedBinding ?? scratch?.lead;
  async function attempt(request: Attempt): Promise<void> {
    if (definition === undefined || controls === undefined || busy || sections === undefined)
      return;
    setBusy(true);
    setFailure(undefined);
    let next: Exclude<Attempt, { step: "start" }>;
    if (request.step === "start") {
      const created = await callDaemon(bridge, "session.create", {
        clientIdempotencyKey: request.clientIdempotencyKey,
        binding: { kind: "chat" },
        leadDefinitionId: definition.definitionId,
        scratch: true,
      });
      if (created.status === "refused") {
        setFailure({
          detail: refusedActWords("start scratch session", created.refusal),
          retry: request,
        });
        setBusy(false);
        return;
      }
      if (sessionStoreRegistry.isDisposed) return;
      setScratch(created.value);
      setItem(undefined);
      const message: AgentQueueItemCreateRequest = {
        sessionId: created.value.sessionId,
        content: request.content,
        clientIdempotencyKey: crypto.randomUUID(),
        firstSend: {
          leadSequence: created.value.leadSequence,
          permissionLevel: created.value.permissionLevel,
          sessionMode: created.value.sessionMode,
        },
      };
      next = { step: "created", message, scratch: created.value };
    } else next = request;
    const { message } = next;
    if (next.step === "created") {
      // Reuse the saved scratch after recovery, including the original first command.
      const providers = live.current;
      if (!providers) {
        setFailure({ detail: "Load providers before sending", retry: next });
        setBusy(false);
        return;
      }
      const { scratch } = next;
      const command = controls.command(
        bridge,
        sessionStoreRegistry.open(message.sessionId),
        scratch.agentId,
        message.content,
        providers.find((section) => section.provider === scratch.lead.providerName),
        { providerId: scratch.lead.providerName, firstSend: message.firstSend },
      );
      if (command !== undefined) {
        const reply = await command();
        setBusy(false);
        if (reply.status === "refused") {
          // A lost receipt can mean the provider took the goal. Keep the words and the
          // scratch session available without offering to replace it again.
          setFailure({ detail: reply.refusal.detail });
        }
        return;
      }
    }
    const sent = await callDaemon(bridge, "agent.queueItem.create", message);
    setBusy(false);
    if (sent.status === "refused") {
      setFailure({
        detail: refusedActWords("send message", sent.refusal),
        retry: { step: "send", message },
      });
      return;
    }
    setItem(sent.value);
  }
  function renderAction(running: boolean): React.JSX.Element {
    const retry = failure?.retry;
    return (
      <button
        type="button"
        className="meridian-action-button meridian-action-button--raised meridian-action-button--compact"
        disabled={
          definition === undefined ||
          controls === undefined ||
          sections === undefined ||
          busy ||
          running ||
          !content.trim() ||
          (failure !== undefined && retry === undefined)
        }
        onClick={() => {
          void attempt(
            retry ?? { step: "start", clientIdempotencyKey: crypto.randomUUID(), content },
          );
        }}
      >
        <Glyph name="play" />
        {busy || running ? "Running…" : retry === undefined ? "Try it" : "Retry"}
      </button>
    );
  }
  const prompt = (
    <>
      <TextBox
        aria-label="Message"
        className="meridian-form__input meridian-agent-text"
        disabled={definition === undefined}
        placeholder={definition === undefined ? undefined : "Message"}
        rows={3}
        maxRows={7}
        value={content}
        readOnly={busy}
        onChange={(event) => {
          setContent(event.currentTarget.value);
          setFailure(undefined);
        }}
      />
      {failure !== undefined && <CatalogFailure words={failure.detail} />}
    </>
  );
  return (
    <aside className="meridian-agent-try" aria-label="Try it" ref={scroll}>
      <h2>Try it</h2>
      {definition === undefined ? (
        <span className="meridian-agent-note">
          {props.isUnavailable ? "Saved sidekick unavailable" : "Save this sidekick first"}
        </span>
      ) : (
        <>
          <span className="meridian-agent-note">
            Scratch session · No repository · Kept in Sessions
          </span>
          {props.dirty && (
            <span className="meridian-agent-note">Try it runs the saved version</span>
          )}
        </>
      )}
      {scratch !== undefined && (
        <div className="meridian-agent-inline">
          <button
            type="button"
            className="meridian-link-button"
            onClick={() => frameStore.navigate(sessionRoute(scratch.sessionId, undefined))}
          >
            {listedSessionOf(sessions, scratch.sessionId)?.name ?? "Open scratch session"}
          </button>
        </div>
      )}
      {binding !== undefined && (
        <div className="meridian-agent-inline meridian-agent-note">
          <span>{providerNameOf(reading.sections, binding.providerName)}</span>
          <BindingAxes binding={binding} reading={reading} change={undefined} />
        </div>
      )}
      {sessionStore === undefined ? (
        <>
          {prompt}
          {renderAction(false)}
        </>
      ) : (
        controls?.open({
          bridge,
          sessionStore,
          frameStore,
          draftStore: context.draftStore,
          route: sessionRoute(sessionStore.sessionId, undefined),
          prompt,
          interrupt: props.interrupt,
          item,
          renderAction,
          conversation: (
            <div className="meridian-agent-output">
              {context.paneRegistry.descriptorFor("transcript")?.render({
                kind: "transcript",
                paneId: "try-it",
                sessionStore,
                bridge,
                frameStore,
                uiStateStore: context.uiStateStore,
                draftStore: context.draftStore,
              })}
            </div>
          ),
        })
      )}
    </aside>
  );
}

type Attempt =
  | { readonly step: "start"; readonly clientIdempotencyKey: string; readonly content: string }
  | {
      readonly step: "created";
      readonly message: AgentQueueItemCreateRequest;
      readonly scratch: SessionCreateResponse;
    }
  | {
      readonly step: "send";
      readonly message: AgentQueueItemCreateRequest;
    };
