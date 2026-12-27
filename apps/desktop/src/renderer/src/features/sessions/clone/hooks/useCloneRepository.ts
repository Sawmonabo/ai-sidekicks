import { useEffect, useLayoutEffect, useMemo, useState } from "react";
import type { ProjectCloneFolderReadResponse } from "@ai-sidekicks/contracts/repo/clone";
import {
  useFolderPicker,
  type FolderRequest,
} from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { placedPath } from "#renderer/lib/place.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { MemoizedLoad } from "#renderer/lib/memoized-load.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import { REFRESH_DEBOUNCE_MS } from "#renderer/lib/reads/refresh/caps.js";
import { folderPathInput, type FolderSelection } from "#renderer/services/daemon/folder.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { UnsettledClone, type CloneSubmission } from "../submit.js";

/** A failed clone reuses its project and session unless Git resolves a different origin. */
export interface CloneRepositoryOptions extends Pick<
  CloneSubmission,
  "bridge" | "frameStore" | "projectId" | "onCloned"
> {
  readonly onClose: () => void;
}

/** Share one folder read between preview and submit, keyed by the exact address and parent. */
export function useCloneRepository(options: CloneRepositoryOptions): CloneRepository {
  const { bridge, projectId } = options;
  const clock = useClock();
  const [input, setInput] = useState<string>();
  const picker = useFolderPicker(bridge, "clone");
  const [chosen, setChosen] = useState<FolderSelection>();
  const [isBusy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [revision, setRevision] = useState(0);
  const [clone] = useState(() => new UnsettledClone());
  const [flight] = useState(() => new GenerationLatch());
  useLayoutEffect(
    () => () => {
      flight.supersedeAll();
      clone.leave();
    },
    [bridge, projectId, flight, clone],
  );

  const preview = useMemo(
    () =>
      new MemoizedLoad(() =>
        callDaemon(bridge, "project.clone.folder.read", {
          ...(projectId === undefined ? {} : { projectId }),
          ...(chosen === undefined ? {} : { parentFolder: folderPathInput(chosen) }),
          ...(input ? { url: input } : {}),
        }),
      ),
    [bridge, projectId, chosen, input, revision],
  );
  const { value: folder, publish } = useSubjectScopedState<FolderReply | undefined>(
    preview,
    undefined,
    () => undefined,
  );
  useEffect(() => {
    const read = () => {
      void preview.load().then(publish);
    };
    if (input === undefined) {
      read();
      return;
    }
    const refresh = clock.scheduleTimeout(read, REFRESH_DEBOUNCE_MS);
    return () => {
      clock.cancel(refresh);
    };
  }, [clock, input, preview, publish]);
  const current = folder?.status === "served" ? folder.value : undefined;
  const url = input ?? current?.retryUrl ?? "";

  async function chooseFolder(): Promise<void> {
    const claim = flight.claim(bridge, "clone");
    if (claim === undefined) {
      return;
    }
    setBusy(true);
    try {
      const reply = await picker.pick();
      claim.settle(() => {
        setBusy(false);
        if (reply.status === "refused") {
          setFailure("Couldn't open the folder chooser");
        } else if (reply.value !== null) {
          setInput(url);
          setChosen(reply.value);
          setFailure(undefined);
        }
      });
    } finally {
      claim.release();
    }
  }

  async function start(): Promise<void> {
    if (isBusy || url.length === 0) {
      return;
    }
    const claim = flight.claim(bridge, "clone");
    if (claim === undefined) {
      return;
    }
    setBusy(true);
    setFailure(undefined);
    try {
      const folderRead = preview.load();
      void folderRead.then(publish);
      const reason = await clone.submit({
        ...options,
        url,
        preview: folderRead,
        isCurrent: () => claim.isCurrent,
      });
      claim.settle(() => {
        setBusy(false);
        setFailure(reason);
        if (reason === undefined) {
          options.onClose();
        }
      });
    } finally {
      claim.release();
    }
  }

  const destination =
    url.length === 0 ? current?.folder : (current?.destination ?? current?.folder);
  const folderFailed = folder?.status === "refused";
  return {
    url,
    changeUrl: (input) => {
      setInput(input);
      setFailure(undefined);
    },
    request: picker.request,
    destination: destination === undefined ? undefined : placedPath(destination, current?.place),
    isBusy,
    failure: folderFailed ? "Couldn't read the clone folder" : failure,
    readAgain: folderFailed
      ? () => {
          setFailure(undefined);
          setRevision((value) => value + 1);
        }
      : undefined,
    chooseFolder: () => {
      void chooseFolder();
    },
    start: () => {
      void start();
    },
    cancel: () => {
      clone.cancel();
      flight.supersedeAll();
      options.onClose();
    },
  };
}

interface CloneRepository {
  readonly request: FolderRequest | undefined;
  readonly url: string;
  readonly changeUrl: (url: string) => void;
  readonly destination: string | undefined;
  readonly isBusy: boolean;
  readonly failure: string | undefined;
  readonly readAgain: (() => void) | undefined;
  readonly chooseFolder: () => void;
  readonly start: () => void;
  readonly cancel: () => void;
}

type FolderReply = DaemonReply<ProjectCloneFolderReadResponse>;
