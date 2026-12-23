import "./RunArtifactTabs.css";

import { Tabs } from "@base-ui/react/tabs";

import { WorkflowCommandsVisibleContext } from "#renderer/features/workflows/command-target.js";
import { ArtifactContents } from "#renderer/features/workflows/components/ArtifactViewer/ArtifactContents.js";
import { ActionButton } from "#renderer/features/workflows/components/ActionButton.js";
import { WorkflowRefusal } from "#renderer/features/workflows/components/WorkflowRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { GRAPH_TAB, type RunArtifacts } from "../hooks/useRunArtifacts.js";

/** Keep the graph and its step panel in place while reading a stored execution in another tab. */
export function RunArtifactTabs(props: {
  readonly bridge: PlatformBridge;
  readonly artifacts: RunArtifacts;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { tabs, selected, select, close, retry, selectedTabRef, tabsRef } = props.artifacts;
  const clock = useClock();
  return (
    <Tabs.Root
      className="meridian-workflow-artifacts"
      value={selected}
      onValueChange={select}
      tabIndex={-1}
      ref={tabsRef}
    >
      {tabs.length > 0 && (
        <Tabs.List className="meridian-workflow-artifacts__tabs" aria-label="Run and artifacts">
          <Tabs.Tab value={GRAPH_TAB} ref={selected === GRAPH_TAB ? selectedTabRef : null}>
            Run graph
          </Tabs.Tab>
          {tabs.map((tab) => (
            <Tabs.Tab
              key={tab.key}
              value={tab.key}
              ref={selected === tab.key ? selectedTabRef : null}
            >
              {tab.label}
            </Tabs.Tab>
          ))}
        </Tabs.List>
      )}
      <Tabs.Panel
        className="meridian-workflow-artifacts__panel"
        value={GRAPH_TAB}
        keepMounted
        role={tabs.length === 0 ? "group" : "tabpanel"}
        tabIndex={-1}
      >
        <WorkflowCommandsVisibleContext value={selected === GRAPH_TAB}>
          {props.children}
        </WorkflowCommandsVisibleContext>
      </Tabs.Panel>
      {tabs.map((tab) => (
        <Tabs.Panel
          key={tab.key}
          value={tab.key}
          keepMounted
          className="meridian-workflow-artifacts__panel"
        >
          <div className="meridian-workflow-artifacts__heading">
            <h3>{tab.label}</h3>
            <ActionButton onClick={close}>Close artifact</ActionButton>
          </div>
          {tab.reply === undefined ? (
            selected === tab.key && (
              <LoadingNotice clock={clock} placement="block" title="Opening artifact…" />
            )
          ) : tab.reply.status === "refused" ? (
            <WorkflowRefusal
              action="open artifact"
              refusal={tab.reply.refusal}
              onTryAgain={() => retry(tab)}
            />
          ) : (
            <ArtifactContents
              active={selected === tab.key}
              label={tab.label}
              bridge={props.bridge}
              artifactId={tab.reply.value.artifactId}
            />
          )}
        </Tabs.Panel>
      ))}
    </Tabs.Root>
  );
}
