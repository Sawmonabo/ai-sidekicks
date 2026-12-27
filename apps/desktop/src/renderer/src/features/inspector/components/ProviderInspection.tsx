import { useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { InspectorSection } from "#renderer/store/window/pane-open-requests.js";
import { useInspectorHeading } from "../hooks/useInspectorHeading.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { RulesSection } from "../rules/components/RulesSection.js";
import { MemorySection } from "./MemorySection.js";
import { HookListing } from "./HookListing.js";
import { SectionRead } from "./SectionRead.js";

import "./ProviderInspection.css";

/** Mount only the open provider sections, including one requested before the pane loaded. */
export function ProviderInspection({
  session,
  frameStore,
  providerName,
  providerKey,
  workspaceKey,
  isWorking,
}: {
  readonly session: SessionStore;
  readonly frameStore: WindowStore;
  readonly providerName: string | undefined;
  readonly providerKey: string;
  readonly workspaceKey: string;
  readonly isWorking: boolean;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const isWorkflow = useSessionStore(session, (state) => state.workflowDefinitionId !== undefined);
  if (isWorkflow) return null;
  const id = { sessionId: heldIdAsWireId<SessionId>(session.sessionId) };
  // Retire reads and their file tokens on a change of owner without collapsing the headings.
  return (
    <>
      <Section session={session} section="memory" label="Memory">
        <SectionRead
          key={providerKey}
          section="memory"
          session={session}
          load={(signal) => callDaemon(bridge, "session.memory.read", id, { signal })}
        >
          {(reply) => (
            <MemorySection
              session={session}
              providerName={providerName}
              memory={reply?.value}
              fileRefs={reply?.fileRefs}
              isWorking={isWorking}
            />
          )}
        </SectionRead>
      </Section>
      <Section session={session} section="hooks" label="Hooks">
        <SectionRead
          key={providerKey}
          section="hooks"
          session={session}
          load={(signal) => callDaemon(bridge, "session.hook.list", id, { signal })}
        >
          {({ value, fileRefs }) => <HookListing listing={value} fileRefs={fileRefs} />}
        </SectionRead>
      </Section>
      <Section session={session} section="rules" label="Rules">
        <SectionRead
          key={workspaceKey}
          section="rules"
          session={session}
          load={(signal) => callDaemon(bridge, "approval.rule.list", id, { signal })}
        >
          {({ value }, refresh) => (
            <RulesSection
              session={session}
              rules={value.rules}
              refresh={refresh}
              frameStore={frameStore}
            />
          )}
        </SectionRead>
      </Section>
    </>
  );
}

interface SectionProps {
  readonly label: string;
  readonly section: InspectorSection;
  readonly session: SessionStore;
  readonly children: React.ReactNode;
}

function Section({ section, label, session, children }: SectionProps): React.JSX.Element {
  const [open, setOpen] = useState(false);
  const heading = useInspectorHeading<HTMLButtonElement>(session, section, setOpen);
  return (
    <section className="meridian-inspection">
      <button
        ref={heading}
        type="button"
        className="meridian-disclosure-trigger"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        {label}
      </button>
      {open ? children : null}
    </section>
  );
}
