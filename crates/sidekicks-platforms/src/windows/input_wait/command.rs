//! The live command and the processes this wrapper may observe on its attached console.

use std::collections::{HashMap, HashSet};
use std::io::{self, ErrorKind};
use std::os::windows::io::BorrowedHandle;
use std::time::Duration;

use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, TOKEN_MANDATORY_LABEL, TokenIntegrityLevel,
};

use crate::ParentProcess;
use crate::windows::caller_process::{
    pin_process_for_inspection, read_parent_process, read_program_path,
};
use crate::windows::file_facts::file_facts;
use crate::windows::pinned_process::{PinnedProcess, current_process};
use crate::windows::process_start::read_parent_id;
use crate::windows::process_user::{ProcessUser, read_token_information};

pub(super) struct OwnedCommand {
    anchor: PinnedProcess,
    wrapper: PinnedProcess,
    user: ProcessUser,
    integrity: u32,
}

impl OwnedCommand {
    pub(super) fn open(pid: u32) -> io::Result<Self> {
        let helper = pin(std::process::id())?;
        if pid == helper.id() {
            return Err(scope_error());
        }
        let ParentProcess::Pinned(wrapper) = read_parent_process(&helper)? else {
            return Err(scope_error());
        };
        let user = ProcessUser::of_this_process()?;
        let integrity = read_integrity_level(current_process())?;
        let wrapper_path = read_program_path(&wrapper)?.ok_or_else(scope_error)?;
        let helper_path = std::env::current_exe()?;
        if (wrapper_path != helper_path
            && file_facts(&wrapper_path)?.identity != file_facts(&helper_path)?.identity)
            || !ProcessUser::of_process_id(wrapper.id())?.has_sid(user.sid())
            || read_integrity_level(wrapper.handle())? != integrity
        {
            return Err(scope_error());
        }
        let anchor = pin(pid)?;
        let wrapper_record = wrapper.record()?.ok_or_else(scope_error)?;
        let anchor_record = anchor.record()?.ok_or_else(scope_error)?;
        if read_parent_id(&anchor)? != Some(wrapper.id())
            || wrapper_record.start >= anchor_record.start
        {
            return Err(scope_error());
        }
        let command = Self {
            anchor,
            wrapper,
            user,
            integrity,
        };
        command.check_access(&command.anchor)?;
        Ok(command)
    }

    pub(super) fn id(&self) -> u32 {
        self.anchor.id()
    }

    pub(super) fn check_liveness(&self) -> io::Result<()> {
        if self.wrapper.wait_for_exit(Duration::ZERO)?
            || self.anchor.wait_for_exit(Duration::ZERO)?
        {
            return Err(scope_error());
        }
        Ok(())
    }

    pub(super) fn pin_members(&self, process_ids: Vec<u32>) -> io::Result<Vec<PinnedProcess>> {
        if !process_ids.contains(&self.anchor.id()) {
            return Err(scope_error());
        }
        let mut members = vec![self.anchor.clone()];
        let mut parents = HashMap::new();
        for pid in process_ids
            .into_iter()
            .filter(|pid| *pid != self.anchor.id())
        {
            // Read only the identity of processes already attached to the same console. Neither
            // their handles nor threads are observed until their command ancestry is verified.
            let member = pin(pid)?;
            let parent = read_parent_id(&member)?.ok_or_else(scope_error)?;
            let start = member.record()?.ok_or_else(scope_error)?.start;
            parents.insert(pid, (parent, start));
            members.push(member);
        }
        if !parents.is_empty() {
            let anchor = self.anchor.record()?.ok_or_else(scope_error)?;
            check_descendants(&parents, anchor.id, anchor.start)?;
        }
        Ok(members)
    }

    /// The shell mode's one child, then the console branches it started for this command.
    /// A new child of an older background program belongs to that background program.
    pub(super) fn shell_members(
        &self,
        members: &[PinnedProcess],
        started: u64,
        requested: u64,
    ) -> io::Result<Vec<PinnedProcess>> {
        let mut children = Vec::new();
        let mut shell = None;
        for member in &members[1..] {
            let parent = read_parent_id(member)?.ok_or_else(scope_error)?;
            if parent == self.anchor.id() {
                if shell.replace(member).is_some() {
                    return Err(scope_error());
                }
            } else {
                let created = member.record()?.ok_or_else(scope_error)?.start;
                if (started..=requested).contains(&created) {
                    children.push((created, parent, member));
                }
            }
        }
        let shell = shell.ok_or_else(scope_error)?;
        let mut foreground = vec![shell.clone()];
        let mut parents = HashSet::from([shell.id()]);
        // pin_members established strict creation order along each branch.
        children.sort_unstable_by_key(|&(created, _, _)| created);
        for (_, parent, child) in children {
            if parents.contains(&parent) {
                parents.insert(child.id());
                foreground.push(child.clone());
            }
        }
        Ok(foreground)
    }

    pub(super) fn check_members(members: &[PinnedProcess], process_ids: &[u32]) -> io::Result<()> {
        if members.len() != process_ids.len() {
            return Err(scope_error());
        }
        for member in members {
            if !process_ids.contains(&member.id()) || member.wait_for_exit(Duration::ZERO)? {
                return Err(scope_error());
            }
        }
        Ok(())
    }

    pub(super) fn check_access(&self, member: &PinnedProcess) -> io::Result<()> {
        if !ProcessUser::of_process_id(member.id())?.has_sid(self.user.sid())
            || read_integrity_level(member.handle())? > self.integrity
        {
            return Err(scope_error());
        }
        Ok(())
    }
}

fn pin(id: u32) -> io::Result<PinnedProcess> {
    pin_process_for_inspection(id)?.ok_or_else(scope_error)
}

fn check_descendants(
    parents: &HashMap<u32, (u32, u64)>,
    anchor: u32,
    start: u64,
) -> io::Result<()> {
    for &(mut parent, mut child_start) in parents.values() {
        while parent != anchor {
            let &(ancestor, parent_start) = parents.get(&parent).ok_or_else(scope_error)?;
            // A reused parent id could name a newer process. Strict ordering also ends cycles.
            if parent_start >= child_start {
                return Err(scope_error());
            }
            parent = ancestor;
            child_start = parent_start;
        }
        if start >= child_start {
            return Err(scope_error());
        }
    }
    Ok(())
}

fn read_integrity_level(process: BorrowedHandle<'_>) -> io::Result<u32> {
    let record = read_token_information(process, TokenIntegrityLevel)?;
    // SAFETY: Windows returned an aligned mandatory label with a valid SID in the live buffer.
    let sid = unsafe { (*record.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid };
    // SAFETY: the valid SID remains live and the function returns its subauthority count pointer.
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    let index = count.checked_sub(1).ok_or_else(scope_error)?;
    // SAFETY: the SID remains live and index is below the SID's subauthority count.
    Ok(unsafe { *GetSidSubAuthority(sid, u32::from(index)) })
}

fn scope_error() -> io::Error {
    io::Error::new(
        ErrorKind::PermissionDenied,
        "the console is outside the wrapper's command",
    )
}
