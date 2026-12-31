//! Diagnostic record of where floating-point NaN values first appear.
//!
//! Only an operation that yields NaN from operands that are not NaN counts.
//! Records hold addresses, operation names and operand classes, never values.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

const MAX_SITES: usize = 24;

#[derive(Clone, Debug)]
pub struct NanSite {
    pub pc: u64,
    pub operation: &'static str,
    pub operands: [&'static str; 3],
    pub count: u64,
}

/// Address of the instruction being executed (one interpreter runs at a time;
/// a race could only mislabel a diagnostic).
static PC: AtomicU64 = AtomicU64::new(0);
static SITES: Mutex<Vec<NanSite>> = Mutex::new(Vec::new());

fn class(value: f64) -> &'static str {
    if value.is_nan() {
        "nan"
    } else if value.is_infinite() {
        "infinite"
    } else if value == 0.0 {
        "zero"
    } else if value < 0.0 {
        "negative"
    } else {
        "positive"
    }
}

/// The first distinct sites in execution order, each with its total count.
pub fn nan_sites() -> Vec<NanSite> {
    SITES.lock().map(|s| s.clone()).unwrap_or_default()
}

#[inline(always)]
pub(crate) fn at(pc: u64) {
    PC.store(pc, Relaxed);
}

#[inline(always)]
pub(crate) fn check(operation: &'static str, result: f64, operands: [f64; 3]) {
    if result.is_nan() {
        record(operation, operands);
    }
}

#[cold]
#[inline(never)]
fn record(operation: &'static str, operands: [f64; 3]) {
    if operands.iter().any(|v| v.is_nan()) {
        return;
    }
    let pc = PC.load(Relaxed);
    let Ok(mut sites) = SITES.lock() else { return };
    if let Some(site) = sites.iter_mut().find(|s| s.pc == pc) {
        site.count += 1;
    } else if sites.len() < MAX_SITES {
        sites.push(NanSite {
            pc,
            operation,
            operands: operands.map(class),
            count: 1,
        });
    }
}
