import { useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import {
  PROJECT_CLONE_REFUSED_CODE,
  type ProjectCloneFolderReadResponse,
} from "@ai-sidekicks/contracts/repo/clone";
import type { PickedFolder } from "#shared/preload-api.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { codeWords, refusalCause } from "#renderer/lib/code-words.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import { REFRESH_DEBOUNCE_MS } from "#renderer/lib/reads/refresh/caps.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { pickFolder, type ProjectDestination } from "#renderer/services/daemon/folder.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectLists } from "#renderer/store/projects/list.js";

/** The picker starts a project. A failed clone's line can send its project back for a retry. */
export interface CloneRepositoryOptions {
  readonly bridge: PlatformBridge;
  readonly projectId?: ProjectId;
  readonly onCloned: (project: ProjectDestination) => void;
}

/** Hold a start key through a lost reply. Only changing the request makes a new key. */
export function useCloneRepository(options: CloneRepositoryOptions): CloneRepository {
  const { bridge, projectId, onCloned } = options;
  const clock = useClock();
  const [input, setInput] = useState<string>();
  const [chosen, setChosen] = useState<PickedFolder>();
  const [isActing, setActing] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal | string>();
  const [started, setStarted] = useState<ProjectId>();
  const [revision, setRevision] = useState(0);
  const key = useRef<string>(undefined);
  const [flight] = useState(() => new GenerationLatch());
  useLayoutEffect(() => () => flight.supersedeAll(), [bridge, projectId, flight]);

  const feed = projectListFeedFor(bridge);
  const projects = useProjectList(feed);
  // A start may reuse an attached project. The feed owns its name, whether it arrived before
  // or after the reply. Never derive a project name from a potentially private address.
  useLayoutEffect(() => {
    if (started === undefined || projects.status !== "served") {
      return;
    }
    const listed = projects.projects.find((entry) => entry.projectId === started);
    if (listed !== undefined) {
      setStarted(undefined);
      onCloned({ projectId: listed.projectId, name: listed.name });
    }
  }, [started, projects, onCloned]);

  // The service and git agree on the destination name. Let typing settle before asking again.
  useEffect(() => {
    if (input === undefined) {
      return;
    }
    const refresh = clock.scheduleTimeout(() => {
      setRevision((value) => value + 1);
    }, REFRESH_DEBOUNCE_MS);
    return () => {
      clock.cancel(refresh);
    };
  }, [clock, input]);
  const target = {
    ...(chosen === undefined ? {} : { parentFolder: chosen.ref }),
    ...(projectId === undefined ? {} : { projectId }),
  };
  const { value: folder } = useSubjectRead<FolderReply, FolderReply | undefined>(
    bridge,
    chosen?.ref ?? projectId,
    (_key, signal) =>
      callDaemon(
        bridge,
        "project.clone.folder.read",
        {
          ...target,
          ...(input ? { url: input } : {}),
        },
        { signal },
      ),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  const preview = folder?.status === "served" ? folder.value : undefined;
  const url = input ?? preview?.retryUrl ?? "";
  const destination =
    url.length === 0 ? preview?.folder : (preview?.destination ?? preview?.folder);
  const isBusy = isActing || started !== undefined;

  async function chooseFolder(): Promise<void> {
    const claim = flight.claim(bridge, "clone");
    if (claim === undefined) {
      return;
    }
    setActing(true);
    try {
      const reply = await pickFolder(bridge);
      claim.settle(() => {
        setActing(false);
        if (reply.status === "refused") {
          setFailure("Couldn't open the folder chooser");
        } else if (reply.value !== null) {
          setInput(url);
          setChosen(reply.value);
          setFailure(undefined);
          key.current = undefined;
        }
      });
    } finally {
      claim.release();
    }
  }

  async function start(): Promise<void> {
    if (isBusy || url.length === 0 || destination === undefined) {
      return;
    }
    const claim = flight.claim(bridge, "clone");
    if (claim === undefined) {
      return;
    }
    setActing(true);
    setFailure(undefined);
    try {
      key.current ??= crypto.randomUUID();
      const reply = await callDaemon(bridge, "project.clone.start", {
        url,
        clientIdempotencyKey: key.current,
        ...target,
      });
      claim.settle(() => {
        setActing(false);
        if (reply.status === "refused") {
          setFailure(reply.refusal);
        } else {
          setStarted(reply.value.projectId);
        }
      });
    } finally {
      claim.release();
    }
  }

  const folderFailed = folder?.status === "refused";
  const listFailed = started !== undefined && projects.status === "failed";
  return {
    url,
    changeUrl: (input) => {
      setInput(input);
      key.current = undefined;
      setFailure(undefined);
    },
    destination,
    isBusy,
    failure: listFailed
      ? "Couldn't load projects"
      : folderFailed
        ? "Couldn't read the clone folder"
        : typeof failure === "string" || failure === undefined
          ? failure
          : startFailure(failure, destination),
    readAgain: listFailed
      ? () => projectLists.reread(feed)
      : folderFailed
        ? () => setRevision((value) => value + 1)
        : undefined,
    chooseFolder: () => {
      void chooseFolder();
    },
    start: () => {
      void start();
    },
  };
}

interface CloneRepository {
  readonly url: string;
  readonly changeUrl: (url: string) => void;
  readonly destination: string | undefined;
  readonly isBusy: boolean;
  readonly failure: string | undefined;
  readonly readAgain: (() => void) | undefined;
  readonly chooseFolder: () => void;
  readonly start: () => void;
}

type FolderReply = DaemonReply<ProjectCloneFolderReadResponse>;

function startFailure(refusal: ExtendedRefusal, destination: string | undefined): string {
  if (
    destination !== undefined &&
    refusal.code === PROJECT_CLONE_REFUSED_CODE &&
    refusal.reason === "destinationNotEmpty"
  ) {
    return `${destination} is already there and is not empty.`;
  }
  const cause =
    refusal.cause ?? refusalCause(refusal.code, refusal.reason, codeWords(refusal.code));
  return `Couldn't clone · ${cause}`;
}
