//! Finds fragment programs that store texels only at the position of the
//! fragment itself, in layers known beforehand. Such stores are colour outputs
//! in all but name, and graphics devices handle outputs far better than image
//! writes. Paths may differ in which layers they store.
use crate::{
    cfg::Cfg,
    liveness::effects,
    maxwell::{Decoded, Instr, Listing, Pred, Source, RZ},
    reach::only_registers,
};
use std::collections::BTreeMap;

/// Where the program finds the handle of the image it stores to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreHandle {
    Value(u32),
    Constant { bank: u8, offset: u32 },
}
/// Layer of an image that a program stores to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreTarget {
    pub handle: StoreHandle,
    pub layer: u32,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PixelStores {
    pub targets: Vec<StoreTarget>,
    /// Which target the store at a position in the code writes.
    pub stores: BTreeMap<usize, usize>,
    /// Every fragment stores to every target.
    pub complete: bool,
}

/// Storage-image targets resolved when stores use arbitrary coordinates,
/// dynamic layers, or `SurfaceMax`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageStores {
    pub handles: Vec<StoreHandle>,
    /// Which entry of `handles` each store/max instruction writes.
    pub targets: BTreeMap<usize, usize>,
    /// True if any instruction is `SurfaceStore`, whose encoding depends on format.
    pub has_store: bool,
    /// Bitmask of `handles` targeted by `SurfaceMax`, which require integer formats.
    pub max_mask: u32,
}
/// Every device has this many colour outputs.
pub const MAX_STORE_TARGETS: usize = 4;

/// What is certain about a register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Known {
    Nothing,
    Value(u32),
    Constant {
        bank: u8,
        offset: u32,
    },
    /// Window position of the fragment's centre along x or y.
    Center(u8),
    /// Integer pixel position along x or y.
    Pixel(u8),
}
type Registers = [Known; 256];

fn after(instr: Instr, known: &Registers) -> Option<(u8, Known)> {
    let source = |b: Source| match b {
        Source::Reg(r) => known[usize::from(r)],
        Source::Cbuf { bank, offset } => Known::Constant { bank, offset },
        Source::Imm20(_) => Known::Nothing,
    };
    Some(match instr {
        Instr::Mov {
            d,
            b: Source::Imm20(i),
            lanes: 15,
        } => (d, Known::Value(Source::imm_i32(i) as u32)),
        Instr::Mov { d, b, lanes: 15 } => (d, source(b)),
        Instr::Mov32i { d, imm, lanes: 15 } => (d, Known::Value(imm)),
        Instr::Ipa {
            d,
            attr: attr @ (0x70 | 0x74),
            index: RZ,
            mode: 0,
            sample: 0,
            sat: false,
            ..
        } => (d, Known::Center(((attr - 0x70) / 4) as u8)),
        // Half a pixel past an integer, so both roundings remove the half.
        // Positions are far below the range where conversions saturate.
        Instr::F2i {
            d,
            b,
            narrow: false,
            round: 1 | 3,
            neg: false,
            ..
        } => match source(b) {
            Known::Center(axis) => (d, Known::Pixel(axis)),
            _ => (d, Known::Nothing),
        },
        Instr::LoadConstant {
            d,
            a: RZ,
            bank,
            offset,
            size: 4,
        } if offset >= 0 && offset % 4 == 0 => (
            d,
            Known::Constant {
                bank,
                offset: offset as u32,
            },
        ),
        _ => return None,
    })
}

/// Registers an instruction may write. None if it is not certain.
pub(crate) fn written(instr: Instr) -> Option<[u8; 4]> {
    let first = |a: u8, n: u32| {
        [0, 1, 2, 3].map(|i| {
            if u32::from(i) < n {
                a.saturating_add(i)
            } else {
                RZ
            }
        })
    };
    let pairs = |a: u8, b: u8| [a, a.saturating_add(1), b, b.saturating_add(1)];
    // Scalar forms fill one pair and then the other, as far as they go.
    let scalar = |a: u8, b: u8, mask: u8| {
        let mut all = pairs(a, b);
        if let Some(parts) = crate::exec::texs_components(mask, b != RZ) {
            all[parts.len()..].fill(RZ);
        }
        all
    };
    Some(match instr {
        Instr::SurfaceStore { .. }
        | Instr::SurfaceMax { .. }
        | Instr::Kill
        | Instr::Brx { .. }
        | Instr::Csetp { .. } => [RZ; 4],
        // Those that also write flags or a predicate, or take a carry.
        Instr::Iadd { d, .. }
        | Instr::Extend { d, .. }
        | Instr::Xmad { d, .. }
        | Instr::Shfl { d, .. }
        | Instr::Ipa { d, .. }
        | Instr::Mov { d, .. }
        | Instr::DoubleToFloat { d, .. } => [d, RZ, RZ, RZ],
        Instr::Int64ToDouble { d, .. } => pairs(d, RZ),
        Instr::Texs { d0, d1, mask, .. }
        | Instr::Tlds2d { d0, d1, mask, .. }
        | Instr::TldsArray { d0, d1, mask, .. } => scalar(d0, d1, mask),
        Instr::Tld4s { d0, d1, .. } => pairs(d0, d1),
        Instr::Tex { d, mask, .. }
        | Instr::Tld4 { d, mask, .. }
        | Instr::TextureSize { d, mask, .. } => first(d, mask.count_ones()),
        Instr::LoadGlobal { d, kind, .. } => first(
            d,
            match kind {
                0..=4 => 1,
                5 => 2,
                _ => 4,
            },
        ),
        Instr::LoadConstant { d, size, .. } => first(d, if size <= 4 { 1 } else { 2 }),
        Instr::HalfMad { d, .. } | Instr::HalfPair { d, .. } => [d, RZ, RZ, RZ],
        // The analysis below reads only the destination.
        other => [effects(other)?.0, RZ, RZ, RZ],
    })
}

/// Never changes a predicate. Not every such instruction is listed.
fn keeps_predicates(instr: Instr) -> bool {
    only_registers(instr)
        || matches!(
            instr,
            Instr::Nop
                | Instr::Depbar
                | Instr::SurfaceMax { .. }
                | Instr::Mov { .. }
                | Instr::Mov32i { .. }
                | Instr::F2i { .. }
                | Instr::F2f { .. }
                | Instr::I2f { .. }
                | Instr::Fadd { .. }
                | Instr::Fadd32i { .. }
                | Instr::Fmul { .. }
                | Instr::Fmul32i { .. }
                | Instr::Ffma { .. }
                | Instr::Fmnmx { .. }
                | Instr::Mufu { .. }
                | Instr::Iadd32i { .. }
                | Instr::Iadd3 { .. }
                | Instr::Iscadd { cc: false, .. }
                | Instr::Shift { .. }
                | Instr::Lop32i { .. }
                | Instr::Xmad { .. }
        )
}

/// What is certain within a block. Compilers replace short branches by guards,
/// so a guarded store often has operands set under the same guard.
struct Within {
    always: Registers,
    /// What else is certain when a guard holds, whose predicate has not
    /// changed since.
    under: Vec<(Pred, Registers)>,
}
impl Within {
    fn new(always: Registers) -> Self {
        Self {
            always,
            under: vec![],
        }
    }
    /// Values that an instruction with this guard finds when it runs.
    fn seen_by(&self, guard: Pred) -> &Registers {
        let under = self.under.iter().find(|(g, _)| *g == guard);
        under.map_or(&self.always, |(_, known)| known)
    }
    fn step(&mut self, d: Decoded) {
        let guard = d.guard;
        if !guard.is_always() && !self.under.iter().any(|(g, _)| *g == guard) {
            self.under.push((guard, self.always));
        }
        for (g, known) in &mut self.under {
            // Does not run where the opposite guard holds.
            if guard.is_always() || *g == guard || g.index != guard.index {
                step(d.instr, guard.is_always() || *g == guard, known);
            }
        }
        step(d.instr, guard.is_always(), &mut self.always);
        if !keeps_predicates(d.instr) {
            self.under.clear();
        }
    }
}

fn step(instr: Instr, always: bool, known: &mut Registers) {
    let result = after(instr, known);
    let old = result.map(|(d, _)| known[usize::from(d)]);
    match written(instr) {
        Some(all) => all
            .into_iter()
            .for_each(|r| known[usize::from(r)] = Known::Nothing),
        None if result.is_none() => *known = [Known::Nothing; 256],
        None => {}
    }
    if let Some((d, value)) = result {
        known[usize::from(d)] = if always || old == Some(value) {
            value
        } else {
            Known::Nothing
        };
    }
    known[usize::from(RZ)] = Known::Value(0);
}

fn analyze_known(listing: &Listing, cfg: &Cfg) -> BTreeMap<usize, Registers> {
    let mut start = [Known::Nothing; 256];
    start[usize::from(RZ)] = Known::Value(0);
    // States only ever lose knowledge, so this ends.
    let mut entry = BTreeMap::from([(cfg.entry(), start)]);
    let mut work = vec![cfg.entry()];
    while let Some(at) = work.pop() {
        let mut within = Within::new(entry[&at]);
        for &(_, d) in &listing.instructions[cfg.blocks[&at].instructions.clone()] {
            within.step(d);
        }
        let known = within.always;
        for next in cfg.successors(at) {
            let old = entry.get(&next).copied();
            let mut merged = old.unwrap_or(known);
            for (m, k) in merged.iter_mut().zip(known) {
                if *m != k {
                    *m = Known::Nothing;
                }
            }
            if old != Some(merged) {
                entry.insert(next, merged);
                work.push(next);
            }
        }
    }
    entry
}

fn resolve_handle(known: &Registers, handle_reg: u8) -> Result<StoreHandle, &'static str> {
    match known[usize::from(handle_reg)] {
        Known::Value(v) if handle_reg != RZ => Ok(StoreHandle::Value(v)),
        Known::Constant { bank, offset } => Ok(StoreHandle::Constant { bank, offset }),
        _ => Err("store-handle"),
    }
}

/// All stores of a program, or why one of them does not fit.
pub fn pixel_stores(listing: &Listing, cfg: &Cfg) -> Result<PixelStores, &'static str> {
    let entry = analyze_known(listing, cfg);
    let mut found = PixelStores {
        complete: true,
        ..PixelStores::default()
    };
    let mut discards = false;
    // Blocks that nothing reaches have no state.
    for (start, known) in &entry {
        let block = &cfg.blocks[start];
        let mut within = Within::new(*known);
        for &(at, d) in &listing.instructions[block.instructions.clone()] {
            let (value, coord, handle_reg) = match d.instr {
                Instr::SurfaceStore {
                    value: value @ ..=251,
                    coord: coord @ ..=252,
                    dimension: 4,
                    raw: false,
                    mask: 15,
                    bounds: 0,
                    handle: None,
                    handle_reg,
                } => (value, usize::from(coord), handle_reg),
                Instr::SurfaceStore { .. } | Instr::SurfaceMax { .. } => return Err("store-form"),
                instr => {
                    discards |= instr == Instr::Kill;
                    within.step(d);
                    continue;
                }
            };
            debug_assert!(value < RZ);
            let known = within.seen_by(d.guard);
            let position = [known[coord], known[coord + 1]];
            if position != [Known::Pixel(0), Known::Pixel(1)] {
                return Err("store-coordinate");
            }
            let Known::Value(layer) = known[coord + 2] else {
                return Err("store-layer");
            };
            let handle = resolve_handle(known, handle_reg)?;
            let target = StoreTarget { handle, layer };
            let index = match found.targets.iter().position(|t| *t == target) {
                Some(index) => index,
                None if found.targets.len() == MAX_STORE_TARGETS => return Err("store-targets"),
                None => {
                    found.targets.push(target);
                    found.targets.len() - 1
                }
            };
            found.stores.insert(at, index);
            found.complete &= cfg.blocks.len() == 1 && d.guard.is_always();
        }
    }
    // A discard would take an output back, but not an earlier store.
    if discards && !found.stores.is_empty() {
        return Err("store-discard");
    }
    Ok(found)
}

/// Collect `SurfaceStore` and `SurfaceMax` handles for storage-image execution.
pub fn storage_stores(listing: &Listing, cfg: &Cfg) -> Result<Option<StorageStores>, &'static str> {
    let entry = analyze_known(listing, cfg);
    let mut found = StorageStores::default();
    for (start, known) in &entry {
        let block = &cfg.blocks[start];
        let mut within = Within::new(*known);
        for &(at, d) in &listing.instructions[block.instructions.clone()] {
            let (handle_reg, is_store) = match d.instr {
                Instr::SurfaceStore {
                    value: ..=251,
                    coord: ..=252,
                    dimension: 4,
                    raw: false,
                    mask: 15,
                    bounds: 0,
                    handle: None,
                    handle_reg,
                } if handle_reg != RZ => (handle_reg, true),
                Instr::SurfaceMax {
                    coord: ..=252,
                    handle_reg,
                    ..
                } if handle_reg != RZ => (handle_reg, false),
                Instr::SurfaceStore { .. } | Instr::SurfaceMax { .. } => return Err("store-form"),
                _ => {
                    within.step(d);
                    continue;
                }
            };
            let handle = resolve_handle(within.seen_by(d.guard), handle_reg)?;
            let index = match found.handles.iter().position(|h| *h == handle) {
                Some(index) => index,
                None if found.handles.len() == MAX_STORE_TARGETS => return Err("store-targets"),
                None => {
                    found.handles.push(handle);
                    found.handles.len() - 1
                }
            };
            found.targets.insert(at, index);
            if is_store {
                found.has_store = true;
            } else {
                found.max_mask |= 1 << index;
            }
        }
    }
    Ok((!found.targets.is_empty()).then_some(found))
}
