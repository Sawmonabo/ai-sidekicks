import { useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { payerWords, readPayer } from "#renderer/lib/provider-accounts/listing.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { workflowSession } from "#renderer/registries/workflows.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProviderAccountRead } from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead, sessionAgentLists } from "#renderer/store/agents/list.js";
import { canUseProjectFolder, projectLists } from "#renderer/store/projects/list.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerSectionOf } from "#renderer/store/providers/name.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { selectSessionShape } from "#renderer/store/session/selectors.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { ArtifactsSection } from "../artifacts/components/ArtifactsSection.js";
import { CostSection } from "../cost/CostSection.js";
import { useInspectedWorkspace } from "../hooks/useInspectedWorkspace.js";
import { ChangesSection } from "./ChangesSection.js";
import { ContextSection } from "./ContextSection.js";
import { InspectedEntity } from "./InspectedEntity.js";
import { ProviderInspection } from "./ProviderInspection.js";
import { RelatedSection } from "./RelatedSection.js";
import { SessionActions } from "./SessionActions.js";
import { SessionSnapshots } from "./SessionSnapshots.js";
import { SessionWebhooks } from "./SessionWebhooks.js";
import "./InspectorPaneBody.css";

/** An Inspector needs an open session to identify both its workspace and its live lead. */
export function InspectorPaneBody({
  context,
}: {
  readonly context: PaneContextOf<"inspector">;
}): React.JSX.Element {
  if (context.sessionStore === undefined) {
    return (
      <Nothing
        kind="not-checked"
        placement="block"
        title="This pane was opened outside a session"
        detail="Open a session to inspect its details."
      />
    );
  }
  return (
    <SessionDetails
      key={context.sessionStore.sessionId}
      context={context}
      session={context.sessionStore}
    />
  );
}

function SessionDetails({
  context,
  session,
}: {
  readonly context: PaneContextOf<"inspector">;
  readonly session: SessionStore;
}): React.JSX.Element {
  const { bridge, frameStore, entity } = context;
  const clock = useClock();
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const directory = sessionDirectoryFeedFor(bridge);
  const projects = projectListFeedFor(bridge);
  const { session: listing, project } = useSessionProject(directory, projects, sessionId);
  const canContinue = (): boolean => {
    const sessions = sessionDirectoryFeeds.stateOf(directory);
    const currentProjects = projectLists.stateOf(projects);
    return (
      sessionDirectoryFeeds.isCurrent(directory, sessions) &&
      listedSessionOf(sessions, sessionId) === listing &&
      currentProjects.status === "served" &&
      currentProjects.isCurrent?.() !== false &&
      project !== undefined &&
      currentProjects.projects.includes(project) &&
      canUseProjectFolder(project)
    );
  };
  const shape = useSessionStore(session, selectSessionShape) ?? listing?.shape;
  const repository = useInspectedWorkspace(session);
  const checkout = repository.state.kind === "loaded" ? repository.state.value : undefined;
  const providers = useProviderSections();
  const feed = agentListFeedFor(bridge);
  const agents = useSessionAgentList(feed, sessionId);
  const lead = findSessionLead(agents);
  const binding = lead?.binding;
  const registry = useProviderAccountRead(bridge, clock);
  const accounts = registry.state.kind === "loaded" ? registry.state.value : undefined;
  const provider = binding?.providerName;
  const section = provider === undefined ? undefined : providerSectionOf(providers, provider);
  const settings = (lead?.observedOptions ?? []).flatMap(({ id, isAvailable, value }) => {
    if (!isAvailable || typeof value !== "boolean") return [];
    // The row names the setting. Only the live conversation can supply its value.
    const row = section?.rows.find((entry) => entry.kind === "setting" && entry.id === id);
    return row ? [{ id, label: row.label, enabled: value }] : [];
  });
  const accountId =
    binding?.providerAccountId ??
    accounts?.readiness.find((entry) => entry.provider === provider)?.resolvedAccountId;
  const account = accounts?.accounts.find((row) => row.accountId === accountId);
  const accountName =
    accountId === undefined
      ? undefined
      : payerWords(readPayer(accounts?.accounts, providers, accountId));
  const [attaching, setAttaching] = useState(false);
  const Convert = findComposerRenderers()?.convert;
  const WorkflowSession = workflowSession.renderer();
  if (!WorkflowSession) throw new Error("No workflow activity view is registered for this window.");
  if (!shape) return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  const isChat = shape === "chat";
  const attach = isChat ? (
    <button
      type="button"
      className="meridian-clickable-word"
      aria-expanded={attaching}
      disabled={Convert === undefined}
      onClick={() => setAttaching(!attaching)}
    >
      Attach a repo
    </button>
  ) : null;
  const conversion =
    isChat && attaching && Convert ? (
      <Convert bridge={bridge} sessionId={sessionId} onClose={() => setAttaching(false)} />
    ) : null;
  const workspaceKey = structuralKey([
    shape,
    checkout?.workspace.id ?? "",
    checkout?.workspace.fsRoot ?? "",
    checkout?.workspace.state ?? "",
  ]);
  const current = checkout ? { kind: "workspace" as const, id: checkout.workspace.id } : entity;
  return (
    <div className="meridian-inspector">
      <InspectedEntity
        session={session}
        attach={attach}
        conversion={conversion}
        repository={repository}
        projectName={project?.name}
        muted={listing?.muted}
        providerName={section?.name}
        settings={settings}
        accountName={accountName}
      />
      {agents.status === "failed" ? (
        <InlineRefusal
          isQuiet
          code={agents.refusal.code}
          detail={refusedActWords("load sidekicks", agents.refusal)}
          onTryAgain={
            agents.retryStanding === "spent"
              ? () => sessionAgentLists.reopen(feed, sessionId)
              : undefined
          }
        />
      ) : null}
      {registry.failure && <InlineRefusal {...registry.failure} />}
      <RelatedSection sessionId={sessionId} />
      <SessionWebhooks
        key={sessionId}
        session={session}
        sessionId={sessionId}
        authorityKey={structuralKey([
          lead?.agentId ?? "",
          provider ?? "",
          accountId ?? "",
          String(account?.credentialGeneration ?? ""),
          account?.healthState ?? "",
          listing?.state ?? "",
          listing?.historyDamage?.state ?? "",
        ])}
      />
      <ProviderInspection
        session={session}
        providerName={section?.name}
        workspaceKey={workspaceKey}
        providerKey={structuralKey([
          workspaceKey,
          lead?.agentId ?? "",
          provider ?? "",
          binding?.providerAccountId ?? "",
          accountId ?? "",
        ])}
        frameStore={frameStore}
        isWorking={listing?.activity === "running" || listing?.activity === "waiting"}
      />
      <CostSection
        session={session}
        checkoutId={current.id}
        requests={frameStore.paneOpenRequests}
        registry={accounts}
      />
      <ContextSection session={session} providerName={section?.name} />
      {!isChat ? <ChangesSection session={session} frameStore={frameStore} /> : null}
      <ArtifactsSection session={session} isChat={isChat} frameStore={frameStore} />
      {checkout ? (
        <WorkflowSession
          key={checkout.workspace.fsRoot}
          frameStore={frameStore}
          activity={{ kind: "inspector", workspaceId: checkout.workspace.id }}
        />
      ) : null}
      {!isChat ? <SessionSnapshots session={session} /> : null}
      <SessionActions
        canContinue={canContinue}
        resumeBindingId={
          !isChat && listing?.shape === "project" && canContinue()
            ? listing.terminalBindingId
            : undefined
        }
        sessionId={sessionId}
        frameStore={frameStore}
        attach={attach}
        folder={checkout?.folder}
      />
    </div>
  );
}
