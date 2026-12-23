import { useState } from "react";

import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import { BasePicker as BranchMenu } from "#renderer/components/BasePicker/BasePicker.js";
import { useBranchList } from "#renderer/services/daemon/hooks/useBranchList.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Compare against any listed branch, including one checked out in another tree. */
export function BasePicker({
  base,
  bridge,
  repoMountId,
  change,
}: {
  readonly base: string;
  readonly bridge: PlatformBridge;
  readonly repoMountId: RepoMountId;
  readonly change: (base: string) => void;
}): React.JSX.Element {
  // Review and the ship form can both be visible. Read only for the picker being used.
  const [open, setOpen] = useState(false);
  const branches = useBranchList(bridge, open ? repoMountId : undefined);
  return <BranchMenu base={base} change={change} onOpenChange={setOpen} {...branches} />;
}
