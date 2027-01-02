//! Bounded value-only uploads and resumable execution of user-selected static NROs.
use crate::{quote, EngineReport, REPORT_CAPACITY};
use emulator_loader::NroImage;
use emulator_session::{Machine, RunOutcome, Session, Setup, GUEST_MEMORY};
use std::cell::RefCell;
use std::rc::Rc;

pub type ProgramFrameCallback =
    extern "C" fn(width: u32, height: u32, format: u32, pixels: *const u8, len: u32) -> u32;

thread_local! {
    static FRAME_CALLBACK: RefCell<Option<ProgramFrameCallback>> = const { RefCell::new(None) };
    static DISPLAY: RefCell<DisplayStats> = RefCell::default();
}

#[derive(Default, Debug, Clone, Copy)]
struct DisplayStats {
    queued: u64,
    resolved: u64,
    submitted: u64,
    presented: u64,
    skipped: u64,
    failed: u64,
    first_issue: Option<&'static str>,
}

#[derive(Debug)]
struct ProgramGraphicsBackend;

impl emulator_services::DisplayBackend for ProgramGraphicsBackend {
    fn present(
        &self,
        image: Result<emulator_services::DisplayImage, &'static str>,
    ) -> Result<(), String> {
        let result = (|| {
            DISPLAY.with(|f| f.borrow_mut().queued += 1);
            let image = image?;
            let (w, h) = (image.width, image.height);
            if !(1..=4096).contains(&w)
                || !(1..=4096).contains(&h)
                || image.pixels.len() != (w * h * 4) as usize
            {
                return Err("Invalid VI pixel payload");
            }
            DISPLAY.with(|f| f.borrow_mut().resolved += 1);
            let Some(callback) = FRAME_CALLBACK.with(|cb| *cb.borrow()) else {
                return Ok(Some("No Android surface"));
            };
            DISPLAY.with(|f| f.borrow_mut().submitted += 1);
            match callback(w, h, image.bgra as u32, image.pixels.as_ptr(), w * h * 4) {
                0 => Ok(None),
                2 => Ok(Some("No Android surface")),
                // It went away during this frame, as when the user leaves.
                3 => Ok(Some("Android surface lost")),
                _ => Err("Android frame presentation failed"),
            }
        })();
        DISPLAY.with(|f| {
            let mut f = f.borrow_mut();
            match result {
                Ok(None) => f.presented += 1,
                Ok(Some(why)) => {
                    f.skipped += 1;
                    f.first_issue.get_or_insert(why);
                }
                Err(reason) => {
                    f.failed += 1;
                    f.first_issue.get_or_insert(reason);
                }
            }
        });
        result.map(|_| ()).map_err(str::to_owned)
    }
}
const MAX_FILE: usize = 32 * 1024 * 1024;
const MAX_INSTRUCTIONS: u64 = 2_000_000;
/// Longest single slice of an owned NRO, and the granularity at which a package
/// run checks its clock. Matches the headless runner.
const SLICE: u32 = 4096;
/// Bounds of one package run. The clock normally ends it long before the budget.
const MAX_PACKAGE_BUDGET: u32 = 1 << 26;
const MAX_PACKAGE_MILLIS: u32 = 1000;
const DRIFT: &[u8] = include_bytes!("../../../examples/homebrew/drift.nro");
const CONTROLS: u64 = emulator_session::LOAD_BASE + 0x44f0;
const CATCH: &[u8] = include_bytes!("../../../examples/homebrew/catch.nro");

#[repr(C)]
pub struct ProgramChunk {
    pub length: u32,
    pub bytes: [u8; 4096],
}

#[cfg(unix)]
struct MmapFile {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

#[cfg(unix)]
unsafe impl Send for MmapFile {}
#[cfg(unix)]
unsafe impl Sync for MmapFile {}

#[cfg(unix)]
impl MmapFile {
    fn open(path: &std::path::Path) -> std::io::Result<Self> {
        use std::os::unix::io::AsRawFd;

        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        let len = meta.len() as usize;
        if len == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "File is empty",
            ));
        }

        extern "C" {
            fn mmap(
                addr: *mut std::ffi::c_void,
                length: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                offset: i64,
            ) -> *mut std::ffi::c_void;
        }
        const PROT_READ: i32 = 1;
        const MAP_PRIVATE: i32 = 2;
        let map_failed = !0usize as *mut std::ffi::c_void;

        let fd = file.as_raw_fd();
        let ptr = unsafe { mmap(std::ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0) };
        if ptr == map_failed {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

#[cfg(unix)]
impl Drop for MmapFile {
    fn drop(&mut self) {
        let map_failed = !0usize as *mut std::ffi::c_void;
        if !self.ptr.is_null() && self.ptr != map_failed {
            extern "C" {
                fn munmap(addr: *mut std::ffi::c_void, length: usize) -> i32;
            }
            unsafe {
                munmap(self.ptr, self.len);
            }
        }
    }
}

enum ProgramBacking {
    Heap(Vec<u8>),
    #[cfg(unix)]
    Mmap(MmapFile),
}

impl std::ops::Deref for ProgramBacking {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            ProgramBacking::Heap(v) => v.as_slice(),
            #[cfg(unix)]
            ProgramBacking::Mmap(m) => m.as_slice(),
        }
    }
}

impl AsRef<[u8]> for ProgramBacking {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl<T: AsRef<[u8]>> PartialEq<T> for ProgramBacking {
    fn eq(&self, other: &T) -> bool {
        self.as_slice() == other.as_ref()
    }
}

impl ProgramBacking {
    fn as_slice(&self) -> &[u8] {
        self
    }
}

struct Program {
    expected: usize,
    bytes: ProgramBacking,
    session: Option<Session>,
    last: String,
    source_dir: Option<std::path::PathBuf>,
    is_package: bool,
    drift: bool,
    /// Render with the trial assumptions of `layered_policy`. Packages only,
    /// and only when the caller asked for it at start.
    experimental: bool,
    /// Rejections this thread had recorded before the session started.
    earlier_errors: std::collections::BTreeMap<String, u64>,
    /// Count of rejections and skipped draws `rejection` was built for, and its fixed category names.
    rejection: (u64, String),
    gpu_submits: Rc<std::cell::Cell<u64>>,
    gpu_stats: Rc<std::cell::Cell<emulator_services::ChannelStats>>,
}
thread_local! { static PROGRAM: RefCell<Option<Program>> = const { RefCell::new(None) }; }

fn discover_keys(source_dir: Option<&std::path::Path>) -> emulator_crypto::keys::KeyFile {
    let mut keys = emulator_crypto::keys::KeyFile::default();
    let mut prod_paths = Vec::new();
    let mut title_paths = Vec::new();

    if let Some(dir) = source_dir {
        prod_paths.push(dir.join("keys/prod.keys"));
        prod_paths.push(dir.join("prod.keys"));
        title_paths.push(dir.join("keys/title.keys"));
        title_paths.push(dir.join("title.keys"));
        if let Some(parent) = dir.parent() {
            prod_paths.push(parent.join("keys/prod.keys"));
            prod_paths.push(parent.join("prod.keys"));
            title_paths.push(parent.join("keys/title.keys"));
            title_paths.push(parent.join("title.keys"));
        }
    }

    for p in [
        "/data/user/0/com.algosculptor.emulator.gpulab/files/keys/prod.keys",
        "/data/user/0/com.algosculptor.emulator.gpulab/files/prod.keys",
        "/data/data/com.algosculptor.emulator.gpulab/files/keys/prod.keys",
        "/data/data/com.algosculptor.emulator.gpulab/files/prod.keys",
        "/sdcard/switch/prod.keys",
        "/storage/emulated/0/switch/prod.keys",
        "/sdcard/Download/prod.keys",
        "/storage/emulated/0/Download/prod.keys",
        "/sdcard/Documents/prod.keys",
        "/storage/emulated/0/Documents/prod.keys",
        "/sdcard/Android/data/org.yuzu.yuzu_emu/files/keys/prod.keys",
        "/storage/emulated/0/Android/data/org.yuzu.yuzu_emu/files/keys/prod.keys",
        "/sdcard/Android/data/dev.lemon.lemon_emu/files/keys/prod.keys",
        "/storage/emulated/0/Android/data/dev.lemon.lemon_emu/files/keys/prod.keys",
        "/sdcard/Android/data/org.suyu.suyu_emu/files/keys/prod.keys",
        "/storage/emulated/0/Android/data/org.suyu.suyu_emu/files/keys/prod.keys",
        "/sdcard/Android/data/org.sudachi.sudachi_emu/files/keys/prod.keys",
        "/storage/emulated/0/Android/data/org.sudachi.sudachi_emu/files/keys/prod.keys",
        "prod.keys",
        "keys.dat",
        "/root/.switch/prod.keys",
        "/data/local/tmp/prod.keys",
    ] {
        prod_paths.push(std::path::PathBuf::from(p));
    }

    for p in [
        "/data/user/0/com.algosculptor.emulator.gpulab/files/keys/title.keys",
        "/data/user/0/com.algosculptor.emulator.gpulab/files/title.keys",
        "/data/data/com.algosculptor.emulator.gpulab/files/keys/title.keys",
        "/data/data/com.algosculptor.emulator.gpulab/files/title.keys",
        "/sdcard/switch/title.keys",
        "/storage/emulated/0/switch/title.keys",
        "/sdcard/Download/title.keys",
        "/storage/emulated/0/Download/title.keys",
        "/sdcard/Documents/title.keys",
        "/storage/emulated/0/Documents/title.keys",
        "/sdcard/Android/data/org.yuzu.yuzu_emu/files/keys/title.keys",
        "/storage/emulated/0/Android/data/org.yuzu.yuzu_emu/files/keys/title.keys",
        "/sdcard/Android/data/dev.lemon.lemon_emu/files/keys/title.keys",
        "/storage/emulated/0/Android/data/dev.lemon.lemon_emu/files/keys/title.keys",
        "/sdcard/Android/data/org.suyu.suyu_emu/files/keys/title.keys",
        "/storage/emulated/0/Android/data/org.suyu.suyu_emu/files/keys/title.keys",
        "/sdcard/Android/data/org.sudachi.sudachi_emu/files/keys/title.keys",
        "/storage/emulated/0/Android/data/org.sudachi.sudachi_emu/files/keys/title.keys",
        "title.keys",
        "/root/.switch/title.keys",
        "/data/local/tmp/title.keys",
    ] {
        title_paths.push(std::path::PathBuf::from(p));
    }

    for pth in &prod_paths {
        if let Ok(data) = std::fs::read(pth) {
            let kf = emulator_crypto::keys::KeyFile::parse_lenient(&data);
            if kf.entry_count() > 0 {
                keys.merge(&kf);
            }
        }
    }

    for pth in &title_paths {
        if let Ok(data) = std::fs::read(pth) {
            let kf = emulator_crypto::keys::KeyFile::parse_lenient(&data);
            if kf.entry_count() > 0 {
                keys.merge(&kf);
            }
        }
    }

    keys
}
/// Run `f` with the rendering rules this session was started with. Without the
/// explicit experimental flag, unconfirmed state stays an explicit refusal.
/// With it, draws that cannot be done yet are left out, counted and named.
fn with_policy<T>(experimental: bool, first: bool, f: impl FnOnce() -> T) -> T {
    match (experimental, first) {
        (false, _) => f(),
        (true, true) => {
            emulator_services::skip_refused_draws(|| emulator_services::layered_policy(true, f))
        }
        (true, false) => {
            emulator_services::skip_refused_draws(|| emulator_services::layered_resume(true, f))
        }
    }
}
/// Categories of the submits refused since `earlier`, never error arguments.
fn rejection_summary(earlier: &std::collections::BTreeMap<String, u64>) -> String {
    let mut reasons = std::collections::BTreeMap::new();
    for (error, (count, _)) in emulator_services::nv_submit_errors() {
        let new = count.saturating_sub(earlier.get(&error).copied().unwrap_or(0));
        if new != 0 {
            *reasons
                .entry(emulator_services::rejection_category(&error))
                .or_insert(0u64) += new;
        }
    }
    let mut list: Vec<String> = reasons.iter().map(|(r, n)| format!("{r} x{n}")).collect();
    let skipped = emulator_services::skipped_draws();
    if skipped != 0 {
        list.push(format!("skipped draws x{skipped}"));
    }
    let draws = emulator_services::refused_draws();
    list.extend(draws.iter().map(|(r, n)| format!("draw [{r}] x{n}")));
    list.join(", ").chars().take(512).collect()
}
/// Unconfirmed assumptions the session's rendering has relied on so far.
fn assumptions() -> String {
    let stats = emulator_services::layered_stats();
    let used: Vec<&str> = stats
        .iter()
        .filter(|(name, n)| {
            **n != 0 && (name.starts_with("assumed-") || name.starts_with("experimental-"))
        })
        .map(|(name, _)| *name)
        .collect();
    used.join(" ").chars().take(1024).collect()
}
/// Host milliseconds spent per rendering phase so far, largest first. Phases
/// nest, so they do not add up to the running time.
fn timings() -> String {
    let mut times: Vec<_> = emulator_services::render_times()
        .into_iter()
        .map(|(name, (time, count))| (time.as_millis(), name, count))
        .collect();
    times.sort_unstable_by(|a, b| b.cmp(a));
    let text: Vec<String> = times
        .iter()
        .take(24)
        .map(|(ms, name, count)| format!("{name}={ms}/{count}"))
        .collect();
    text.join(" ")
}
/// The next lines of a finished light survey, once. A report has little room,
/// so one survey takes some reports.
fn survey() -> String {
    const ROOM: usize = 4096;
    thread_local! {
        static LEFT: RefCell<std::collections::VecDeque<String>> = RefCell::default();
    }
    LEFT.with_borrow_mut(|left| {
        left.extend(emulator_gpu::take_survey());
        let mut text = String::new();
        while left.front().is_some_and(|l| text.len() + l.len() < ROOM) {
            text.extend(left.pop_front());
            text.push('\n');
        }
        text
    })
}
/// Ways for a draw to leave no trace, and where odd state came from.
const TOLD: [&str; 9] = [
    "assumed-swizzle-unset",
    "captured-known",
    "captured-shared",
    "captured-shared-differs",
    "degenerate-draw",
    "empty-instance",
    "swizzle-zero-replayed",
    "swizzle-zero-sent",
    "unlayered-instanced-stream",
];
/// What the host graphics device drew, checked or declined, why vertex
/// programs ran here, and the time it took. Failed checks come first, and
/// what is known about them.
fn device_draws() -> String {
    let mut notes: Vec<_> = emulator_services::layered_stats()
        .into_iter()
        .filter_map(|(name, n)| {
            let vertices = (name.starts_with("vertices-") || TOLD.contains(&name)).then_some(name);
            Some((name.strip_prefix("accel").or(vertices)?, n))
        })
        .map(|(name, n)| {
            let name = name.trim_start_matches('-');
            let rank = match name {
                _ if name.starts_with("check-bad") => 0,
                _ if name.starts_with("wrong") => 1,
                _ if name.starts_with("check-good") => 3,
                _ => 2,
            };
            (rank, std::cmp::Reverse(n), name)
        })
        .collect();
    notes.sort_unstable();
    let notes = notes.iter().map(|(_, n, name)| format!("{name}={}", n.0));
    let times = emulator_services::render_times()
        .into_iter()
        .filter(|(name, _)| name.starts_with("accel"))
        .map(|(name, (time, count))| format!("{name}-ms={}/{count}", time.as_millis()));
    times
        .chain(notes)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(8000)
        .collect()
}
fn error(message: &str) -> String {
    format!(
        "{{\"ok\":false,\"state\":\"error\",\"error\":{}}}",
        quote(&message.chars().take(512).collect::<String>())
    )
}
/// Where the last panic of this process happened and what it said.
static PANIC: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Remember every panic from now on, because the report of one that reached
/// the boundary is all that a phone shows of it.
fn watch_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let earlier = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let place = info.location().map_or(String::new(), |l| {
                // Without the directories of the machine that built it.
                let file = l.file();
                let short = file.rfind("crates/").or_else(|| file.rfind("library/"));
                format!(" at {}:{}", &file[short.unwrap_or(0)..], l.line())
            });
            let payload = info.payload();
            let said = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("");
            let said: String = said.chars().take(240).collect();
            if let Ok(mut last) = PANIC.lock() {
                *last = format!("{place}: {said}");
            }
            earlier(info);
        }));
    });
}
fn report(f: impl FnOnce() -> Result<String, String>) -> EngineReport {
    watch_panics();
    let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| {
            let place = PANIC.lock().map_or(String::new(), |p| p.clone());
            Err(format!("Program boundary panic{place}"))
        })
        .unwrap_or_else(|e| error(&e));
    let text = if text.len() > REPORT_CAPACITY {
        error("Program response limit exceeded")
    } else {
        text
    };
    let mut out = EngineReport {
        abi_version: 2,
        length: text.len() as u32,
        bytes: [0; REPORT_CAPACITY],
    };
    out.bytes[..text.len()].copy_from_slice(text.as_bytes());
    out
}
fn access(f: impl FnOnce(&mut Program) -> Result<String, String>) -> EngineReport {
    report(|| {
        PROGRAM.with(|cell| {
            let mut state = cell
                .try_borrow_mut()
                .map_err(|_| "Program boundary busy".to_string())?;
            f(state
                .as_mut()
                .ok_or_else(|| "No program on this thread".to_string())?)
        })
    })
}
#[no_mangle]
pub extern "C" fn emulator_program_begin_v1(length: u32) -> u32 {
    std::panic::catch_unwind(|| {
        PROGRAM.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return 1;
            };
            if state.is_some() || !(128..=MAX_FILE).contains(&(length as usize)) {
                return 1;
            }
            let mut bytes = Vec::new();
            if bytes.try_reserve_exact(length as usize).is_err() {
                return 1;
            }
            *state = Some(Program {
                expected: length as usize,
                bytes: ProgramBacking::Heap(bytes),
                session: None,
                last: String::new(),
                source_dir: None,
                is_package: false,
                drift: false,
                experimental: false,
                earlier_errors: Default::default(),
                rejection: Default::default(),
                gpu_submits: Rc::default(),
                gpu_stats: Rc::default(),
            });
            0
        })
    })
    .unwrap_or(1)
}
#[no_mangle]
pub extern "C" fn emulator_program_append_v1(chunk: ProgramChunk) -> u32 {
    std::panic::catch_unwind(|| {
        PROGRAM.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return 1;
            };
            let Some(p) = state.as_mut() else {
                return 1;
            };
            let n = chunk.length as usize;
            if n == 0
                || n > 4096
                || p.session.is_some()
                || !p.last.is_empty()
                || n > p.expected.saturating_sub(p.bytes.len())
            {
                return 1;
            }
            if let ProgramBacking::Heap(ref mut b) = p.bytes {
                b.extend_from_slice(&chunk.bytes[..n]);
                0
            } else {
                1
            }
        })
    })
    .unwrap_or(1)
}

#[no_mangle]
pub extern "C" fn emulator_program_open_file_v1(path: *const std::os::raw::c_char) -> u32 {
    std::panic::catch_unwind(|| {
        if path.is_null() {
            return 1;
        }
        let c_str = unsafe { std::ffi::CStr::from_ptr(path) };
        let Ok(path_str) = c_str.to_str() else {
            return 1;
        };
        let file_path = std::path::Path::new(path_str);
        let Ok(metadata) = std::fs::metadata(file_path) else {
            return 1;
        };
        let file_len = metadata.len();
        const MAX_PATH_FILE: u64 = 64 * 1024 * 1024 * 1024; // 64 GiB
        if file_len < 128 || file_len > MAX_PATH_FILE {
            return 1;
        }
        PROGRAM.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return 1;
            };
            if state.is_some() {
                return 1;
            }
            let src_dir = file_path.parent().map(|p| p.to_path_buf());
            #[cfg(unix)]
            {
                if let Ok(mmap) = MmapFile::open(file_path) {
                    *state = Some(Program {
                        expected: file_len as usize,
                        bytes: ProgramBacking::Mmap(mmap),
                        session: None,
                        last: String::new(),
                        source_dir: src_dir.clone(),
                        is_package: false,
                        drift: false,
                        experimental: false,
                        earlier_errors: Default::default(),
                        rejection: Default::default(),
                        gpu_submits: Rc::default(),
                        gpu_stats: Rc::default(),
                    });
                    return 0;
                }
            }
            if file_len <= (64 * 1024 * 1024) {
                if let Ok(bytes) = std::fs::read(file_path) {
                    *state = Some(Program {
                        expected: file_len as usize,
                        bytes: ProgramBacking::Heap(bytes),
                        session: None,
                        last: String::new(),
                        source_dir: src_dir,
                        is_package: false,
                        drift: false,
                        experimental: false,
                        earlier_errors: Default::default(),
                        rejection: Default::default(),
                        gpu_submits: Rc::default(),
                        gpu_stats: Rc::default(),
                    });
                    return 0;
                }
            }
            1
        })
    })
    .unwrap_or(1)
}
/// Measures this machine, without a program.
#[no_mangle]
pub extern "C" fn emulator_bench_v1() -> EngineReport {
    report(|| emulator_session::bench::run().map(|results| results.to_string()))
}
#[no_mangle]
pub extern "C" fn emulator_program_inspect_v1() -> EngineReport {
    access(|p| {
        if p.bytes.len() != p.expected || p.session.is_some() || !p.last.is_empty() {
            return Err("Incomplete or already-started program".into());
        }
        if p.bytes.starts_with(b"PFS0") || p.bytes.starts_with(b"HFS0") {
            let _nsp =
                emulator_loader::nsp::NspArchive::parse(&p.bytes).map_err(|e| e.to_string())?;
            return Ok(format!(
                "{{\"ok\":true,\"state\":\"ready\",\"format\":\"NSP\",\"fileBytes\":{},\"memoryBytes\":{},\"mode\":\"package\",\"error\":\"\"}}",
                p.expected, p.expected
            ));
        }
        let image = NroImage::parse(&p.bytes).map_err(|e| e.to_string())?;
        let memory: usize = image.segments().iter().map(|s| s.memory_size).sum();
        Ok(format!("{{\"ok\":true,\"state\":\"ready\",\"format\":\"NRO0\",\"fileBytes\":{},\"memoryBytes\":{},\"mode\":{},\"error\":\"\"}}",
            p.expected,memory,quote(if p.bytes==CATCH {"catch"} else {"static"})))
    })
}
#[no_mangle]
pub extern "C" fn emulator_program_set_frame_callback_v1(
    callback: Option<ProgramFrameCallback>,
) -> u32 {
    std::panic::catch_unwind(|| {
        FRAME_CALLBACK.with(|cell| {
            *cell.borrow_mut() = callback;
        });
        0
    })
    .unwrap_or(1)
}

#[no_mangle]
pub extern "C" fn emulator_program_start_v1() -> EngineReport {
    emulator_program_start_v2(0)
}

/// Start the opened program. `experimental` = 1 lets a package render with
/// unconfirmed assumptions, which the reports then name. 2 more runs a package on
/// the host's processor if it can. 4 more keeps comparing draws of the device
/// with the reference path, which strict rendering always does. Owned NROs stay strict and interpreted.
#[no_mangle]
pub extern "C" fn emulator_program_start_v2(mode: u32) -> EngineReport {
    access(|p| {
        let (experimental, native) = (mode & 1, mode & 2 != 0);
        let mut native_benchmark = String::new();
        if mode > 7 {
            return Err("Invalid rendering mode".into());
        }
        if p.session.is_some() || !p.last.is_empty() || p.bytes.len() != p.expected {
            return Err("Incomplete or already-started program".into());
        }
        DISPLAY.with(|f| *f.borrow_mut() = DisplayStats::default());
        let service_manager =
            emulator_services::ServiceManager::with_display(Rc::new(ProgramGraphicsBackend));
        p.gpu_submits = service_manager.gpu_submissions();
        p.gpu_stats = service_manager.channel_stats();
        if p.bytes.starts_with(b"PFS0") || p.bytes.starts_with(b"HFS0") {
            let mut keys = discover_keys(p.source_dir.as_deref());
            if keys.header_key().is_none() {
                return Err("Nintendo Switch decryption keys (prod.keys) are required to decrypt and run NSP packages. Please install prod.keys in Settings -> Decryption Keys.".into());
            }
            // Hand the (possibly memory-mapped) package to the session without
            // copying: the RomFS is read from it lazily for the session's lifetime.
            let backing = std::mem::replace(&mut p.bytes, ProgramBacking::Heap(Vec::new()));
            p.experimental = experimental == 1;
            emulator_gpu::set_device_checks(!p.experimental || mode & 4 != 0);
            let every = std::time::Duration::from_secs(120);
            emulator_gpu::set_survey(p.experimental.then_some(every), 300);
            let mut setup = Setup::from(service_manager);
            if native {
                // The built-in loop runs before the game acquires the one
                // native window. A discrepancy must not produce a speed figure.
                setup.machine = match emulator_session::bench::native_mips() {
                    Ok(rate) => {
                        native_benchmark = format!("native_mips={rate:.1}");
                        Machine::native(GUEST_MEMORY).unwrap_or_else(Machine::without_native)
                    }
                    Err(why) => {
                        native_benchmark = format!("unavailable ({why})");
                        Machine::without_native(why)
                    }
                };
            }
            p.session = Some(
                with_policy(p.experimental, true, || {
                    Session::from_nsp_shared(std::rc::Rc::new(backing), &mut keys, setup)
                })
                .map_err(|e| e.to_string())?,
            );
            p.is_package = true;
        } else {
            p.session = Some(
                Session::from_nro_with_services(&p.bytes, service_manager)
                    .map_err(|e| e.to_string())?,
            );
            p.is_package = false;
        }
        p.earlier_errors = emulator_services::nv_submit_errors()
            .into_iter()
            .map(|(error, (count, _))| (error, count))
            .collect();
        p.drift = p.bytes.as_slice() == DRIFT;
        p.bytes = ProgramBacking::Heap(Vec::new());
        Ok(format!(
            "{{\"ok\":true,\"state\":\"running\",\"instructions\":0,\"output\":\"\",\"package\":{},\"experimental\":{},\"nativeBenchmark\":{},\"error\":\"\"}}",
            p.is_package, p.experimental, quote(&native_benchmark)
        ))
    })
}
#[no_mangle]
pub extern "C" fn emulator_drift_start_v1() -> EngineReport {
    if emulator_program_close_v1() != 0 || emulator_program_begin_v1(DRIFT.len() as u32) != 0 {
        return report(|| Err("Cannot initialize Drift".into()));
    }
    for src in DRIFT.chunks(4096) {
        let mut chunk = ProgramChunk {
            length: src.len() as u32,
            bytes: [0; 4096],
        };
        chunk.bytes[..src.len()].copy_from_slice(src);
        if emulator_program_append_v1(chunk) != 0 {
            emulator_program_close_v1();
            return report(|| Err("Cannot load Drift".into()));
        }
    }
    emulator_program_start_v1()
}
#[no_mangle]
pub extern "C" fn emulator_program_step_v1(budget: u32) -> EngineReport {
    emulator_program_input_step_v1(budget, 0)
}

#[no_mangle]
pub extern "C" fn emulator_program_input_step_v1(budget: u32, buttons: u32) -> EngineReport {
    access(|p| {
        if !(1..=SLICE).contains(&budget) {
            return Err("Invalid execution slice".into());
        }
        advance(p, budget, buttons, None)
    })
}

/// Controller and touch state of the running package from now on. Sticks are
/// -32767..=32767 with up and right positive, touch is 0..=65535 from the top
/// left. Returns 0, or 1 without any change when there is no running package
/// on this thread or a value is out of range.
#[no_mangle]
pub extern "C" fn emulator_program_set_input_v1(
    buttons: u32,
    left_x: i32,
    left_y: i32,
    right_x: i32,
    right_y: i32,
    touching: u32,
    touch_x: u32,
    touch_y: u32,
) -> u32 {
    std::panic::catch_unwind(|| {
        let touch = match (touching, u16::try_from(touch_x), u16::try_from(touch_y)) {
            (0, _, _) => None,
            (1, Ok(x), Ok(y)) => Some((x, y)),
            _ => return 1,
        };
        PROGRAM.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return 1;
            };
            let Some(program) = state.as_mut().filter(|p| p.is_package) else {
                return 1;
            };
            let Some(session) = program.session.as_mut() else {
                return 1;
            };
            let input = emulator_services::input::HostInput {
                buttons,
                left: (left_x, left_y),
                right: (right_x, right_y),
                touch,
            };
            u32::from(session.set_input(input).is_err())
        })
    })
    .unwrap_or(1)
}

/// The open keyboard question as JSON. Its `id` is the `keyboard` field of the
/// running reports, 0 there while no keyboard is open.
fn keyboard_json(request: &emulator_services::library_applet::KeyboardRequest) -> String {
    let config = &request.config;
    let message: String = request.message.chars().take(300).collect();
    format!(
        "{{\"ok\":true,\"id\":{},\"header\":{},\"sub\":{},\"guide\":{},\"okText\":{},\"text\":{},\"message\":{},\"confirm\":{},\"maxLength\":{},\"minLength\":{},\"numeric\":{},\"password\":{},\"multiLine\":{}}}",
        request.id,
        quote(&config.header),
        quote(&config.sub),
        quote(&config.guide),
        quote(&config.ok_text),
        quote(&request.text),
        quote(&message),
        request.confirm,
        config.max_length,
        config.min_length,
        config.mode == 1,
        config.password,
        config.multi_line,
    )
}

fn package_session(p: &mut Program) -> Result<&mut Session, String> {
    let session = p.session.as_mut().filter(|_| p.is_package);
    session.ok_or_else(|| "No running package".into())
}

/// What the emulation thread does right now. The only call that other threads
/// may make while that one is inside of the engine.
#[no_mangle]
pub extern "C" fn emulator_program_activity_v1() -> EngineReport {
    report(|| {
        let (what, place, steps) = emulator_session::activity::get();
        Ok(format!(
            "{{\"what\":{},\"place\":{place},\"steps\":{steps}}}",
            quote(what.name())
        ))
    })
}

/// What the guest's software keyboard asks the user for.
#[no_mangle]
pub extern "C" fn emulator_program_keyboard_v1() -> EngineReport {
    access(|p| {
        let request = package_session(p)?.keyboard_request();
        let request = request.ok_or_else(|| "No keyboard is open".to_string())?;
        Ok(keyboard_json(&request))
    })
}

/// The user's answer to keyboard question `id`: `length` bytes of UTF-8, or a
/// null `text` when they closed the keyboard. A refused answer changes nothing
/// and its error can be shown to the user.
///
/// # Safety
/// A non-null `text` must point to `length` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn emulator_program_answer_keyboard_v1(
    id: u64,
    text: *const u8,
    length: u32,
) -> EngineReport {
    access(|p| {
        let session = package_session(p)?;
        let text = if text.is_null() {
            None
        } else if length > 4096 {
            return Err("The text is too long".into());
        } else {
            // SAFETY: the caller's promise above.
            let bytes = unsafe { std::slice::from_raw_parts(text, length as usize) };
            Some(std::str::from_utf8(bytes).map_err(|_| "The text is not valid".to_string())?)
        };
        session.answer_keyboard(id, text)?;
        Ok("{\"ok\":true}".into())
    })
}

/// Run a package until `max_millis` have passed, the budget is used, the guest
/// queues a frame or its state changes. One GPU submit is never interrupted, so
/// a call can outlast the limit. Owned NROs keep the short slices above.
#[no_mangle]
pub extern "C" fn emulator_program_run_v1(budget: u32, max_millis: u32) -> EngineReport {
    access(|p| {
        if !(1..=MAX_PACKAGE_BUDGET).contains(&budget)
            || !(1..=MAX_PACKAGE_MILLIS).contains(&max_millis)
            || !p.is_package
        {
            return Err("Invalid execution slice".into());
        }
        let limit = std::time::Duration::from_millis(u64::from(max_millis));
        advance(p, budget, 0, Some(std::time::Instant::now() + limit))
    })
}

fn run_slices(
    s: &mut Session,
    budget: u32,
    deadline: Option<std::time::Instant>,
) -> Result<RunOutcome, emulator_session::SessionError> {
    let queued = |s: &Session| DISPLAY.with(|f| f.borrow().queued) + s.pending_frames() as u64;
    let before = queued(s);
    let mut left = budget;
    loop {
        // The scheduler budgets direct execution in nanoseconds. A 4096 ns
        // alarm could expire before the guest even enters its first block.
        let slice = left.min(if s.is_native() {
            emulator_session::NATIVE_TURN
        } else {
            SLICE
        });
        let before_ns = s.native_ns();
        let before_inst = s.instructions();
        let outcome = s.run(u64::from(slice))?;
        let charged = (s.native_ns() - before_ns) + (s.instructions() - before_inst);
        left = left.saturating_sub(slice.max(charged.min(u64::from(left)) as u32));
        let due = deadline.is_none_or(|at| std::time::Instant::now() >= at);
        if outcome != RunOutcome::BudgetExhausted || left == 0 || due || queued(s) != before {
            return Ok(outcome);
        }
    }
}

fn advance(
    p: &mut Program,
    budget: u32,
    buttons: u32,
    deadline: Option<std::time::Instant>,
) -> Result<String, String> {
    if !p.last.is_empty() {
        return Ok(p.last.clone());
    }
    let is_package = p.is_package;
    let experimental = p.experimental;
    let s = p
        .session
        .as_mut()
        .ok_or_else(|| "Program has not started".to_string())?;
    // Only the exact built-in guest opts into this mailbox ABI.
    if p.drift {
        let pin = s
            .memory()
            .pin(CONTROLS, 8, emulator_memory::Permissions::WRITE)
            .map_err(|e| e.to_string())?;
        pin.write(0, &(u64::from(buttons & 3) << 32).to_le_bytes())
            .map_err(|e| e.to_string())?;
    }
    let outcome = if is_package {
        with_policy(experimental, false, || run_slices(s, budget, deadline))
    } else if p.drift {
        s.run(u64::from(budget))
    } else {
        let remaining = MAX_INSTRUCTIONS.saturating_sub(s.instructions());
        s.run(u64::from(budget).min(remaining))
    };
    let (state, message) = match outcome {
        Ok(RunOutcome::Exited) => ("exited", String::new()),
        Ok(RunOutcome::Blocked) => ("waiting", String::new()),
        Ok(RunOutcome::BudgetExhausted)
            if !is_package && !p.drift && s.instructions() >= MAX_INSTRUCTIONS =>
        {
            ("limit", "Execution limit reached".into())
        }
        Ok(RunOutcome::BudgetExhausted) => ("running", String::new()),
        Err(e) => ("faulted", e.to_string()),
    };
    let pc = s.cpu().pc;
    let opcode = s.memory().fetch_u32(pc).unwrap_or(0);
    let disasm = emulator_a64::disassemble(pc, opcode);
    let sp = s.cpu().sp;
    let lr = s.cpu().x[30];
    let r0 = s.cpu().x[0];
    let r1 = s.cpu().x[1];
    let r2 = s.cpu().x[2];
    let r3 = s.cpu().x[3];
    let core = s.kernel().current_core();
    let frames = DISPLAY.with(|f| *f.borrow());
    let svc_count = s.kernel().svc_count();
    let last_svc = s.kernel().last_svc_id();
    let last_svc_pc = s.kernel().last_svc_pc();
    let ipc_count = s.kernel().ipc_count();
    let last_ipc_cmd = s.kernel().last_ipc_cmd();
    let total: usize = s.debug_records().iter().map(Vec::len).sum();
    let bytes: Vec<u8> = s
        .debug_records()
        .iter()
        .flat_map(|v| v.iter().copied())
        .take(2048)
        .collect();
    let decoded = String::from_utf8_lossy(&bytes);
    let truncated = total > bytes.len() || decoded.chars().count() > 512;
    let output = if p.drift {
        let gates = s
            .memory()
            .read_u32(CONTROLS + 8)
            .map_err(|e| e.to_string())?;
        format!("Gates {gates}")
    } else {
        decoded.chars().take(512).collect::<String>()
    };
    let rejected = p.gpu_stats.get().rejected;
    // Both only grow.
    let refusals = rejected + emulator_services::skipped_draws();
    if refusals != p.rejection.0 {
        p.rejection = (refusals, rejection_summary(&p.earlier_errors));
    }
    let assumptions = if experimental {
        assumptions()
    } else {
        String::new()
    };
    let input = s.input_status();
    let timings = if is_package {
        format!("cpu={} {}", s.machine(), timings())
    } else {
        String::new()
    };
    let device = if is_package {
        device_draws()
    } else {
        String::new()
    };
    let shown = emulator_services::last_shown();
    let text = format!(
            "{{\"ok\":{},\"state\":{},\"instructions\":{},\"native\":{},\"nativeNs\":{},\"pc\":{},\"opcode\":{},\"disasm\":{},\"sp\":{},\"lr\":{},\"r0\":{},\"r1\":{},\"r2\":{},\"r3\":{},\"core\":{},\"frames\":{},\"framesQueued\":{},\"framesResolved\":{},\"framesSubmitted\":{},\"framesSkipped\":{},\"framesFailed\":{},\"swapInterval\":{},\"shownAtNs\":{},\"firstDisplayIssue\":{},\"output\":{},\"outputTruncated\":{},\"svcCount\":{},\"lastSvc\":{},\"lastSvcPc\":{},\"ipcCount\":{},\"lastIpcCmd\":{},\"lastIpcService\":{},\"gpuSubmits\":{},\"gpuDraws\":{},\"gpuClears\":{},\"gpuRejected\":{},\"framesPending\":{},\"rejection\":{},\"experimental\":{},\"assumptions\":{},\"timings\":{},\"deviceDraws\":{},\"inputButtons\":{},\"inputPresses\":{},\"inputTouches\":{},\"inputMappings\":{},\"inputWaiting\":{},\"inputLast\":{},\"inputLastAge\":{},\"keyboard\":{},\"survey\":{},\"error\":{}}}",
            message.is_empty(),
            quote(state),
            s.instructions(),
            s.is_native(),
            s.native_ns(),
            pc,
            opcode,
            quote(&disasm),
            sp,
            lr,
            r0,
            r1,
            r2,
            r3,
            core,
            frames.presented, frames.queued + s.pending_frames() as u64, frames.resolved, frames.submitted, frames.skipped, frames.failed, shown.0, shown.1, quote(frames.first_issue.unwrap_or("")),
            quote(&output),
            truncated,
            svc_count,
            last_svc,
            last_svc_pc,
            ipc_count,
            last_ipc_cmd,
            quote(s.kernel().last_ipc_service()), p.gpu_submits.get(),
            p.gpu_stats.get().draws, p.gpu_stats.get().clears, rejected, s.pending_frames(),
            quote(&p.rejection.1), experimental, quote(&assumptions), quote(&timings), quote(&device),
            input.buttons, input.presses, input.touches, s.input_mappings(),
            input.waiting, input.last, input.frames.saturating_sub(input.last_frame),
            s.keyboard_request().map_or(0, |request| request.id),
            quote(&survey()),
            quote(&message.chars().take(512).collect::<String>())
        );
    s.clear_ipc_trace();
    if state != "running" && state != "waiting" {
        p.session = None;
        p.last = text.clone();
    }
    Ok(text)
}
#[no_mangle]
pub extern "C" fn emulator_program_close_v1() -> u32 {
    std::panic::catch_unwind(|| {
        emulator_gpu::set_accelerator(None);
        emulator_gpu::set_device_checks(true);
        emulator_gpu::set_survey(None, 0);
        FRAME_CALLBACK.with(|cell| {
            *cell.borrow_mut() = None;
        });
        DISPLAY.with(|cell| {
            *cell.borrow_mut() = DisplayStats::default();
        });
        PROGRAM.with(|cell| {
            let Ok(mut state) = cell.try_borrow_mut() else {
                return 1;
            };
            *state = None;
            0
        })
    })
    .unwrap_or(1)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_panic_is_reported_with_its_place() {
        let line = line!() + 1;
        let report = report(|| panic!("number {}", 7));
        let text = std::str::from_utf8(&report.bytes[..report.length as usize]).unwrap();
        let place = format!("panic at crates/android-ffi/src/program.rs:{line}: number 7");
        assert!(text.contains(&place), "{text}");
    }
    #[test]
    fn display_counts_only_successful_callbacks_including_black_pixels() {
        use emulator_services::{DisplayBackend, DisplayImage};
        extern "C" fn surface(_: u32, _: u32, format: u32, _: *const u8, len: u32) -> u32 {
            if len != 4 {
                1
            } else if format == 1 {
                2
            } else {
                0
            }
        }
        extern "C" fn fail(_: u32, _: u32, _: u32, _: *const u8, _: u32) -> u32 {
            1
        }
        emulator_program_close_v1();
        let host = ProgramGraphicsBackend;
        let black = |bgra| DisplayImage {
            width: 1,
            height: 1,
            bgra,
            pixels: vec![0; 4],
        };
        host.present(Ok(black(false))).unwrap();
        emulator_program_set_frame_callback_v1(Some(surface));
        host.present(Ok(black(true))).unwrap();
        host.present(Ok(black(false))).unwrap();
        let mut bad = black(false);
        bad.pixels.pop();
        assert!(host.present(Ok(bad)).is_err());
        assert!(host.present(Err("bad layout")).is_err());
        emulator_program_set_frame_callback_v1(Some(fail));
        assert!(host.present(Ok(black(false))).is_err());
        extern "C" fn lost(_: u32, _: u32, _: u32, _: *const u8, _: u32) -> u32 {
            3
        }
        // Leaving the app does not end the game.
        emulator_program_set_frame_callback_v1(Some(lost));
        host.present(Ok(black(false))).unwrap();
        let s = DISPLAY.with(|f| *f.borrow());
        assert_eq!(
            (
                s.queued,
                s.resolved,
                s.submitted,
                s.presented,
                s.skipped,
                s.failed
            ),
            (7, 5, 4, 1, 3, 3)
        );
        assert_eq!(s.first_issue, Some("No Android surface"));
        emulator_program_close_v1();
        assert_eq!(DISPLAY.with(|f| f.borrow().queued), 0);
    }

    #[test]
    fn other_threads_can_ask_what_goes_on() {
        let busy = PROGRAM.with(|cell| {
            let _engine_call = cell.borrow_mut();
            std::thread::spawn(|| text(emulator_program_activity_v1()))
                .join()
                .unwrap()
        });
        assert!(busy.starts_with("{\"what\":\""), "{busy}");
        assert!(busy.contains("\"steps\":"), "{busy}");
    }
    #[test]
    fn keyboard_questions_fit_a_report_and_need_a_running_package() {
        use emulator_services::library_applet::{KeyboardConfig, KeyboardRequest};
        emulator_program_close_v1();
        assert!(text(emulator_program_keyboard_v1()).contains("\"ok\":false"));
        let refused = unsafe { emulator_program_answer_keyboard_v1(1, std::ptr::null(), 0) };
        assert!(text(refused).contains("\"ok\":false"));
        // The longest texts the guest can pass, in three-byte characters.
        let long = |units: usize| "\u{3042}".repeat(units);
        let request = KeyboardRequest {
            id: 7,
            config: KeyboardConfig {
                ok_text: "\"Go\"".into(),
                header: long(65),
                sub: long(129),
                guide: long(257),
                max_length: 500,
                ..Default::default()
            },
            text: long(500),
            message: long(1002),
            confirm: true,
        };
        let json = keyboard_json(&request);
        assert!(json.len() < REPORT_CAPACITY, "{}", json.len());
        assert!(json.contains("\"id\":7") && json.contains("\"okText\":\"\\\"Go\\\"\""));
        assert!(json.contains("\"confirm\":true") && json.contains("\"maxLength\":500"));
    }

    fn text(r: EngineReport) -> String {
        assert_eq!(r.abi_version, 2);
        String::from_utf8(r.bytes[..r.length as usize].to_vec()).unwrap()
    }
    fn upload(bytes: &[u8]) {
        assert_eq!(emulator_program_close_v1(), 0);
        assert_eq!(emulator_program_begin_v1(bytes.len() as u32), 0);
        for bytes in bytes.chunks(4096) {
            let mut c = ProgramChunk {
                length: bytes.len() as u32,
                bytes: [0; 4096],
            };
            c.bytes[..bytes.len()].copy_from_slice(bytes);
            assert_eq!(emulator_program_append_v1(c), 0);
        }
    }
    #[test]
    fn drift_idle_collision_and_restart() {
        for _ in 0..2 {
            assert!(text(emulator_drift_start_v1()).contains("\"ok\":true"));
            let first = text(emulator_program_step_v1(4096));
            assert!(first.contains("Gates 0"), "{first}");
            let mut result = first;
            for _ in 0..100 {
                if result.contains("\"state\":\"exited\"") {
                    break;
                }
                result = text(emulator_program_step_v1(4096));
            }
            assert!(result.contains("\"state\":\"exited\""), "{result}");
            assert!(result.contains("Gates 1"), "{result}");
        }
        emulator_program_close_v1();
    }

    #[test]
    fn drift_moves_through_real_guest_draws_and_vi() {
        thread_local! {static IMAGES:RefCell<Vec<Vec<u8>>>=RefCell::default();}
        extern "C" fn capture(w: u32, h: u32, fmt: u32, p: *const u8, len: u32) -> u32 {
            if (w, h, fmt, len) != (16, 8, 0, 512) || p.is_null() {
                return 1;
            }
            // SAFETY: the frame remains live until this synchronous callback returns.
            let pixels = unsafe { std::slice::from_raw_parts(p, 512) };
            IMAGES.with_borrow_mut(|v| v.push(pixels.to_vec()));
            0
        }
        upload(DRIFT);
        assert!(text(emulator_program_start_v1()).contains("\"ok\":true"));
        emulator_program_set_frame_callback_v1(Some(capture));
        for i in 0..12 {
            let result = text(emulator_program_input_step_v1(
                4096,
                if i > 5 { 1 } else { 0 },
            ));
            assert!(result.contains("\"state\":\"running\""), "{result}");
        }
        IMAGES.with_borrow(|v| {
            assert!(v.len() >= 8, "{}", v.len());
            let pixel = |img: usize, y: usize| {
                let at = 4 * (16 * y + 2);
                v[img][at..at + 4].to_vec()
            };
            assert_eq!(pixel(0, 3), [255, 128, 0, 255]);
            assert_eq!(pixel(v.len() - 1, 0), [255, 128, 0, 255]);
            assert_ne!(pixel(v.len() - 1, 3), pixel(0, 3));
        });
        emulator_program_close_v1();
    }

    #[test]
    fn original_vi_guest_reaches_program_callback_with_ordered_pixels() {
        thread_local! {static IMAGES: RefCell<Vec<Vec<u8>>> = RefCell::default();}
        extern "C" fn capture(w: u32, h: u32, fmt: u32, p: *const u8, len: u32) -> u32 {
            if (w, h, fmt, len) != (2, 2, 0, 16) || p.is_null() {
                return 1;
            }
            // SAFETY: synchronous callback borrows the validated frame for this call.
            let pixels = unsafe { std::slice::from_raw_parts(p, 16) };
            IMAGES.with(|v| v.borrow_mut().push(pixels.to_vec()));
            0
        }
        for guest in [
            include_bytes!("../../../examples/homebrew/vi-scanout.nro").as_slice(),
            include_bytes!("../../../examples/homebrew/vi-fenced.nro").as_slice(),
        ] {
            IMAGES.with(|v| v.borrow_mut().clear());
            upload(guest);
            assert!(text(emulator_program_start_v1()).contains("\"ok\":true"));
            emulator_program_set_frame_callback_v1(Some(capture));
            let result = text(emulator_program_step_v1(4096));
            assert!(result.contains("\"state\":\"exited\""), "{result}");
            assert!(result.contains("\"frames\":2"), "{result}");
            let first = vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ];
            let mut second = first.clone();
            second.rotate_left(8);
            IMAGES.with(|v| assert_eq!(*v.borrow(), vec![first, second]));
            assert!(result.contains("\"framesQueued\":2"), "{result}");
            assert!(result.contains("\"framesFailed\":0"), "{result}");
            emulator_program_close_v1();
        }
    }
    #[test]
    fn owned_programs_execute_from_uploaded_bytes_with_real_output_and_exit() {
        for (bytes, expected) in [
            (
                include_bytes!("../../../examples/homebrew/hello.nro").as_slice(),
                "Hello from original Switch homebrew!",
            ),
            (
                include_bytes!("../../../examples/homebrew/ipc-clone.nro").as_slice(),
                "Guest IPC clone retained counter=43",
            ),
            (
                include_bytes!("../../../examples/homebrew/threads.nro").as_slice(),
                "Guest threads woke events",
            ),
            (
                include_bytes!("../../../examples/homebrew/nv-draw.nro").as_slice(),
                "Guest draws passed",
            ),
        ] {
            upload(bytes);
            assert!(text(emulator_program_inspect_v1()).contains("\"mode\":\"static\""));
            assert!(text(emulator_program_start_v1()).contains("\"ok\":true"));
            let mut result = String::new();
            for _ in 0..10 {
                result = text(emulator_program_step_v1(1024));
                if !result.contains("\"state\":\"running\"") {
                    break;
                }
            }
            assert!(result.contains("\"state\":\"exited\""), "{result}");
            assert!(result.contains(expected), "{result}");
            if expected == "Guest draws passed" {
                // This guest deliberately submits a malformed batch before retrying.
                assert!(result.contains("\"gpuRejected\":1,"), "{result}");
                assert!(result.contains("\"gpuDraws\":3,"), "{result}");
                assert!(result.contains("\"gpuSubmits\":2,"), "{result}");
                assert!(result.contains("\"frames\":0,"), "{result}");
            } else {
                assert!(result.contains("\"gpuRejected\":0,"), "{result}");
                assert!(result.contains("\"gpuSubmits\":0,"), "{result}");
            }
            assert_eq!(emulator_program_close_v1(), 0);
        }
    }
    #[test]
    fn upload_bounds_partial_input_duplicate_begin_and_abort_do_not_publish() {
        assert_eq!(std::mem::size_of::<ProgramChunk>(), 4100);
        assert_eq!(std::mem::offset_of!(ProgramChunk, bytes), 4);
        emulator_program_close_v1();
        assert_eq!(emulator_program_begin_v1(127), 1);
        assert_eq!(emulator_program_begin_v1(MAX_FILE as u32 + 1), 1);
        assert_eq!(emulator_program_begin_v1(128), 0);
        assert_eq!(emulator_program_begin_v1(128), 1);
        assert_eq!(
            emulator_program_append_v1(ProgramChunk {
                length: 129,
                bytes: [0; 4096]
            }),
            1
        );
        assert!(text(emulator_program_start_v1()).contains("Incomplete"));
        assert_eq!(
            emulator_program_append_v1(ProgramChunk {
                length: 128,
                bytes: [0; 4096]
            }),
            0
        );
        assert!(text(emulator_program_inspect_v1()).contains("missing NRO0"));
        emulator_program_close_v1();
        assert_eq!(
            emulator_program_append_v1(ProgramChunk {
                length: 1,
                bytes: [0; 4096]
            }),
            1
        );
        upload(CATCH);
        assert!(text(emulator_program_inspect_v1()).contains("\"mode\":\"catch\""));
        emulator_program_close_v1();

        // NSP package inspection
        let mut pfs0 = vec![0u8; 128];
        pfs0[..4].copy_from_slice(b"PFS0");
        upload(&pfs0);
        let nsp_report = text(emulator_program_inspect_v1());
        assert!(nsp_report.contains("\"format\":\"NSP\""), "{nsp_report}");
        assert!(nsp_report.contains("\"mode\":\"package\""), "{nsp_report}");
        let start_report = text(emulator_program_start_v1());
        assert!(start_report.contains("prod.keys"), "{start_report}");
        emulator_program_close_v1();
    }
    #[test]
    fn faults_and_instruction_limit_are_explicit_and_release_the_session() {
        let mut bytes = include_bytes!("../../../examples/homebrew/hello.nro").to_vec();
        bytes[..4].copy_from_slice(&0u32.to_le_bytes());
        upload(&bytes);
        emulator_program_start_v1();
        assert!(text(emulator_program_step_v1(64)).contains("\"state\":\"faulted\""));
        assert!(PROGRAM.with(|p| p.borrow().as_ref().unwrap().session.is_none()));
        bytes[..4].copy_from_slice(&0x14000000u32.to_le_bytes());
        upload(&bytes);
        emulator_program_start_v1();
        for _ in 0..489 {
            let r = text(emulator_program_step_v1(4096));
            if r.contains("\"state\":\"limit\"") {
                assert!(r.contains("2000000"));
                assert!(PROGRAM.with(|p| p.borrow().as_ref().unwrap().session.is_none()));
                emulator_program_close_v1();
                return;
            }
        }
        panic!("Missing execution limit");
    }
    #[test]
    fn homebrew_does_not_opt_in_to_the_package_benchmark() {
        upload(include_bytes!("../../../examples/homebrew/hello.nro"));
        let start = text(emulator_program_start_v2(2));
        assert!(start.contains("\"nativeBenchmark\":\"\""), "{start}");
        let end = text(emulator_program_step_v1(8));
        assert!(end.contains("\"native\":false,\"nativeNs\":0,"), "{end}");
        assert!(end.contains("\"instructions\":5,"), "{end}");
        emulator_program_close_v1();
    }
    #[test]
    fn wrong_thread_and_invalid_slice_cannot_advance_or_replace_a_program() {
        upload(include_bytes!("../../../examples/homebrew/hello.nro"));
        emulator_program_start_v1();
        assert!(std::thread::spawn(|| text(emulator_program_step_v1(1)))
            .join()
            .unwrap()
            .contains("No program"));
        assert!(text(emulator_program_step_v1(0)).contains("Invalid execution slice"));
        assert!(text(emulator_program_step_v1(4097)).contains("Invalid execution slice"));
        assert!(text(emulator_program_step_v1(8)).contains("\"instructions\":5"));
        emulator_program_close_v1();
    }
    #[test]
    fn open_file_v1_loads_and_executes_program_from_disk() {
        emulator_program_close_v1();
        let path = std::ffi::CString::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../examples/homebrew/hello.nro"
        ))
        .unwrap();
        assert_eq!(emulator_program_open_file_v1(path.as_ptr()), 0);
        let inspected = text(emulator_program_inspect_v1());
        assert!(inspected.contains("\"format\":\"NRO0\""), "{inspected}");
        assert!(inspected.contains("\"ok\":true"), "{inspected}");
        let started = text(emulator_program_start_v1());
        assert!(started.contains("\"ok\":true"), "{started}");
        let mut result = String::new();
        for _ in 0..10 {
            result = text(emulator_program_step_v1(1024));
            if !result.contains("\"state\":\"running\"") {
                break;
            }
        }
        assert!(result.contains("\"state\":\"exited\""), "{result}");
        assert!(
            result.contains("Hello from original Switch homebrew!"),
            "{result}"
        );
        assert_eq!(emulator_program_close_v1(), 0);
    }

    #[test]
    fn experimental_mode_is_explicit_bounded_and_never_applies_to_owned_programs() {
        let hello = include_bytes!("../../../examples/homebrew/hello.nro");
        upload(hello);
        assert!(text(emulator_program_start_v2(8)).contains("Invalid rendering mode"));
        // The refused start leaves the program startable.
        assert!(text(emulator_program_start_v2(1)).contains("\"ok\":true"));
        for (budget, millis) in [(4096, 50), (0, 50), (4096, 0), (u32::MAX, 50), (4096, 1001)] {
            assert!(
                text(emulator_program_run_v1(budget, millis)).contains("Invalid execution slice")
            );
        }
        let end = text(emulator_program_step_v1(8));
        assert!(end.contains("\"instructions\":5"), "{end}");
        assert!(
            end.contains("\"experimental\":false,\"assumptions\":\"\""),
            "{end}"
        );
        assert!(end.contains("\"rejection\":\"\""), "{end}");
        emulator_program_close_v1();
    }
    #[test]
    fn package_runs_stop_on_the_clock_the_budget_the_end_and_restore_strict_rendering() {
        // The package loader needs private keys, so mark an owned guest instead.
        let as_package = |bytes: &[u8]| {
            upload(bytes);
            emulator_program_start_v1();
            PROGRAM.with(|p| {
                let mut p = p.borrow_mut();
                let p = p.as_mut().unwrap();
                p.is_package = true;
                p.experimental = true;
            });
        };
        let mut spin = include_bytes!("../../../examples/homebrew/hello.nro").to_vec();
        spin[..4].copy_from_slice(&0x14000000u32.to_le_bytes());
        as_package(&spin);
        let run = text(emulator_program_run_v1(10_000, 1000));
        assert!(run.contains("\"native\":false,\"nativeNs\":0,"), "{run}");
        assert!(run.contains("\"instructions\":10000,"), "{run}");
        assert!(run.contains("\"experimental\":true"), "{run}");
        let started = std::time::Instant::now();
        let run = text(emulator_program_run_v1(MAX_PACKAGE_BUDGET, 1));
        assert!(run.contains("\"state\":\"running\""), "{run}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        as_package(include_bytes!("../../../examples/homebrew/hello.nro"));
        let end = text(emulator_program_run_v1(MAX_PACKAGE_BUDGET, 1000));
        assert!(end.contains("\"state\":\"exited\""), "{end}");
        assert!(
            end.contains("Hello from original Switch homebrew!"),
            "{end}"
        );
        assert_eq!(text(emulator_program_run_v1(1, 1)), end);
        emulator_program_close_v1();
    }
    #[test]
    fn input_reaches_only_a_running_package_and_reports_what_the_guest_can_read() {
        let set = |buttons| emulator_program_set_input_v1(buttons, 0, 0, 0, 0, 0, 0, 0);
        emulator_program_close_v1();
        assert_eq!(set(1), 1, "no program");
        let mut spin = include_bytes!("../../../examples/homebrew/hello.nro").to_vec();
        spin[..4].copy_from_slice(&0x14000000u32.to_le_bytes());
        upload(&spin);
        assert_eq!(set(1), 1, "not started");
        emulator_program_start_v1();
        assert_eq!(set(1), 1, "owned program");
        PROGRAM.with(|p| p.borrow_mut().as_mut().unwrap().is_package = true);
        assert_eq!(set(1 << 16), 1, "derived button bits");
        assert_eq!(emulator_program_set_input_v1(1, 40000, 0, 0, 0, 0, 0, 0), 1);
        assert_eq!(emulator_program_set_input_v1(1, 0, 0, 0, 0, 1, 65536, 0), 1);
        assert_eq!(emulator_program_set_input_v1(1, 0, 0, 0, 0, 2, 0, 0), 1);
        let run = text(emulator_program_run_v1(8_000_000, 1000));
        assert!(
            run.contains("\"inputButtons\":0,\"inputPresses\":0,"),
            "{run}"
        );
        // A tap that ended before the guest ran again is still delivered.
        assert_eq!(emulator_program_set_input_v1(1, 0, 0, 0, 0, 1, 9, 9), 0);
        assert_eq!(set(0), 0);
        let run = text(emulator_program_run_v1(8_000_000, 1000));
        assert!(
            run.contains(
                "\"inputButtons\":1,\"inputPresses\":1,\"inputTouches\":1,\"inputMappings\":0,\"inputWaiting\":0,\"inputLast\":262145,\"inputLastAge\":0,"
            ),
            "{run}"
        );
        emulator_program_close_v1();
    }
    #[test]
    fn experimental_statistics_last_for_one_session() {
        // Draws are left out only with the experimental setting.
        use emulator_services::skips_draws;
        for first in [true, false] {
            assert!(with_policy(true, first, skips_draws));
            assert!(!with_policy(false, first, skips_draws));
        }
        assert!(!skips_draws());
        with_policy(true, true, || ());
        assert_eq!(assumptions(), "");
        assert_eq!(rejection_summary(&Default::default()), "");
        assert_eq!(
            with_policy(false, true, || 7) + with_policy(true, false, || 1),
            8
        );
    }
}
