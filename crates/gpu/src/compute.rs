//! Compute launches: the descriptor a launch names, the memory its threads
//! share, and the writes that remain once every thread has ended.
//!
//! Nothing is written before all groups have run, so a launch that fails
//! leaves no trace. What is not modelled fails with a reason.
use crate::fragment_texture::{capture_view, Image, LaunchImages, Snapshot};
use crate::methods::sets_overlap;
use crate::GpuMemoryRange;
use emulator_shader::compute::{run_group, Failure, Group, Program};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// QMD address >> 8, for the launch at `LAUNCH`.
const DESCRIPTOR: u32 = 0x2b4;
pub(crate) const LAUNCH: u32 = 0x2bc;
const SAMPLER_POOL: u32 = 0x155c;
const HEADER_POOL: u32 = 0x1574;
const PROGRAM_REGION: u32 = 0x1608;
const BINDLESS_BANK: u32 = 0x2608;

const PAGE: usize = 4096;
const PROGRAM_BYTES: usize = 64 * 1024;
const MAX_PAGES: usize = 16 * 1024;
/// Instructions of all threads of one launch together.
const MAX_STEPS: usize = 200_000_000;
const MAX_GROUPS: u64 = 1 << 16;
const MAX_THREADS: u64 = 1536;

/// Class state that a launch reads.
#[derive(Clone, Debug, Default)]
pub(crate) struct Registers(BTreeMap<u32, u32>);
impl Registers {
    pub fn write(&mut self, offset: u32, data: u32) {
        if matches!(
            offset,
            DESCRIPTOR
                | SAMPLER_POOL..=0x1564
                | HEADER_POOL..=0x157c
                | PROGRAM_REGION
                | 0x160c
                | BINDLESS_BANK
        ) {
            self.0.insert(offset, data);
        }
    }
    fn get(&self, offset: u32) -> Option<u32> {
        self.0.get(&offset).copied()
    }
    fn pool(&self, first: u32) -> [Option<u32>; 3] {
        [0, 4, 8].map(|n| self.get(first + n))
    }
}

/// What a launch descriptor says, as far as it is modelled.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Descriptor {
    program: u32,
    grid: [u32; 3],
    group: [u32; 3],
    constants: [Option<(u64, usize)>; 8],
    sampler_index: u32,
}
impl Descriptor {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
            .collect();
        let w: [u32; 64] = words.try_into().map_err(|_| "descriptor-length")?;
        // Version 1.7 is the one of this class.
        if w[18] & 0xff != 0x17 {
            return Err(format!("descriptor-version-{:x}", w[18] & 0xff));
        }
        // A queue, a release of either semaphore, or another launch to follow.
        if w[6] & 0x2f00 != 0 {
            return Err(format!("descriptor-chain-{:x}", w[6] & 0x2f00));
        }
        // Float behaviour that differs from what graphics programs get, and
        // the other layout of shared memory.
        if w[11] & 0x8b00_0000 != 0 {
            return Err(format!("descriptor-mode-{:x}", w[11] & 0x8b00_0000));
        }
        let grid = [w[12], w[13] & 0xffff, w[13] >> 16];
        let group = [w[18] >> 16, w[19] & 0xffff, w[19] >> 16];
        let volume = |v: [u32; 3]| {
            v.iter()
                .try_fold(1u64, |all, &n| all.checked_mul(u64::from(n)))
                .unwrap_or(u64::MAX)
        };
        if volume(grid) > MAX_GROUPS {
            return Err("grid-size".into());
        }
        if volume(group) == 0 || volume(group) > MAX_THREADS {
            return Err("group-size".into());
        }
        Ok(Self {
            program: w[8],
            grid,
            group,
            constants: std::array::from_fn(|i| {
                let (low, high) = (w[29 + 2 * i], w[30 + 2 * i]);
                (w[20] >> i & 1 != 0).then(|| {
                    let address = u64::from(high & 0xff) << 32 | u64::from(low);
                    (address, (high >> 15) as usize)
                })
            }),
            sampler_index: w[11] >> 30 & 1,
        })
    }
}

/// Memory as the launch finds it, with a pin that names its backing.
pub(crate) type Load<'a> = dyn Fn(u64, usize) -> Result<(GpuMemoryRange, Vec<u8>), String> + 'a;

struct Page {
    pin: GpuMemoryRange,
    bytes: Vec<u8>,
    written: Option<Box<[bool; PAGE]>>,
}

struct Threads<'a> {
    load: &'a Load<'a>,
    pages: RefCell<HashMap<u64, Page>>,
    constants: Vec<Option<Vec<u8>>>,
    /// Backing of everything read that is not in a page.
    inputs: RefCell<Vec<GpuMemoryRange>>,
    images: LaunchImages,
    pools: [[Option<u32>; 3]; 2],
    bank: Option<u32>,
    sampler_index: u32,
    /// The first thing that went wrong, which the executor cannot tell.
    reason: RefCell<Option<String>>,
    texture_bytes: Cell<usize>,
}
impl Threads<'_> {
    fn failed<T>(&self, result: Result<T, impl Into<String>>) -> Option<T> {
        result
            .map_err(|why| {
                self.reason.borrow_mut().get_or_insert(why.into());
            })
            .ok()
    }
    /// Visit the parts of a range page by page, as (page, place in the page,
    /// place in the range).
    fn each(
        &self,
        address: u64,
        size: usize,
        visit: &mut dyn FnMut(&mut Page, std::ops::Range<usize>, usize),
    ) -> Result<(), String> {
        address.checked_add(size as u64).ok_or("global-range")?;
        let mut pages = self.pages.borrow_mut();
        let mut done = 0;
        while done < size {
            let at = address + done as u64;
            let (key, start) = (at / PAGE as u64, (at % PAGE as u64) as usize);
            let count = (PAGE - start).min(size - done);
            if !pages.contains_key(&key) {
                if pages.len() >= MAX_PAGES {
                    return Err("global-pages".into());
                }
                let (pin, bytes) = (self.load)(key * PAGE as u64, PAGE)?;
                let written = None;
                pages.insert(
                    key,
                    Page {
                        pin,
                        bytes,
                        written,
                    },
                );
            }
            let page = pages.get_mut(&key).expect("page just loaded");
            visit(page, start..start + count, done);
            done += count;
        }
        Ok(())
    }
    fn image(&self, handle: u16, sample: bool, layer: Option<u32>) -> Option<Arc<Image>> {
        let word = self.failed(
            self.bank
                .and_then(|bank| self.word(bank as u8, u32::from(handle) * 4))
                .ok_or("texture-handle"),
        )?;
        self.failed(self.images.get((handle, layer), || {
            capture_view(
                &self.images,
                self.pools,
                Some(self.sampler_index),
                word,
                sample,
                layer,
                &|address, size, usage| self.input(address, size, usage),
            )
        }))
    }
    fn input(&self, address: u64, size: usize, usage: Snapshot) -> Result<Vec<u8>, &'static str> {
        let total = self.texture_bytes.get() + size;
        if total > 256 * 1024 * 1024 {
            return Err("texture-bytes");
        }
        self.texture_bytes.set(total);
        let (pin, bytes) = (self.load)(address, size).map_err(|_| "texture-memory")?;
        self.inputs.borrow_mut().push(pin);
        if let Snapshot::Level(_, stamp) = usage {
            // These bytes are not compared with those of any other reader.
            stamp.set(0);
        }
        Ok(bytes)
    }
    fn prepare(&self, image: &Image) -> Option<()> {
        self.failed(image.materialize(&self.images, &|a, n, u| self.input(a, n, u)))
    }
    fn word(&self, bank: u8, offset: u32) -> Option<u32> {
        let bytes = self.constants.get(usize::from(bank))?.as_ref()?;
        let at = offset as usize;
        let word = bytes.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(word.try_into().unwrap()))
    }
    /// Written bytes by address. Fails if another address, a constant, a
    /// texture or the program shows them too, since no order is defined then.
    fn writes(self) -> Result<Vec<(u64, Vec<u8>)>, String> {
        let mut pages: Vec<_> = self.pages.into_inner().into_iter().collect();
        pages.sort_unstable_by_key(|p| p.0);
        let inputs = self.inputs.into_inner();
        for (key, page) in pages.iter().filter(|(_, p)| p.written.is_some()) {
            let seen = |pin: &GpuMemoryRange| {
                sets_overlap(page.pin.backing_ranges(), pin.backing_ranges())
            };
            if pages.iter().any(|(k, p)| k != key && seen(&p.pin)) {
                return Err("global-alias".into());
            }
            for input in inputs.iter().filter(|i| seen(i)) {
                // Sharing a page is common. Only written bytes matter.
                for (address, range) in written_ranges(*key, page) {
                    let (part, _) = (self.load)(address, range.len())?;
                    if sets_overlap(part.backing_ranges(), input.backing_ranges()) {
                        return Err("input-overwritten".into());
                    }
                }
            }
        }
        let mut writes: Vec<(u64, Vec<u8>)> = vec![];
        for (key, page) in &pages {
            for (address, range) in written_ranges(*key, page) {
                let bytes = &page.bytes[range];
                match writes.last_mut() {
                    Some((start, run)) if *start + run.len() as u64 == address => {
                        run.extend_from_slice(bytes);
                    }
                    _ => writes.push((address, bytes.to_vec())),
                }
            }
        }
        Ok(writes)
    }
}
/// Runs of written bytes of a page, with the address of each.
fn written_ranges(
    key: u64,
    page: &Page,
) -> impl Iterator<Item = (u64, std::ops::Range<usize>)> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        let written = page.written.as_ref()?;
        let start = at + written[at..].iter().position(|&w| w)?;
        let run = written[start..].iter().position(|&w| !w);
        at = run.map_or(PAGE, |n| start + n);
        Some((key * PAGE as u64 + start as u64, start..at))
    })
}

impl emulator_shader::exec::Environment for Threads<'_> {
    fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
        let mut out = [0; 16];
        out.get(..size)?;
        self.failed(self.each(address, size, &mut |page, place, at| {
            out[at..at + place.len()].copy_from_slice(&page.bytes[place]);
        }))?;
        Some(out)
    }
    fn global_store(&self, address: u64, bytes: &[u8]) -> bool {
        self.failed(self.each(address, bytes.len(), &mut |page, place, at| {
            page.bytes[place.clone()].copy_from_slice(&bytes[at..at + place.len()]);
            let written = page.written.get_or_insert_with(|| Box::new([false; PAGE]));
            written[place].fill(true);
        }))
        .is_some()
    }
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        self.word(bank, offset)
    }
    fn attribute(&self, _attr: u16) -> Option<u32> {
        None
    }
    fn texel_2d(&self, handle: u16, xy: [i32; 2]) -> Option<[f32; 4]> {
        self.texel_lod_2d(handle, xy, 0)
    }
    fn texel_lod_2d(&self, handle: u16, xy: [i32; 2], lod: u32) -> Option<[f32; 4]> {
        let image = self.image(handle, false, None)?;
        let level = self.failed(image.level(lod).ok_or("texel-level"))?;
        self.prepare(level)?;
        self.failed(level.fetch(xy).ok_or("texel"))
    }
    fn texel_array_2d(&self, handle: u16, layer: u32, xy: [i32; 2]) -> Option<[f32; 4]> {
        let image = self.image(handle, false, Some(layer))?;
        self.prepare(&image)?;
        self.failed(image.fetch(xy).ok_or("texel-array"))
    }
    fn texture_size_2d(&self, handle: u16, lod: u32) -> Option<[u32; 2]> {
        // The layers of an array all have one size.
        let view = self.image(handle, false, None);
        let view = view.or_else(|| self.image(handle, false, Some(0)))?;
        Some(view.level(lod)?.size())
    }
    fn texture_2d(
        &self,
        handle: u16,
        x: f32,
        y: f32,
        lod: f32,
        offset: [i32; 2],
    ) -> Option<[f32; 4]> {
        let found = self
            .image(handle, true, None)?
            .sample_with([x, y], offset, lod, &|image| self.prepare(image));
        self.failed(found.ok_or("sample"))
    }
    // No invocation has neighbours here, so an implicit level is the first.
    fn texture_array_2d(
        &self,
        handle: u16,
        layer: u32,
        uv: [f32; 2],
        implicit: bool,
    ) -> Option<[f32; 4]> {
        let image = self.image(handle, true, Some(layer))?;
        if implicit && image.level(1).is_some() {
            return self.failed(Err("sample-array-implicit"));
        }
        let found = image.sample_with(uv, [0; 2], 0., &|image| self.prepare(image));
        self.failed(found.ok_or("sample-array"))
    }
    fn gather_2d(&self, handle: u16, uv: [f32; 2], component: u8) -> Option<[f32; 4]> {
        let image = self.image(handle, true, None)?;
        let found = image.gather(uv, component, &|image| self.prepare(image));
        self.failed(found.ok_or("gather"))
    }
    fn texture_3d(&self, handle: u16, uvw: [f32; 3], bias: Option<f32>) -> Option<[f32; 4]> {
        // Captured volumes have a single level, so a bias cannot select another.
        if bias.is_some_and(|b| !b.is_finite()) {
            return self.failed(Err("sample-volume-bias"));
        }
        let image = self.image(handle, true, None)?;
        self.prepare(&image)?;
        self.failed(image.sample_volume(uvw).ok_or("sample-volume"))
    }
    fn texture_cube(&self, handle: u16, direction: [f32; 3], lod: f32) -> Option<[f32; 4]> {
        let image = self.image(handle, true, None)?;
        let found = image.sample_cube(direction, lod, &|image| self.prepare(image));
        self.failed(found.ok_or("sample-cube"))
    }
}

/// A program and the bytes it was decoded from, up to its last instruction.
struct Known {
    code: Vec<u8>,
    program: Program,
}
thread_local! {
    /// Programs a game launches again and again, the last one used at the end.
    static PROGRAMS: RefCell<Vec<Known>> = RefCell::default();
}
impl Known {
    fn find(threads: &Threads, address: u64) -> Result<Self, String> {
        let mut code = vec![];
        // Its length is not told. It ends where memory does, at the latest.
        while code.len() < PROGRAM_BYTES {
            let at = address.checked_add(code.len() as u64);
            let at = at.ok_or("program-memory")?;
            let size = PAGE - (at % PAGE as u64) as usize;
            let Ok((_, bytes)) = (threads.load)(at, size.min(PROGRAM_BYTES - code.len())) else {
                break;
            };
            code.extend(bytes);
        }
        code.truncate(code.len() / 32 * 32);
        if code.is_empty() {
            return Err("program-memory".into());
        }
        let known = PROGRAMS.with_borrow_mut(|all| {
            let at = all.iter().position(|k| code.starts_with(&k.code))?;
            Some(all.remove(at))
        });
        let known = match known {
            Some(known) => known,
            None => {
                let program = Program::new(&code).map_err(|e| format!("program {e:?}"))?;
                // What follows the last instruction may be other data.
                code.truncate(program.reach().unwrap_or(code.len()));
                Self { code, program }
            }
        };
        let (pin, _) = (threads.load)(address, known.code.len())?;
        threads.inputs.borrow_mut().push(pin);
        Ok(known)
    }
    fn keep(self) {
        PROGRAMS.with_borrow_mut(|all| {
            if all.len() >= 64 {
                all.remove(0);
            }
            all.push(self);
        });
    }
}

/// Run a launch and return what it writes.
pub(crate) fn launch(
    registers: &Registers,
    data: u32,
    load: &Load<'_>,
) -> Result<Vec<(u64, Vec<u8>)>, String> {
    let _timer = crate::layered::phase("compute");
    // Invalidate and schedule. Without the latter nothing would start.
    if data & !3 != 0 || data & 2 == 0 {
        return Err(format!("launch-{data:x}"));
    }
    let address = registers.get(DESCRIPTOR).ok_or("no-descriptor")?;
    let (_, bytes) = load(u64::from(address) << 8, 256)?;
    let descriptor = Descriptor::parse(&bytes)?;
    let region = match (registers.get(PROGRAM_REGION), registers.get(0x160c)) {
        (Some(high @ 0..=255), Some(low)) => u64::from(high) << 32 | u64::from(low),
        _ => return Err("program-region".into()),
    };
    let mut threads = Threads {
        load,
        pages: RefCell::default(),
        constants: vec![],
        inputs: RefCell::default(),
        images: LaunchImages::default(),
        pools: [registers.pool(HEADER_POOL), registers.pool(SAMPLER_POOL)],
        bank: registers.get(BINDLESS_BANK).map(|v| v & 7),
        sampler_index: descriptor.sampler_index,
        reason: RefCell::default(),
        texture_bytes: Cell::new(0),
    };
    for constant in descriptor.constants {
        let bytes = match constant {
            Some((_, size)) if size > 0x1_0000 => return Err("constant-size".into()),
            Some((address, size @ 1..)) => {
                let (pin, bytes) = load(address, size)?;
                threads.inputs.borrow_mut().push(pin);
                Some(bytes)
            }
            Some((_, 0)) | None => None,
        };
        threads.constants.push(bytes);
    }
    let mut known = Known::find(&threads, region + u64::from(descriptor.program))?;
    let mut remaining = MAX_STEPS;
    let [x, y, z] = descriptor.grid;
    for n in 0..x * y * z {
        let group = Group {
            at: [n % x, n / x % y, n / (x * y)],
            size: descriptor.group,
        };
        run_group(&mut known.program, &threads, group, &mut remaining).map_err(|failure| {
            let why = match failure {
                Failure::Program(e) => format!("program {e:?}"),
                Failure::Execution(e) => format!("execution {e:?}"),
            };
            match threads.reason.borrow_mut().take() {
                Some(reason) => format!("{reason}: {why}"),
                None => why,
            }
        })?;
    }
    known.keep();
    threads.writes()
}
