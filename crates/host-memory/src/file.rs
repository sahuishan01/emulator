//! One memory file and the places in it that are free.
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io::{Error, ErrorKind},
    ptr::NonNull,
    rc::Rc,
};

pub(crate) const PAGE: usize = 4096;

/// Part of a memory file, for mapping it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub descriptor: i32,
    pub offset: u64,
}
pub struct File {
    descriptor: i32,
    start: NonNull<u8>,
    length: usize,
    /// Free ranges by offset. No two of them touch.
    free: RefCell<BTreeMap<usize, usize>>,
}
impl std::fmt::Debug for File {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "File({} bytes)", self.length)
    }
}
fn whole(length: usize) -> Option<usize> {
    length.max(1).checked_next_multiple_of(PAGE)
}
impl File {
    /// Room for `length` bytes. Only pages that are written take memory.
    pub fn new(length: usize) -> Result<Rc<Self>, Error> {
        let length = whole(length).ok_or(ErrorKind::InvalidInput)?;
        let (descriptor, start) = host::create(length)?;
        Ok(Rc::new(Self {
            descriptor,
            start,
            length,
            free: RefCell::new(BTreeMap::from([(0, length)])),
        }))
    }
    pub(crate) fn take(&self, length: usize) -> Option<(u64, NonNull<u8>)> {
        let length = whole(length)?;
        let mut free = self.free.borrow_mut();
        let (&at, &room) = free.iter().find(|(_, &room)| room >= length)?;
        free.remove(&at);
        if room > length {
            free.insert(at + length, room - length);
        }
        // SAFETY: free ranges are inside the mapping of `self.length` bytes.
        Some((at as u64, unsafe { self.start.add(at) }))
    }
    pub(crate) fn give_back(&self, offset: u64, length: usize) {
        let mut at = offset as usize;
        let mut length = whole(length).expect("length of a block");
        // A place that cannot be emptied would show old bytes to its next
        // owner, so it is not used again.
        if host::empty(self.descriptor, self.start, at, length).is_err() {
            return;
        }
        let mut free = self.free.borrow_mut();
        if let Some(after) = free.remove(&(at + length)) {
            length += after;
        }
        if let Some((&before, &room)) = free.range(..at).next_back() {
            if before + room == at {
                at = before;
                length += room;
            }
        }
        free.insert(at, length);
    }
    pub(crate) fn place(&self, offset: u64) -> Place {
        Place {
            descriptor: self.descriptor,
            offset,
        }
    }
}
impl Drop for File {
    fn drop(&mut self) {
        // Blocks hold the file, so none is left.
        host::close(self.descriptor, self.start, self.length);
    }
}

#[cfg(all(
    any(target_os = "linux", target_os = "android"),
    target_pointer_width = "64"
))]
mod host {
    use std::{
        ffi::{c_char, c_int, c_uint, c_void},
        io::Error,
        ptr::NonNull,
    };
    extern "C" {
        fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
        fn ftruncate64(descriptor: c_int, length: i64) -> c_int;
        fn fallocate64(descriptor: c_int, mode: c_int, offset: i64, length: i64) -> c_int;
        fn mmap64(
            address: *mut c_void,
            length: usize,
            protection: c_int,
            flags: c_int,
            descriptor: c_int,
            offset: i64,
        ) -> *mut c_void;
        fn munmap(address: *mut c_void, length: usize) -> c_int;
        #[link_name = "close"]
        fn close_descriptor(descriptor: c_int) -> c_int;
    }
    const CLOSE_ON_EXEC: c_uint = 1;
    const READ_WRITE: c_int = 1 | 2;
    const SHARED_NO_RESERVE: c_int = 1 | 0x4000;
    /// Keep the size and punch a hole.
    const PUNCH: c_int = 1 | 2;

    pub fn create(length: usize) -> Result<(c_int, NonNull<u8>), Error> {
        let size = i64::try_from(length).map_err(|_| std::io::ErrorKind::InvalidInput)?;
        // SAFETY: the name is a terminated string. The other calls take no
        // pointers, and the kernel chooses an address that is not in use.
        unsafe {
            let descriptor = memfd_create(c"guest".as_ptr(), CLOSE_ON_EXEC);
            if descriptor < 0 {
                return Err(Error::last_os_error());
            }
            let mut failure = None;
            if ftruncate64(descriptor, size) == 0 {
                let start = mmap64(
                    std::ptr::null_mut(),
                    length,
                    READ_WRITE,
                    SHARED_NO_RESERVE,
                    descriptor,
                    0,
                );
                if start as isize != -1 {
                    if let Some(start) = NonNull::new(start.cast()) {
                        return Ok((descriptor, start));
                    }
                }
                failure = Some(Error::last_os_error());
            }
            let failure = failure.unwrap_or_else(Error::last_os_error);
            close_descriptor(descriptor);
            Err(failure)
        }
    }
    /// Return the pages to the system. They read as zeros afterwards.
    pub fn empty(
        descriptor: c_int,
        _start: NonNull<u8>,
        at: usize,
        length: usize,
    ) -> Result<(), Error> {
        // SAFETY: no pointers. The range belongs to a block that is dropped.
        match unsafe { fallocate64(descriptor, PUNCH, at as i64, length as i64) } {
            0 => Ok(()),
            _ => Err(Error::last_os_error()),
        }
    }
    pub fn close(descriptor: c_int, start: NonNull<u8>, length: usize) {
        // SAFETY: both came from `create`, and nothing uses them any more.
        unsafe {
            munmap(start.as_ptr().cast(), length);
            close_descriptor(descriptor);
        }
    }
}
#[cfg(not(all(
    any(target_os = "linux", target_os = "android"),
    target_pointer_width = "64"
)))]
mod host {
    use std::{io::Error, ptr::NonNull};
    pub fn create(_: usize) -> Result<(i32, NonNull<u8>), Error> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub fn empty(_: i32, _: NonNull<u8>, _: usize, _: usize) -> Result<(), Error> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
    pub fn close(_: i32, _: NonNull<u8>, _: usize) {}
}
