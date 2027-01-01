//! The guest's address space at its own addresses in the host process.
use crate::{
    patch::{self, Exit, Link, Patch, STUB},
    sys,
};
use std::{collections::BTreeMap, ffi::c_int, io::Error, ops::Range};

const PAGE: u64 = 4096;

#[derive(Debug)]
pub enum WindowError {
    /// Host pages are not 4 KiB.
    PageSize(usize),
    /// Something of the host is in the way.
    Occupied(Range<u64>),
    /// Not whole pages inside of the window.
    Range(Range<u64>),
    /// No room for stubs within reach of this instruction.
    Stub(u64),
    Host(Error),
}
impl std::fmt::Display for WindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PageSize(n) => write!(f, "host pages of {n} bytes"),
            Self::Occupied(r) => write!(f, "host memory in {:#x}..{:#x}", r.start, r.end),
            Self::Range(r) => write!(f, "bad range {:#x}..{:#x}", r.start, r.end),
            Self::Stub(at) => write!(f, "no stub in reach of {at:#x}"),
            Self::Host(error) => write!(f, "host: {error}"),
        }
    }
}
impl std::error::Error for WindowError {}

/// What guest code may do with a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rights {
    None,
    Read,
    ReadWrite,
}
impl Rights {
    fn bits(self) -> c_int {
        match self {
            Self::None => sys::NONE,
            Self::Read => sys::READ,
            Self::ReadWrite => sys::READ | sys::WRITE,
        }
    }
}
/// How many instructions were replaced, by kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Patched {
    pub calls: usize,
    pub counters: usize,
    pub registers: usize,
    /// Left in place as a way out. Most are data that looks like code.
    pub refused: usize,
}
#[derive(Debug)]
pub struct Window {
    parts: Vec<Range<u64>>,
    /// Executable ranges: patched code, and stubs (true).
    code: BTreeMap<u64, (u64, bool)>,
    /// Start and end of every range of stubs, for the signal handler.
    stubs: Vec<[u64; 2]>,
    /// Changes whenever `code` does.
    generation: u64,
}
fn map(range: &Range<u64>, rights: c_int, flags: c_int, file: c_int, offset: u64) -> isize {
    // SAFETY: the callers pass ranges that are either unused, which
    // `MAP_FIXED_NOREPLACE` makes sure of, or belong to the window, where no
    // Rust object ever lives.
    unsafe {
        sys::mmap64(
            range.start as *mut _,
            (range.end - range.start) as usize,
            rights,
            flags,
            file,
            offset as i64,
        ) as isize
    }
}
const RESERVED: c_int = sys::MAP_PRIVATE | sys::MAP_ANONYMOUS | sys::MAP_NORESERVE;

impl Window {
    /// Takes these ranges for the guest, or none of them.
    pub fn reserve(parts: &[Range<u64>]) -> Result<Self, WindowError> {
        // SAFETY: no arguments.
        let page = unsafe { sys::getpagesize() };
        if page as u64 != PAGE {
            return Err(WindowError::PageSize(page as usize));
        }
        let mut window = Self {
            parts: vec![],
            code: BTreeMap::new(),
            stubs: vec![],
            generation: 0,
        };
        for part in parts {
            if part.start % PAGE != 0 || part.end % PAGE != 0 || part.is_empty() {
                return Err(WindowError::Range(part.clone()));
            }
            let flags = RESERVED | sys::MAP_FIXED_NOREPLACE;
            match map(part, sys::NONE, flags, -1, 0) {
                -1 => {
                    return Err(match Error::last_os_error() {
                        e if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            WindowError::Occupied(part.clone())
                        }
                        e => WindowError::Host(e),
                    })
                }
                at if at as u64 != part.start => {
                    // An old kernel took the address as a wish.
                    // SAFETY: this was mapped just now and nothing uses it.
                    unsafe { sys::munmap(at as *mut _, (part.end - part.start) as usize) };
                    return Err(WindowError::Occupied(part.clone()));
                }
                _ => window.parts.push(part.clone()),
            }
        }
        Ok(window)
    }
    fn inside(&self, range: &Range<u64>) -> Result<(), WindowError> {
        let whole = range.start % PAGE == 0 && range.end % PAGE == 0 && !range.is_empty();
        let part = |p: &Range<u64>| p.start <= range.start && range.end <= p.end;
        match whole && self.parts.iter().any(part) {
            true => Ok(()),
            false => Err(WindowError::Range(range.clone())),
        }
    }
    fn replace(
        &mut self,
        range: &Range<u64>,
        rights: c_int,
        flags: c_int,
        file: c_int,
        offset: u64,
    ) -> Result<(), WindowError> {
        self.inside(range)?;
        if map(range, rights, flags | sys::MAP_FIXED, file, offset) == -1 {
            return Err(WindowError::Host(Error::last_os_error()));
        }
        let before = self.code.len();
        self.code
            .retain(|&start, &mut (end, _)| end <= range.start || range.end <= start);
        if self.code.len() != before {
            self.code_changed();
        }
        Ok(())
    }
    fn code_changed(&mut self) {
        self.generation += 1;
        let stubs = self.code.iter().filter(|(_, &(_, stub))| stub);
        self.stubs = stubs.map(|(&start, &(end, _))| [start, end]).collect();
    }
    pub(crate) fn stubs(&self) -> &[[u64; 2]] {
        &self.stubs
    }
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
    /// Show a part of a memory file. Code that the range touches is forgotten as
    /// a whole, so callers unmap modules as a whole as well.
    pub fn map(
        &mut self,
        range: Range<u64>,
        rights: Rights,
        file: c_int,
        offset: u64,
    ) -> Result<(), WindowError> {
        self.replace(&range, rights.bits(), sys::MAP_SHARED, file, offset)
    }
    pub fn unmap(&mut self, range: Range<u64>) -> Result<(), WindowError> {
        self.replace(&range, sys::NONE, RESERVED, -1, 0)
    }
    /// Change what a mapped range of data allows.
    pub fn protect(&mut self, range: Range<u64>, rights: Rights) -> Result<(), WindowError> {
        self.inside(&range)?;
        let code =
            |(&start, &(end, _)): (&u64, &(u64, bool))| start < range.end && range.start < end;
        if self.code.iter().any(code) {
            return Err(WindowError::Range(range));
        }
        self.set_rights(&range, rights.bits())
    }
    fn set_rights(&mut self, range: &Range<u64>, rights: c_int) -> Result<(), WindowError> {
        let length = (range.end - range.start) as usize;
        // SAFETY: the callers checked that the range is in the window.
        match unsafe { sys::mprotect(range.start as *mut _, length, rights) } {
            0 => Ok(()),
            _ => Err(WindowError::Host(Error::last_os_error())),
        }
    }
    /// Put patched code at its address, and its stubs into `stubs`, a part of
    /// the window that the guest does not know of.
    pub fn map_code(
        &mut self,
        start: u64,
        code: &[u8],
        stubs: Range<u64>,
        link: Link,
    ) -> Result<Patched, WindowError> {
        let length = (code.len() as u64).next_multiple_of(PAGE);
        let end = start.checked_add(length);
        let range = start..end.ok_or(WindowError::Range(start..start))?;
        self.inside(&range)?;
        self.inside(&stubs)?;
        if range.start < stubs.end && stubs.start < range.end {
            return Err(WindowError::Range(stubs));
        }
        let mut bytes = code.to_vec();
        bytes.resize(length as usize, 0);
        let mut made = vec![];
        let mut patched = Patched::default();
        for (word, address) in bytes.chunks_exact_mut(4).zip((start..).step_by(4)) {
            let old = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
            let Some(patch) = patch::classify(old) else {
                continue;
            };
            let at = stubs.start + made.len() as u64;
            let stub = patch::build(patch, address, at, link)
                .filter(|_| at + STUB as u64 <= stubs.end)
                .ok_or(WindowError::Stub(address))?;
            word.copy_from_slice(&stub.0.to_le_bytes());
            made.extend(stub.1);
            *match patch {
                Patch::Leave(Exit::Call(_)) => &mut patched.calls,
                Patch::Leave(Exit::Counter(_)) => &mut patched.counters,
                Patch::Leave(_) => &mut patched.refused,
                _ => &mut patched.registers,
            } += 1;
        }
        // Stubs first, as the code leads to them.
        if !made.is_empty() {
            let end = stubs.start + (made.len() as u64).next_multiple_of(PAGE);
            self.install(stubs.start..end, &made, true)?;
        }
        self.install(range, &bytes, false)?;
        Ok(patched)
    }
    fn install(&mut self, range: Range<u64>, bytes: &[u8], stubs: bool) -> Result<(), WindowError> {
        let flags = sys::MAP_PRIVATE | sys::MAP_ANONYMOUS;
        self.replace(&range, sys::READ | sys::WRITE, flags, -1, 0)?;
        // SAFETY: `replace` mapped this range writable just now, and it is at
        // least as long as the bytes. Nothing else refers to it.
        unsafe {
            (range.start as *mut u8).copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            synchronize(&range);
        }
        self.set_rights(&range, sys::READ | sys::EXECUTE)?;
        self.code.insert(range.start, (range.end, stubs));
        self.code_changed();
        Ok(())
    }
    /// Whether this is executable, and if so whether it is a stub.
    pub fn executable(&self, address: u64) -> Option<bool> {
        let (_, &(end, stub)) = self.code.range(..=address).next_back()?;
        (address < end).then_some(stub)
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        for part in &self.parts {
            // SAFETY: the window owns these ranges, and no guest code runs
            // while it is dropped.
            unsafe { sys::munmap(part.start as *mut _, (part.end - part.start) as usize) };
        }
    }
}
/// Make new instructions visible to this process.
///
/// # Safety
/// The range must be mapped and readable.
unsafe fn synchronize(range: &Range<u64>) {
    let sizes: u64;
    // SAFETY: cache maintenance changes no memory, and user code may do it.
    unsafe {
        std::arch::asm!("mrs {}, ctr_el0", out(reg) sizes, options(nomem, nostack));
        let data = 4_u64 << (sizes >> 16 & 15);
        let code = 4_u64 << (sizes & 15);
        for line in (range.start..range.end).step_by(data as usize) {
            std::arch::asm!("dc cvau, {}", in(reg) line, options(nostack));
        }
        std::arch::asm!("dsb ish", options(nostack));
        for line in (range.start..range.end).step_by(code as usize) {
            std::arch::asm!("ic ivau, {}", in(reg) line, options(nostack));
        }
        std::arch::asm!("dsb ish", "isb", options(nostack));
    }
}
