import { useLayoutEffect, useRef, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import {
  inspectorRequests,
  type InspectorSection,
} from "#renderer/services/daemon/session/inspector.js";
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
}: {
  readonly session: SessionStore;
  readonly frameStore: WindowStore;
}): React.JSX.Element | null {
  const bridge = usePlatformBridge();
  const isWorkflow = useSessionStore(session, (state) => state.workflowDefinitionId !== undefined);
  if (isWorkflow) return null;
  const id = { sessionId: heldIdAsWireId<SessionId>(session.sessionId) };
  return (
    <>
      <Section session={session} section="memory" label="Memory">
        <SectionRead
          section="memory"
          session={session}
          load={(signal) => callDaemon(bridge, "session.memory.read", id, { signal })}
        >
          {({ value, fileRefs }) => (
            <MemorySection session={session} memory={value} fileRefs={fileRefs} />
          )}
        </SectionRead>
      </Section>
      <Section session={session} section="hooks" label="Hooks">
        <SectionRead
          section="hooks"
          session={session}
          load={(signal) => callDaemon(bridge, "session.hook.list", id, { signal })}
        >
          {({ value, fileRefs }) => <HookListing listing={value} fileRefs={fileRefs} />}
        </SectionRead>
      </Section>
      <Section session={session} section="rules" label="Rules">
        <SectionRead
          section="rules"
          session={session}
          load={(signal) => callDaemon(bridge, "approval.rule.list", id, { signal })}
        >
          {({ value }, refresh) => (
            <RulesSection rules={value.rules} refresh={refresh} frameStore={frameStore} />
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
  const heading = useRef<HTMLButtonElement>(null);
  const requests = inspectorRequests(session);
  useLayoutEffect(() => {
    const show = (target: InspectorSection): void => {
      if (target !== section) return;
      requests.pending = undefined;
      setOpen(true);
      heading.current?.focus();
      heading.current?.scrollIntoView?.({ block: "nearest" });
    };
    if (requests.pending !== undefined) show(requests.pending);
    return requests.opened.subscribe(show);
  }, [section, requests]);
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
