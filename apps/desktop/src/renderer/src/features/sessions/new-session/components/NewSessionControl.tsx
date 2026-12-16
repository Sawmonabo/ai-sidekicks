import { useState } from "react";

import { AttachConfirm } from "#renderer/components/AttachConfirm/AttachConfirm.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { codeWords, refusalCause } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { projectDestinationOf } from "#renderer/services/daemon/folder.js";
import { useOpenFolder } from "#renderer/services/daemon/hooks/useOpenFolder.js";
import { CloneRepositoryForm } from "../../clone/components/CloneRepositoryForm.js";
import type { NewSessionControlProps } from "../control-contract.js";
import { useNewSessionPick } from "../hooks/useNewSessionPick.js";
import "./NewSessionControl.css";

/** New session opens a picker. The draft's first send creates the session. */
export function NewSessionControl(props: NewSessionControlProps): React.JSX.Element {
  const picker = useNewSessionPick(props.frameStore);
  return (
    <div className="meridian-new-session">
      <button
        ref={picker.openButtonRef}
        type="button"
        className="meridian-new-session__open"
        aria-expanded={picker.isOpen}
        onClick={picker.toggle}
      >
        New session
      </button>
      {picker.isOpen ? <Picker {...props} firstRowRef={picker.firstRowRef} /> : null}
    </div>
  );
}

// Each opening owns its chooser and its answer. Closing drops any outstanding reply.
function Picker(
  props: NewSessionControlProps & { readonly firstRowRef: React.Ref<HTMLButtonElement> },
): React.JSX.Element {
  const { destinations, recentProjects } = props;
  const [isCloning, setCloning] = useState(false);
  const [refusal, setRefusal] = useState<ExtendedRefusal>();
  const folder = useOpenFolder({
    bridge: props.bridge,
    onPicked: () => {
      setRefusal(undefined);
    },
    onOpened: (destination) => {
      if (destination.kind === "project") {
        destinations.openDraft(destination);
      } else if (destination.kind === "session") {
        destinations.openSession(destination.sessionId);
      }
    },
    onRefused: setRefusal,
  });
  const isHeld = isCloning || folder.isBusy || folder.picked !== undefined;
  return (
    <div className="meridian-new-session__picker" role="group" aria-label="New session">
      <button
        ref={props.firstRowRef}
        type="button"
        className="meridian-new-session__row"
        disabled={isHeld}
        onClick={() => {
          destinations.openDraft(undefined);
        }}
      >
        Just chat
        <span className="meridian-new-session__row-detail">no repo</span>
      </button>
      {recentProjects.length > 0 ? (
        <>
          <p className="meridian-new-session__heading">Recent repos</p>
          {recentProjects.map((project) => (
            <button
              key={project.projectId}
              type="button"
              className="meridian-new-session__row"
              disabled={isHeld}
              onClick={() => {
                destinations.openDraft(projectDestinationOf(project));
              }}
            >
              <span className="meridian-new-session__row-title">
                <WireFigure value={project.name} hoverLabel={project.name} truncate />
              </span>
            </button>
          ))}
        </>
      ) : null}
      <p className="meridian-new-session__heading">Elsewhere</p>
      <button
        ref={folder.buttonRef}
        type="button"
        className="meridian-new-session__row"
        aria-disabled={isHeld}
        onClick={isCloning ? undefined : folder.openFolder}
      >
        Open folder…
      </button>
      {folder.picked === undefined ? null : (
        <AttachConfirm
          title={folder.picked.name}
          count={1}
          action="Attach"
          onCancel={folder.cancel}
          onConfirm={folder.confirm}
        />
      )}
      {refusal === undefined ? null : (
        <InlineRefusal
          code="attach-refused"
          detail={`Couldn't attach · ${attachCause(refusal)}`}
          attempt={refusal}
          isQuiet
        />
      )}
      <button
        type="button"
        className="meridian-new-session__row"
        hidden={isCloning}
        disabled={isHeld}
        onClick={() => {
          setRefusal(undefined);
          setCloning(true);
        }}
      >
        Clone repository…
      </button>
      {isCloning ? (
        <CloneRepositoryForm
          bridge={props.bridge}
          onCloned={destinations.openClone}
          onCancel={() => {
            setCloning(false);
          }}
        />
      ) : null}
    </div>
  );
}

function attachCause(refusal: ExtendedRefusal): string {
  const { code, reason, cause } = refusal;
  return refusalCause(code, reason, codeWords(code), cause);
}
