//! Attributes for an extended Windows process start.

use std::ffi::c_void;
use std::io;
use std::marker::PhantomData;
use std::os::windows::io::BorrowedHandle;

use windows_sys::Win32::Foundation::FALSE;
use windows_sys::Win32::System::Console::HPCON;
use windows_sys::Win32::System::Threading::{
    DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
    UpdateProcThreadAttribute,
};

/// A process start's attribute list, deleted on drop; the arrays of borrowed handles it points at,
/// and the handles' owners, live for `'handles`, which outlasts the list.
pub(crate) struct AttributeList<'handles> {
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    // The list's storage, in eight-byte words for its alignment.
    _storage: Vec<u64>,
    handles: PhantomData<&'handles [BorrowedHandle<'handles>]>,
    has_handle_list: bool,
    has_pseudo_console: bool,
}

impl<'handles> AttributeList<'handles> {
    /// A list with room for `count` attributes. Fails with the system's error.
    pub(crate) fn new(count: u32) -> io::Result<Self> {
        let mut size = 0_usize;
        // SAFETY: a null list asks only for the size, which the call writes; it then fails with
        // `ERROR_INSUFFICIENT_BUFFER`, as it should.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), count, 0, &raw mut size) };
        let mut storage = vec![0_u64; size.div_ceil(8)];
        let list: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
        // SAFETY: the storage is live, writable, aligned and at least `size` bytes long.
        if unsafe { InitializeProcThreadAttributeList(list, count, 0, &raw mut size) } == FALSE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            list,
            _storage: storage,
            handles: PhantomData,
            has_handle_list: false,
            has_pseudo_console: false,
        })
    }

    /// Sets `attribute` to borrowed `handles`, kept open until the list is deleted. Fails with
    /// the system's error.
    pub(crate) fn update(
        &mut self,
        attribute: u32,
        handles: &'handles [BorrowedHandle<'handles>],
    ) -> io::Result<()> {
        // SAFETY: the list is initialized, and `handles` is a live array of the size given, laid
        // out as the `HANDLE` array the call reads, since `BorrowedHandle` is one `HANDLE`.
        if unsafe {
            UpdateProcThreadAttribute(
                self.list,
                0,
                usize::try_from(attribute).expect("an attribute fits a usize"),
                handles.as_ptr().cast(),
                size_of_val(handles),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        if attribute == PROC_THREAD_ATTRIBUTE_HANDLE_LIST {
            self.has_handle_list = true;
        }
        Ok(())
    }

    /// Attaches the child to `console`, kept open until the list is deleted.
    pub(crate) fn attach_pseudo_console(&mut self, console: &'handles HPCON) -> io::Result<()> {
        // SAFETY: the live console handle itself is the pseudo-console attribute's pointer value.
        if unsafe {
            UpdateProcThreadAttribute(
                self.list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                *console as *const c_void,
                size_of::<HPCON>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } == FALSE
        {
            return Err(io::Error::last_os_error());
        }
        self.has_pseudo_console = true;
        Ok(())
    }

    /// Whether the child has an explicit whitelist for inheriting handles.
    pub(super) fn has_handle_list(&self) -> bool {
        self.has_handle_list
    }

    /// Whether the console host supplies the child's standard streams.
    pub(super) fn has_pseudo_console(&self) -> bool {
        self.has_pseudo_console
    }

    /// The live attribute list for a process startup record.
    pub(crate) fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.list
    }
}

impl Drop for AttributeList<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was initialized and its storage still lives.
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}
