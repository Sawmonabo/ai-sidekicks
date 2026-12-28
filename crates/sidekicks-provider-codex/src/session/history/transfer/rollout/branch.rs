//! A parent can revert after a helper forked. Its selected rollout no longer
//! necessarily contains the child's inherited prefix. Keep just the bounded
//! inherited range as an older physical rollout of the same parent.

use std::collections::BTreeMap;
use std::io;

use serde_json::Value;
use sidekicks_provider::driver::import::transfer::{NativeHistory, NativeStage, PreparedHistory};
use uuid::Uuid;

use super::{Cut, Output, References, Restrictions, Segment, invalid, keep, rollout_path};
use crate::auth_status::AccountScope;

pub(super) fn require_ancestor(
    parents: &BTreeMap<Uuid, Option<Uuid>>,
    mut child: Uuid,
    ancestor: Uuid,
) -> io::Result<()> {
    while child != ancestor {
        child = parents.get(&child).copied().flatten().ok_or_else(invalid)?;
    }
    Ok(())
}

pub(in super::super) fn count(root: &NativeStage, files: usize) -> io::Result<usize> {
    let mut count = 0;
    for index in 0..files {
        root.check_cancel()?;
        let segment = Segment::new(NativeHistory::read_file(root, index)?, false, None);
        let first = segment.header()?;
        let meta: Value = serde_json::from_str(first.payload.get())?;
        if !meta["transfer_prefix"].is_null() {
            count += 1;
        }
    }
    Ok(count)
}

pub(super) fn length(root: &NativeStage, segments: &[Segment]) -> io::Result<u64> {
    let mut ordinal = 1;
    for segment in segments {
        segment.visit(|line| {
            root.check_cancel()?;
            if keep(&line)? {
                ordinal += 1;
            }
            Ok(true)
        })?;
    }
    Ok(ordinal)
}

pub(super) struct Prefix<'a> {
    pub parent: (usize, Uuid, bool),
    pub rollout: Uuid,
    pub segment: &'a Segment,
    pub scope: &'a AccountScope,
    pub working: &'a str,
}

impl Prefix<'_> {
    pub(super) fn stage(
        self,
        root: &NativeStage,
        prepared: &mut PreparedHistory,
        references: &mut References<'_>,
    ) -> io::Result<Cut> {
        let (index, owner, archived) = self.parent;
        let selected = Segment::new(prepared.staged_file(root, index)?, false, None);
        let mut header = selected.header()?;
        let mut meta: Value = serde_json::from_str(header.payload.get())?;
        let child: Value = serde_json::from_str(self.segment.header()?.payload.get())?;
        let end = child["transfer_prefix"]
            .as_u64()
            .filter(|end| *end > 0)
            .ok_or_else(invalid)?;
        if self.segment.start != Some(0) || meta["id"] != owner.to_string() {
            return Err(invalid());
        }
        // This branch is complete in itself. Do not follow the parent's current
        // base or accidentally inherit any records beyond the physical bookmark.
        let fields = meta.as_object_mut().ok_or_else(invalid)?;
        fields.remove("history_base");
        fields.remove("subagent_history_start_ordinal");
        fields.remove("forked_from_ordinal_exclusive");
        let restrictions: Restrictions = serde_json::from_value(child["transfer_scope"].clone())?;
        restrictions.restore(&mut meta, self.scope)?;
        header.payload = serde_json::value::to_raw_value(&meta)?;
        header.ordinal = Some(0);
        let mut bytes = 0;
        prepared.stage(
            root,
            rollout_path(owner, Some(self.rollout), archived)?,
            |writer| {
                let mut output = Output {
                    writer,
                    bytes: 0,
                    ordinal: 0,
                };
                output.append(header)?;
                self.segment.visit(|mut line| {
                    root.check_cancel()?;
                    let ordinal = line.ordinal.ok_or_else(invalid)?;
                    if ordinal >= end {
                        return Ok(false);
                    }
                    if ordinal != 0 {
                        if line.images.is_some() || !keep(&line)? {
                            return Err(invalid());
                        }
                        line.clean(Some(self.working), references)?;
                        output.append(line)?;
                    }
                    Ok(true)
                })?;
                if output.ordinal != end {
                    return Err(invalid());
                }
                bytes = output.bytes;
                Ok(())
            },
        )?;
        Ok(Cut {
            thread_id: self.rollout,
            end_ordinal_exclusive: end,
            end_byte_offset: bytes,
        })
    }
}
