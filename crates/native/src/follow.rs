//! Keeps a [`Window`] like the address space that the emulator works with.
use crate::{
    patch::{self, Link, STUB},
    window::{Patched, Rights, Window, WindowError},
};
use emulator_memory::{Access, AddressSpace, Held, Permissions, Placed};
use std::ops::Range;

const PAGE: u64 = 4096;
/// How far a branch goes, either way.
const REACH: u64 = 128 << 20;

#[derive(Debug)]
pub enum FollowError {
    Window(WindowError),
    /// Not whole pages, or not in the memory file. The guest's bytes cannot be
    /// shown there.
    Place(Range<u64>),
    /// Guest code that it could change while it runs.
    WritableCode(Range<u64>),
    /// No room for the stubs of this code.
    Stubs(Range<u64>),
    /// The address space does not let its code be read.
    Code(Range<u64>),
}
impl std::fmt::Display for FollowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (what, r) = match self {
            Self::Window(error) => return error.fmt(f),
            Self::Place(r) => ("no place for", r),
            Self::WritableCode(r) => ("writable code in", r),
            Self::Stubs(r) => ("no stubs for", r),
            Self::Code(r) => ("unreadable code in", r),
        };
        write!(f, "{what} {:#x}..{:#x}", r.start, r.end)
    }
}
impl std::error::Error for FollowError {}
impl From<WindowError> for FollowError {
    fn from(error: WindowError) -> Self {
        Self::Window(error)
    }
}

#[derive(Debug)]
struct Shown {
    region: Placed,
    /// Where the stubs of code are.
    stubs: Option<Range<u64>>,
}
#[derive(Debug)]
pub struct Follower {
    window: Window,
    /// Parts of the window for stubs, which the guest must never be given.
    arenas: Vec<Range<u64>>,
    link: Link,
    layout: Option<u64>,
    /// In the order of addresses.
    shown: Vec<Shown>,
    patched: Patched,
    /// What is held may have changed unseen.
    unsure: bool,
}
/// What the guest may do with data, without what is held.
fn rights(permissions: Permissions) -> Rights {
    match permissions.allows(Access::Write) {
        true => Rights::ReadWrite,
        false => Rights::Read,
    }
}
impl Follower {
    /// The arena has to be a part of the window.
    pub fn new(window: Window, arena: Range<u64>, link: Link) -> Self {
        Self {
            window,
            arenas: vec![arena],
            link,
            layout: None,
            shown: vec![],
            patched: Patched::default(),
            unsure: true,
        }
    }
    /// A further arena, for code that is too far from the others.
    pub fn add_arena(&mut self, arena: Range<u64>) {
        self.arenas.push(arena);
    }
    pub fn window(&self) -> &Window {
        &self.window
    }
    /// All code that was ever shown.
    pub fn patched(&self) -> Patched {
        self.patched
    }
    /// Show what is mapped now. Cheap if nothing changed. After an error the
    /// window lacks some of it, and guest code must not run.
    pub fn update(&mut self, memory: &AddressSpace) -> Result<(), FollowError> {
        memory.follow_held();
        let result = self.follow(memory);
        self.unsure = result.is_err();
        result
    }
    /// The guest failed to access this address. Returns whether that was only
    /// because the page is held, and it can try again after an update.
    pub fn let_through(&self, memory: &AddressSpace, address: u64, write: bool) -> bool {
        let after = self.shown.partition_point(|s| s.region.start <= address);
        let region = after.checked_sub(1).map(|at| &self.shown[at].region);
        let access = if write { Access::Write } else { Access::Read };
        region.is_some_and(|r| address < r.end && r.permissions.allows(access))
            && memory.let_through(address & !(PAGE - 1), PAGE as usize, write)
    }
    /// Keep the guest from what is held in this part of a region.
    fn hold(
        window: &mut Window,
        memory: &AddressSpace,
        region: &Placed,
        part: Range<u64>,
        fresh: bool,
    ) -> Result<(), FollowError> {
        // Code is a copy, and without rights there is nothing to take away.
        if region.permissions == Permissions::NONE || region.permissions.allows(Access::Execute) {
            return Ok(());
        }
        for (run, held) in memory.held(part.start, (part.end - part.start) as usize) {
            let rights = match held {
                Held::Nothing if fresh => continue,
                Held::Nothing => rights(region.permissions),
                Held::Writes => Rights::Read,
                Held::Everything => Rights::None,
            };
            window.protect(run, rights)?;
        }
        Ok(())
    }
    fn follow(&mut self, memory: &AddressSpace) -> Result<(), FollowError> {
        // Taken first: what it says is true of everything that is shown below.
        let changes = memory.held_changes();
        self.follow_layout(memory)?;
        if self.unsure {
            for Shown { region, .. } in &self.shown {
                let all = region.start..region.end;
                Self::hold(&mut self.window, memory, region, all, false)?;
            }
            return Ok(());
        }
        for (id, bytes) in changes {
            for Shown { region, .. } in &self.shown {
                let backing = region.backing;
                let start = bytes.start.max(backing.offset);
                let end = bytes.end.min(backing.offset + backing.length);
                if backing.id == id && start < end {
                    let at = |offset: usize| region.start + (offset - backing.offset) as u64;
                    Self::hold(&mut self.window, memory, region, at(start)..at(end), false)?;
                }
            }
        }
        Ok(())
    }
    fn follow_layout(&mut self, memory: &AddressSpace) -> Result<(), FollowError> {
        let layout = memory.layout();
        if self.layout == Some(layout) {
            return Ok(());
        }
        self.layout = None;
        let now: Vec<_> = memory.placed().collect();
        // What is gone first, as something else may be there now.
        let old = std::mem::take(&mut self.shown);
        let (keep, gone): (Vec<_>, Vec<_>) = old.into_iter().partition(|shown| {
            now.binary_search_by_key(&shown.region.start, |r| r.start)
                .is_ok_and(|at| now[at] == shown.region)
        });
        self.shown = keep;
        for Shown { region, stubs } in gone {
            self.window.unmap(region.start..region.end)?;
            if let Some(stubs) = stubs {
                self.window.unmap(stubs)?;
            }
        }
        for region in now {
            let at = self
                .shown
                .binary_search_by_key(&region.start, |s| s.region.start);
            if let Err(at) = at {
                let stubs = self.show(memory, &region)?;
                self.shown.insert(at, Shown { region, stubs });
            }
        }
        self.layout = Some(layout);
        Ok(())
    }
    /// Returns where the stubs are, if it needed any.
    fn show(
        &mut self,
        memory: &AddressSpace,
        region: &Placed,
    ) -> Result<Option<Range<u64>>, FollowError> {
        let range = region.start..region.end;
        let allows = |access| region.permissions.allows(access);
        if allows(Access::Execute) {
            if allows(Access::Write) {
                return Err(FollowError::WritableCode(range));
            }
            return self.show_code(memory, range);
        }
        // Unmapped pages of the window have no rights either.
        if region.permissions == Permissions::NONE {
            return Ok(None);
        }
        let place = region.place.filter(|p| p.offset % PAGE == 0);
        let Some(place) = place.filter(|_| range.start % PAGE == 0 && range.end % PAGE == 0) else {
            return Err(FollowError::Place(range));
        };
        self.window.map(
            range.clone(),
            rights(region.permissions),
            place.descriptor,
            place.offset,
        )?;
        Self::hold(&mut self.window, memory, region, range, true)?;
        Ok(None)
    }
    fn show_code(
        &mut self,
        memory: &AddressSpace,
        range: Range<u64>,
    ) -> Result<Option<Range<u64>>, FollowError> {
        let length = (range.end - range.start) as usize;
        let mut code = vec![0; length];
        let view = memory.pin(range.start, length, Permissions::EXECUTE);
        if view.and_then(|view| view.read(0, &mut code)).is_err()
            && memory.read(range.start, &mut code).is_err()
        {
            return Err(FollowError::Code(range));
        }
        let words = code.chunks_exact(4);
        let count = words
            .filter(|w| patch::classify(u32::from_le_bytes([w[0], w[1], w[2], w[3]])).is_some())
            .count();
        let size = ((count.max(1) * STUB) as u64).next_multiple_of(PAGE);
        let stubs = self
            .room(size, &range)
            .ok_or_else(|| FollowError::Stubs(range.clone()))?;
        let patched = self
            .window
            .map_code(range.start, &code, stubs.clone(), self.link)?;
        self.patched.calls += patched.calls;
        self.patched.counters += patched.counters;
        self.patched.registers += patched.registers;
        self.patched.refused += patched.refused;
        Ok((count > 0).then_some(stubs))
    }
    /// The first free part of an arena with this size that branches from all
    /// of the code reach, and that reach all of it.
    fn room(&self, size: u64, code: &Range<u64>) -> Option<Range<u64>> {
        let mut used: Vec<_> = self.shown.iter().filter_map(|s| s.stubs.clone()).collect();
        used.sort_unstable_by_key(|r| r.start);
        self.arenas.iter().find_map(|arena| {
            let mut at = arena.start;
            for range in used.iter().filter(|r| arena.contains(&r.start)) {
                if range.start.checked_sub(at)? >= size {
                    break;
                }
                at = range.end;
            }
            let end = at.checked_add(size).filter(|&end| end <= arena.end)?;
            let span = end.max(code.end) - at.min(code.start);
            (span <= REACH).then_some(at..end)
        })
    }
}
