//! File and directory access lists on Windows, read and checked through open handles.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle as _;

use windows_sys::Win32::Foundation::{ERROR_SUCCESS, FALSE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
    EqualSid, GetAce, GetSecurityDescriptorControl, INHERIT_ONLY_ACE, IsValidAcl, IsWellKnownSid,
    OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE};

use crate::windows::process_user::{ProcessUser, sid_text};

/// An entry's owner and access list, which point into the security descriptor it holds and frees
/// on drop.
pub(crate) struct FolderSecurity {
    /// The entry's owner, alive as long as this value.
    pub(crate) owner: PSID,
    access_list: *mut ACL,
    descriptor: PSECURITY_DESCRIPTOR,
}

impl FolderSecurity {
    /// The owner and access list of the entry `opened`, a handle open with `READ_CONTROL`. Fails
    /// with the system's error from the read.
    pub(crate) fn read(opened: &File) -> io::Result<Self> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut access_list: *mut ACL = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: the handle is open with `READ_CONTROL`, and the call writes the owner and access
        // list pointers into the descriptor it allocates, which `Drop` frees.
        let status = unsafe {
            GetSecurityInfo(
                opened.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &raw mut owner,
                std::ptr::null_mut(),
                &raw mut access_list,
                std::ptr::null_mut(),
                &raw mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status.cast_signed()));
        }
        Ok(Self {
            owner,
            access_list,
            descriptor,
        })
    }

    /// Whether the directory and its children are protected by exactly one full-access
    /// grant to the owning user. A private service socket requires this stricter policy.
    pub(crate) fn is_user_only(&self, user: &ProcessUser) -> io::Result<bool> {
        self.sole_grant(user, CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE)
    }

    /// Require the protected, non-inheriting file grant requested at creation.
    /// Refuse a volume that ignored the descriptor or an unexpected owner or grant.
    pub(crate) fn check_private_file(opened: &File) -> io::Result<()> {
        if !Self::read(opened)?.sole_grant(&ProcessUser::of_this_process()?, 0)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    /// Apply this original DACL to a new, exclusively held stage. Refuse a null
    /// DACL, which would grant everyone access, or a failed security operation.
    pub(crate) fn copy_to_stage(&self, stage: &File) -> io::Result<()> {
        self.checked_list()?;
        let inheritance = if self.protected()? {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        // SAFETY: the stage has WRITE_DAC, the DACL lives in self, and no other
        // descriptor component is selected or passed to the system.
        let status = unsafe {
            SetSecurityInfo(
                stage.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | inheritance,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                self.access_list,
                std::ptr::null(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status.cast_signed()));
        }
        Ok(())
    }

    /// Compare the actual owner, inheritance policy and ordered entries by handle.
    /// Fail on unreadable security or an absent or malformed list.
    pub(crate) fn matches_file(&self, file: &File) -> io::Result<bool> {
        let current = Self::read(file)?;
        let expected = self.checked_list()?;
        let actual = current.checked_list()?;
        // SAFETY: both checked owner SIDs live in their respective descriptors.
        if unsafe { EqualSid(self.owner, current.owner) } == FALSE
            || self.protected()? != current.protected()?
            || expected.AceCount != actual.AceCount
        {
            return Ok(false);
        }
        for index in 0..expected.AceCount {
            if self.entry_bytes(index)? != current.entry_bytes(index)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn checked_list(&self) -> io::Result<&ACL> {
        if self.owner.is_null() || self.access_list.is_null() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // SAFETY: GetSecurityInfo returned this non-null list in the live descriptor.
        if unsafe { IsValidAcl(self.access_list) } == FALSE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: the valid list lives as long as self.
        Ok(unsafe { &*self.access_list })
    }

    fn entry_bytes(&self, index: u16) -> io::Result<&[u8]> {
        let entry = self.entry(index)?;
        // SAFETY: GetAce located an entry in the validated ACL. Its header gives
        // the byte length including the header, excluding unused space in the ACL.
        Ok(unsafe {
            let size = usize::from((*entry.cast::<ACE_HEADER>()).AceSize);
            std::slice::from_raw_parts(entry.cast::<u8>(), size)
        })
    }

    fn protected(&self) -> io::Result<bool> {
        let mut control = 0;
        let mut revision = 0;
        // SAFETY: the descriptor lives in self and the outputs are writable.
        if unsafe {
            GetSecurityDescriptorControl(self.descriptor, &raw mut control, &raw mut revision)
        } == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        Ok(control & SE_DACL_PROTECTED != 0)
    }

    fn sole_grant(&self, user: &ProcessUser, flags: u32) -> io::Result<bool> {
        if self.owner.is_null() || !user.has_sid(self.owner) || self.access_list.is_null() {
            return Ok(false);
        }
        if !self.protected()? || self.checked_list()?.AceCount != 1 {
            return Ok(false);
        }
        let entry = self.entry(0)?;
        // SAFETY: each entry starts with the header.
        let header = unsafe { *entry.cast::<ACE_HEADER>() };
        if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE
            || u32::from(header.AceFlags) != flags
        {
            return Ok(false);
        }
        let grant = entry.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: the type was checked above. The SID starts inside this allowing entry.
        let (mask, sid) = unsafe { ((*grant).Mask, (&raw mut (*grant).SidStart).cast()) };
        Ok(mask == FILE_ALL_ACCESS && user.has_sid(sid))
    }

    // Callers check the list and its entry count first.
    fn entry(&self, index: u16) -> io::Result<*mut std::ffi::c_void> {
        let mut entry = std::ptr::null_mut();
        // SAFETY: the index is below the count. The call returns a pointer into the list.
        if unsafe { GetAce(self.access_list, u32::from(index), &raw mut entry) } == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(entry)
    }

    /// The first account the access list lets in other than `user`, SYSTEM and the
    /// Administrators, as SDDL text, or the kind of an allowing entry that names no plain account;
    /// a missing access list lets everyone in. Entries that only pass to what the folder holds, and
    /// entries that deny, let no one into the folder itself. Fails with the system's error from an
    /// entry's read.
    pub(crate) fn first_other_account(&self, user: &ProcessUser) -> io::Result<Option<String>> {
        if self.access_list.is_null() {
            return Ok(Some("everyone, as it has no access list".to_owned()));
        }
        // SAFETY: the access list lives in the descriptor this value holds.
        let entry_count = unsafe { (*self.access_list).AceCount };
        for index in 0..entry_count {
            let entry = self.entry(index)?;
            // SAFETY: every entry starts with its header.
            let header = unsafe { *entry.cast::<ACE_HEADER>() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
                || u32::from(header.AceType) == ACCESS_DENIED_ACE_TYPE
            {
                continue;
            }
            if u32::from(header.AceType) != ACCESS_ALLOWED_ACE_TYPE {
                return Ok(Some(format!("an access entry of type {}", header.AceType)));
            }
            // SAFETY: an allowing entry's id starts at its `SidStart` member, inside the entry.
            let sid: PSID =
                unsafe { (&raw mut (*entry.cast::<ACCESS_ALLOWED_ACE>()).SidStart) }.cast();
            if !is_admitted(user, sid) {
                return sid_text(sid).map(Some);
            }
        }
        Ok(None)
    }
}

impl Drop for FolderSecurity {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from `GetSecurityInfo`, which allocated it with
        // `LocalAlloc`.
        unsafe { LocalFree(self.descriptor) };
    }
}

/// Whether `sid` is an account that may own a private folder of the user's or be let in: the
/// user, SYSTEM or the Administrators (who own what an elevated process makes).
pub(crate) fn is_admitted(user: &ProcessUser, sid: PSID) -> bool {
    let is_well_known = |kind| {
        // SAFETY: `sid` points at a live id inside the folder's security descriptor.
        let is_kind = unsafe { IsWellKnownSid(sid, kind) };
        is_kind != FALSE
    };
    user.has_sid(sid)
        || is_well_known(WinLocalSystemSid)
        || is_well_known(WinBuiltinAdministratorsSid)
}

/// Runs `icacls` on `folder` with `arguments`, which change its access list; panics when it fails.
#[cfg(test)]
pub(crate) fn change_access_list(folder: &std::path::Path, arguments: &[&str]) {
    use std::process::{Command, Stdio};

    let status = Command::new("icacls")
        .arg(folder)
        .args(arguments)
        .stdout(Stdio::null())
        .status()
        .expect("icacls starts");
    assert!(status.success(), "icacls {arguments:?} exits with {status}");
}
