//! The processes of a terminal's foreground group, found by a walk from its session's leader and
//! the orphans this process holds as a child subreaper, since Linux lists no group's members.

use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};

use super::is_refusal;
use crate::linux::pinned_process::{GROUP_FIELD, SESSION_FIELD};
use crate::linux::process_containment::list_taken_in_orphans;
use crate::linux::{is_children_listed, is_gone, read_process_stat_fields, read_thread_children};

// The field of a `stat` file, numbered as proc(5) numbers them, that holds a process's controlling
// terminal's device.
const TERMINAL_FIELD: usize = 7;

// One process of the foreground group, as the walk that found it read it.
pub(super) struct GroupMember {
    pub(super) process_id: u32,
    pub(super) thread_ids: Vec<u32>,
    // Its controlling terminal's device, in `stat`'s old encoding.
    pub(super) controlling_terminal: Option<i64>,
}

// What a process the group walk reaches must show before it and its descendants are walked.
#[derive(Clone, Copy)]
enum WalkStart {
    // The session leader, or a descendant of a process walked.
    Descendant,
    // An orphan this process took in as a child subreaper, which it does for every session.
    OwnChild,
    // The foreground group's own leader, which may have left the session leader's tree.
    GroupLeader,
}

// The processes in group `group_id` among session leader `leader`'s descendants, the orphans this
// process holds as a child subreaper in that session and theirs, and the group's leader with its
// descendants when it is in the group but outside both; each process's `stat`, threads and
// children read once. A process that ended during the walk is left out, and so are the children of
// one whose children the kernel refuses to list. A `children` listing that races an exiting
// sibling drops a member for one check, and an orphan a nearer subreaper took in or a process that
// left the session is missed; the walk's cost grows with the orphans this process holds.
pub(super) fn list_group_members(leader: u32, group_id: u32) -> io::Result<Vec<GroupMember>> {
    if !is_children_listed()? {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "the kernel lists no thread's children, so a terminal's foreground group is not found",
        ));
    }
    // A stack, so the leader's tree is walked first and the group's leader last.
    let mut pending = vec![(group_id, WalkStart::GroupLeader)];
    pending.extend(
        list_taken_in_orphans()?
            .into_iter()
            .map(|child| (child, WalkStart::OwnChild)),
    );
    pending.push((leader, WalkStart::Descendant));
    let mut members = Vec::new();
    let mut seen = HashSet::new();
    while let Some((process_id, start)) = pending.pop() {
        if !seen.insert(process_id) {
            continue;
        }
        let Some([group, session, terminal]) =
            read_process_stat_fields(process_id, [GROUP_FIELD, SESSION_FIELD, TERMINAL_FIELD])?
        else {
            continue;
        };
        let is_member = group.parse() == Ok(group_id);
        let is_walked = match start {
            WalkStart::Descendant => true,
            WalkStart::OwnChild => session.parse() == Ok(leader),
            WalkStart::GroupLeader => is_member,
        };
        if !is_walked {
            continue;
        }
        let thread_ids = list_thread_ids(process_id)?;
        pending.extend(
            list_children(process_id, &thread_ids)?
                .into_iter()
                .map(|child| (child, WalkStart::Descendant)),
        );
        if is_member {
            members.push(GroupMember {
                process_id,
                thread_ids,
                controlling_terminal: terminal.parse().ok(),
            });
        }
    }
    Ok(members)
}

// The children of process `process_id`, listed by each of its threads `thread_ids`; none for a
// thread that ended or whose children the kernel refuses to list.
fn list_children(process_id: u32, thread_ids: &[u32]) -> io::Result<Vec<u32>> {
    let mut children = Vec::new();
    for thread_id in thread_ids {
        match read_thread_children(process_id, *thread_id) {
            Ok(Some(listed)) => children.extend(listed),
            Ok(None) => {}
            Err(error) if is_refusal(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(children)
}

// The ids of process `process_id`'s threads, none when it ended.
fn list_thread_ids(process_id: u32) -> io::Result<Vec<u32>> {
    let entries = match fs::read_dir(format!("/proc/{process_id}/task")) {
        Ok(entries) => entries,
        Err(error) if is_gone(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut thread_ids = Vec::new();
    for entry in entries {
        if let Some(thread_id) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            thread_ids.push(thread_id);
        }
    }
    Ok(thread_ids)
}
