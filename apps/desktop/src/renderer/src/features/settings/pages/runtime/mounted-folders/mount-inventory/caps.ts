// The settings feature's bound: how many mount reads an inventory has in flight at once.

/**
 * Mount reads a settings inventory has in flight at once; every mount is read, this many at a
 * time.
 *
 * The inventory costs one workspace-list call plus one mount read per distinct mount. Twenty-four
 * is far above any session a person assembles by hand, so a usual session's mounts are all asked
 * for together, and a larger one never puts more than this many calls on the service at once.
 */
export const MOUNT_INVENTORY_READ_CAP = 24;
