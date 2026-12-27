import { useRef, useState } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import { useFolderPicker } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { folderPathInput, type FolderSelection } from "#renderer/services/daemon/folder.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import {
  useDraftProviderFailure,
  useProviderSections,
} from "#renderer/store/providers/hooks/useProviderSections.js";
import { PluginRefusal } from "../components/PluginRefusal.js";

/** A repository address and a folder chosen on the machine are separate choices. */
export function AddMarketplace({
  terminals,
  onSettled,
  onCancel,
}: {
  readonly terminals: ReadonlyMap<ProviderId, string>;
  readonly onSettled: (provider: ProviderId, name: string | undefined) => void;
  readonly onCancel: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const picker = useFolderPicker(bridge);
  const sections = useProviderSections();
  const paused = useDraftProviderFailure() !== undefined;
  const [provider, setProvider] = useState(sections[0]?.provider);
  const address = useRef<HTMLInputElement>(null);
  const [hasAddress, setHasAddress] = useState(false);
  const [folder, setFolder] = useState<FolderSelection>();
  const [pending, setPending] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  const [reviewed, setReviewed] = useState<string>();
  const terminal =
    !paused && provider && sections.some((section) => section.provider === provider)
      ? terminals.get(provider)
      : undefined;
  const changed = reviewed !== undefined && terminal !== undefined && reviewed !== terminal;
  const canAdd =
    provider !== undefined &&
    terminal !== undefined &&
    !changed &&
    !pending &&
    (folder !== undefined || hasAddress);
  const confirmation = useInlineConfirm(() => {
    if (!pending) onCancel();
  });

  async function chooseFolder(): Promise<void> {
    if (pending || !terminal) return;
    setFailure(undefined);
    setPending(true);
    const chosen = await picker.pick();
    setPending(false);
    if (chosen.status === "refused") setFailure(chosen.refusal);
    else if (chosen.value !== null) {
      setReviewed(terminal);
      setFolder(chosen.value);
      setHasAddress(false);
    }
  }

  async function add(): Promise<void> {
    if (!canAdd) return;
    setPending(true);
    setFailure(undefined);
    setHasAddress(false);
    const reply = await callDaemon(bridge, "plugin.marketplace.add", {
      provider,
      terminal,
      source: folder
        ? { kind: "folder", folderPath: folderPathInput(folder) }
        : { kind: "repository", address: takeWriteOnlyValue(address.current).trim() },
    });
    setPending(false);
    if (reply.status === "refused") setFailure(reply.refusal);
    onSettled(provider, reply.status === "served" ? reply.value.name : undefined);
  }

  return (
    <div {...confirmation} className="meridian-plugins__marketplace">
      <p className="meridian-plugins__note">
        This adds the marketplace to the provider in the terminal and on all its accounts in
        Sidekicks.
      </p>
      <form
        className="meridian-plugins__form"
        aria-label="Add a marketplace"
        onSubmit={(event) => {
          event.preventDefault();
          void add();
        }}
      >
        <div className="meridian-plugins__actions">
          <select
            aria-label="Provider"
            className="meridian-form__input"
            value={provider}
            disabled={pending || paused}
            onChange={(event) => {
              setFailure(undefined);
              const selected = sections.find(
                (option) => option.provider === event.currentTarget.value,
              )?.provider;
              setProvider(selected);
              setReviewed(selected && terminals.get(selected));
            }}
          >
            {sections.map(({ provider, name }) => (
              <option key={provider} value={provider}>
                {name}
              </option>
            ))}
          </select>
          {folder ? (
            <>
              <code className="meridian-plugins__address">{folder.name}</code>
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={pending}
                onClick={() => {
                  setFolder(undefined);
                  setFailure(undefined);
                }}
              >
                Use a repository
              </button>
            </>
          ) : (
            <input
              className="meridian-form__input meridian-form__input--wire meridian-plugins__address"
              type="text"
              aria-label="Repository address"
              placeholder="Repository address"
              ref={address}
              autoComplete="off"
              spellCheck={false}
              disabled={pending || !terminal}
              required
              onChange={(event) => {
                setReviewed(terminal);
                setHasAddress(event.currentTarget.value.trim() !== "");
              }}
            />
          )}
          <button
            type="button"
            className="meridian-link-button"
            disabled={pending || !terminal}
            onClick={() => void chooseFolder()}
          >
            {folder ? "Change folder" : "Choose folder"}
          </button>
        </div>
        <div className="meridian-plugins__actions">
          <button
            type="button"
            className="meridian-action-button meridian-action-button--compact meridian-action-button--outline"
            disabled={pending}
            onClick={onCancel}
          >
            Cancel
          </button>
          <button
            type="submit"
            className={`meridian-action-button meridian-action-button--compact ${
              canAdd ? "meridian-accent-fill" : "meridian-action-button--raised"
            }`}
            disabled={!canAdd}
          >
            Add
          </button>
        </div>
      </form>
      {changed && (
        <p className="meridian-plugins__note">
          The terminal installation changed. Choose the folder or enter the address again.
        </p>
      )}
      {!terminal && (
        <p className="meridian-plugins__note">
          Add is available when the terminal installation loads.
        </p>
      )}
      {failure && <PluginRefusal refusal={failure} />}
    </div>
  );
}
