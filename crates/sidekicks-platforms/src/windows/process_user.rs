//! The user a Windows process runs as, read from its token: this process's or another's by its id,
//! compared with another user's id, written as SDDL text (`S-1-5-21-…`), and made into the
//! security descriptor that lets this user alone open what it guards.

use std::ffi::{OsStr, c_void};
use std::io::{self, ErrorKind};
use std::os::windows::io::{
    AsHandle as _, AsRawHandle as _, BorrowedHandle, FromRawHandle as _, OwnedHandle,
};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FALSE, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
#[cfg(test)]
use windows_sys::Win32::Security::{
    CreateWellKnownSid, SECURITY_MAX_SID_SIZE, WELL_KNOWN_SID_TYPE,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, LookupAccountNameW, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_ACCESS_MASK, TOKEN_ELEVATION, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenRestrictedSids, TokenUser,
};
use windows_sys::Win32::System::Threading::{OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};

use crate::windows::pinned_process::{current_process, open_process};
use crate::windows::wide_text::{read_wide_string, wide_text};

/// The user a process's token names, kept in the token's own record, which holds the user's id.
pub(crate) struct ProcessUser {
    // Eight-byte words keep the record aligned for its pointer.
    record: Vec<u64>,
}

/// A security descriptor granting this user, and no one else, every right; freed on drop.
pub(crate) struct UserOnlyDescriptor(PSECURITY_DESCRIPTOR);

impl ProcessUser {
    /// The user this process runs as. Fails with the system's error when its token cannot be read.
    pub(crate) fn of_this_process() -> io::Result<Self> {
        Self::of_process(current_process())
    }

    /// The user process `id` runs as, its token read with the least right that reads it. Fails
    /// with the system's error when the process cannot be opened or its token read.
    pub(crate) fn of_process_id(id: u32) -> io::Result<Self> {
        let process = open_process(id, PROCESS_QUERY_LIMITED_INFORMATION)?;
        Self::of_process(process.as_handle())
    }

    /// The user the token of the open process names. Fails if its token or user cannot be read.
    pub(crate) fn of_process(process: BorrowedHandle<'_>) -> io::Result<Self> {
        let record = read_token_information(process, TokenUser)?;
        Ok(Self { record })
    }

    /// Checks both ends of an automatically selected service socket. Each token must be
    /// readable and unelevated, with the same user on both ends.
    pub(crate) fn check_service_peer(peer: BorrowedHandle<'_>) -> io::Result<()> {
        let caller = Self::unelevated_user(current_process())?;
        let service = Self::unelevated_user(peer)?;
        if !caller.has_sid(service.sid()) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "the service socket belongs to another account",
            ));
        }
        Ok(())
    }

    // Read elevation and user from the same open token.
    fn unelevated_user(process: BorrowedHandle<'_>) -> io::Result<Self> {
        let token = open_process_token(process, TOKEN_QUERY)?;
        let elevation = token_information(token.as_handle(), TokenElevation)?;
        // SAFETY: the query returned an aligned TOKEN_ELEVATION record.
        if unsafe { (*elevation.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated } != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "an elevated process cannot share a service socket",
            ));
        }
        let record = token_information(token.as_handle(), TokenUser)?;
        Ok(Self { record })
    }

    /// The user's id, which points into this record and lives as long as it.
    pub(crate) fn sid(&self) -> PSID {
        // SAFETY: the call filled the aligned record with a `TOKEN_USER` and the id it points at.
        unsafe { (*self.record.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// The well-known account `kind` (`WinLocalSystemSid` and the like), built as a token's
    /// record holds a user, for a test that needs a user no process of this account runs as.
    #[cfg(test)]
    pub(crate) fn of_well_known_account(kind: WELL_KNOWN_SID_TYPE) -> Self {
        let header_words = size_of::<TOKEN_USER>().div_ceil(8);
        let sid_words = usize::try_from(SECURITY_MAX_SID_SIZE)
            .expect("the size fits")
            .div_ceil(8);
        let mut record = vec![0_u64; header_words + sid_words];
        let base = record.as_mut_ptr();
        // SAFETY: the id's room starts past the header, inside the record.
        let sid: PSID = unsafe { base.add(header_words) }.cast();
        let mut length = SECURITY_MAX_SID_SIZE;
        // SAFETY: the room is `SECURITY_MAX_SID_SIZE` bytes long, as `length` says, and a
        // well-known account needs no domain.
        let is_made =
            unsafe { CreateWellKnownSid(kind, std::ptr::null_mut(), sid, &raw mut length) };
        assert_ne!(is_made, FALSE, "the well-known account {kind} is made");
        // SAFETY: the record starts with room for a `TOKEN_USER`, aligned for its pointer; the id
        // it points at lives in the record's own heap buffer, which moves with the record.
        unsafe { (*base.cast::<TOKEN_USER>()).User.Sid = sid };
        Self { record }
    }

    /// Whether `sid` is this user's id.
    pub(crate) fn has_sid(&self, sid: PSID) -> bool {
        // SAFETY: both ids are valid: this one lives in the record, `sid` is the caller's.
        unsafe { EqualSid(self.sid(), sid) != FALSE }
    }
}

/// The id `sid` as SDDL text (`S-1-5-21-…`), the caller keeping it alive across the call. Fails
/// with the system's error when the id cannot be written.
pub(crate) fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: the id is live across the call, which writes a string it allocates, freed below.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call answered a NUL-terminated wide string.
    let read = unsafe { read_wide_string(text) }
        .into_string()
        .map_err(|text| {
            io::Error::new(
                ErrorKind::InvalidData,
                format!("the user id {} is not text", text.display()),
            )
        });
    // SAFETY: the string came from the conversion, which allocated it with `LocalAlloc`.
    unsafe { LocalFree(text.cast::<c_void>()) };
    read
}

/// This process's user's id as SDDL text (`S-1-5-21-…`). Fails with the system's error when its
/// token cannot be read.
pub(crate) fn read_user_sid_text() -> io::Result<String> {
    sid_text(ProcessUser::of_this_process()?.sid())
}

/// Resolve the account name Windows reports to the same SID form as the process token.
/// Fails for an embedded NUL or if Windows cannot resolve the name or format the SID.
pub(crate) fn account_sid_text(name: &OsStr) -> io::Result<String> {
    let mut name = wide_text(name)?;
    name.push(0);
    let mut bytes = 0;
    let mut units = 0;
    let mut kind = 0;
    // SAFETY: the name is terminated. Null outputs with zero sizes request the buffer lengths.
    unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut bytes,
            std::ptr::null_mut(),
            &raw mut units,
            &raw mut kind,
        );
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER.cast_signed()) {
        return Err(error);
    }
    let mut sid = vec![0_u32; (bytes as usize).div_ceil(size_of::<u32>())];
    let mut domain = vec![0_u16; units as usize];
    // SAFETY: the SID buffer is DWORD-aligned and the domain length counts UTF-16 units.
    if unsafe {
        LookupAccountNameW(
            std::ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr().cast(),
            &raw mut bytes,
            domain.as_mut_ptr(),
            &raw mut units,
            &raw mut kind,
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    sid_text(sid.as_mut_ptr().cast())
}

impl UserOnlyDescriptor {
    /// Reads this user's id from the process token and builds the descriptor from its SDDL. Fails
    /// with the system's error.
    pub(crate) fn new() -> io::Result<Self> {
        Self::from_sddl(&format!("D:P(A;;GA;;;{})", read_user_sid_text()?))
    }

    /// Give only this user access to a new service file. Set the owner explicitly
    /// since a token can default to Administrators. Fail on a token or descriptor error.
    pub(crate) fn for_run_file() -> io::Result<Self> {
        let user = read_user_sid_text()?;
        Self::from_sddl(&format!("O:{user}D:P(A;;FA;;;{user})"))
    }

    /// The descriptor for a new folder of the user whose id, as SDDL text, is `user_sid`: a
    /// protected access list, so nothing the folder's parent passes down is added, whose one entry
    /// grants that user full file access and passes to everything the folder holds. Fails with the
    /// system's error.
    pub(crate) fn for_folder(user_sid: &str) -> io::Result<Self> {
        Self::from_sddl(&format!("O:{user_sid}D:P(A;OICI;FA;;;{user_sid})"))
    }

    /// The descriptor the SDDL text `sddl` writes. Fails if the system refuses the text.
    pub(crate) fn from_sddl(sddl: &str) -> io::Result<Self> {
        let mut sddl = wide_text(OsStr::new(sddl))?;
        sddl.push(0);
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: the SDDL is a live NUL-ended UTF-16 string, and the call writes a descriptor
        // it allocates, which `Drop` frees.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        } == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    /// The descriptor, for a call's security attributes; it lives as long as `self`.
    pub(crate) fn as_raw(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }
}

impl Drop for UserOnlyDescriptor {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from the conversion, which allocated it with `LocalAlloc`.
        unsafe { LocalFree(self.0) };
    }
}

/// Opens the given process's token with `access`. Fails with the system's error if refused.
pub(crate) fn open_process_token(
    process: BorrowedHandle<'_>,
    access: TOKEN_ACCESS_MASK,
) -> io::Result<OwnedHandle> {
    let mut raw_token: HANDLE = std::ptr::null_mut();
    // SAFETY: the process handle is open, and the call writes a new token handle.
    if unsafe { OpenProcessToken(process.as_raw_handle(), access, &raw mut raw_token) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful call opens the token handle and transfers ownership to the caller.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw_token) })
}

/// Reads a queryable token record into aligned storage. Pointers in the record live only as
/// long as this buffer. Returns the system error when the token cannot be read.
pub(crate) fn read_token_information(
    process: BorrowedHandle<'_>,
    information: TOKEN_INFORMATION_CLASS,
) -> io::Result<Vec<u64>> {
    let token = open_process_token(process, TOKEN_QUERY)?;
    token_information(token.as_handle(), information)
}

fn token_information(
    token: BorrowedHandle<'_>,
    information: TOKEN_INFORMATION_CLASS,
) -> io::Result<Vec<u64>> {
    let mut length = 0_u32;
    // SAFETY: a null buffer of length 0 asks only for the length, which the call writes.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            information,
            std::ptr::null_mut(),
            0,
            &raw mut length,
        )
    };
    let mut record = vec![
        0_u64;
        usize::try_from(length)
            .map_err(io::Error::other)?
            .div_ceil(8)
    ];
    // SAFETY: the buffer is live, writable and at least `length` bytes long.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            information,
            record.as_mut_ptr().cast(),
            length,
            &raw mut length,
        )
    } == FALSE
    {
        return Err(io::Error::last_os_error());
    }
    Ok(record)
}

/// One restricting SID, if the launcher has a restricted token. Its second access check
/// needs an explicit grant to a SID from this list.
pub(crate) fn restricting_sid(process: BorrowedHandle<'_>) -> io::Result<Option<String>> {
    let record = read_token_information(process, TokenRestrictedSids)?;
    let groups = record.as_ptr().cast::<TOKEN_GROUPS>();
    // SAFETY: even the empty Windows group record has a count at offset zero.
    if unsafe { (*groups).GroupCount } == 0 {
        return Ok(None);
    }
    // SAFETY: the nonempty result contains the first group and its SID in this buffer.
    sid_text(unsafe { (*groups).Groups[0].Sid }).map(Some)
}
