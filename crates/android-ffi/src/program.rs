//! Bounded value-only uploads and resumable execution of user-selected static NROs.
use crate::{quote, EngineReport, REPORT_CAPACITY};
use emulator_loader::NroImage;
use emulator_session::{RunOutcome, Session};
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
                return Ok(false);
            };
            DISPLAY.with(|f| f.borrow_mut().submitted += 1);
            match callback(w, h, image.bgra as u32, image.pixels.as_ptr(), w * h * 4) {
                0 => Ok(true),
                2 => Ok(false),
                _ => Err("Android frame presentation failed"),
            }
        })();
        DISPLAY.with(|f| {
            let mut f = f.borrow_mut();
            match result {
                Ok(true) => f.presented += 1,
                Ok(false) => {
                    f.skipped += 1;
                    f.first_issue.get_or_insert("No Android surface");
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
fn error(message: &str) -> String {
    format!(
        "{{\"ok\":false,\"state\":\"error\",\"error\":{}}}",
        quote(&message.chars().take(512).collect::<String>())
    )
}
fn report(f: impl FnOnce() -> Result<String, String>) -> EngineReport {
    let text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err("Program boundary panic".into()))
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
    access(|p| {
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
            p.session = Some(
                Session::from_nsp_shared(std::rc::Rc::new(backing), &mut keys, service_manager)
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
        p.drift = p.bytes.as_slice() == DRIFT;
        p.bytes = ProgramBacking::Heap(Vec::new());
        Ok(
            "{\"ok\":true,\"state\":\"running\",\"instructions\":0,\"output\":\"\",\"error\":\"\"}"
                .into(),
        )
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
        if !(1..=4096).contains(&budget) {
            return Err("Invalid execution slice".into());
        }
        if !p.last.is_empty() {
            return Ok(p.last.clone());
        }
        let is_package = p.is_package;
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
        let outcome = if is_package || p.drift {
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
        let text = format!(
            "{{\"ok\":{},\"state\":{},\"instructions\":{},\"pc\":{},\"opcode\":{},\"disasm\":{},\"sp\":{},\"lr\":{},\"r0\":{},\"r1\":{},\"r2\":{},\"r3\":{},\"core\":{},\"frames\":{},\"framesQueued\":{},\"framesResolved\":{},\"framesSubmitted\":{},\"framesSkipped\":{},\"framesFailed\":{},\"firstDisplayIssue\":{},\"output\":{},\"outputTruncated\":{},\"svcCount\":{},\"lastSvc\":{},\"lastSvcPc\":{},\"ipcCount\":{},\"lastIpcCmd\":{},\"lastIpcService\":{},\"gpuSubmits\":{},\"gpuDraws\":{},\"gpuClears\":{},\"gpuRejected\":{},\"framesPending\":{},\"error\":{}}}",
            message.is_empty(),
            quote(state),
            s.instructions(),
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
            frames.presented, frames.queued + s.pending_frames() as u64, frames.resolved, frames.submitted, frames.skipped, frames.failed, quote(frames.first_issue.unwrap_or("")),
            quote(&output),
            truncated,
            svc_count,
            last_svc,
            last_svc_pc,
            ipc_count,
            last_ipc_cmd,
            quote(s.kernel().last_ipc_service()), p.gpu_submits.get(),
            p.gpu_stats.get().draws, p.gpu_stats.get().clears, p.gpu_stats.get().rejected, s.pending_frames(),
            quote(&message.chars().take(512).collect::<String>())
        );
        s.clear_ipc_trace();
        if state != "running" && state != "waiting" {
            p.session = None;
            p.last = text.clone();
        }
        Ok(text)
    })
}
#[no_mangle]
pub extern "C" fn emulator_program_close_v1() -> u32 {
    std::panic::catch_unwind(|| {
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
            (6, 4, 3, 1, 2, 3)
        );
        assert_eq!(s.first_issue, Some("No Android surface"));
        emulator_program_close_v1();
        assert_eq!(DISPLAY.with(|f| f.borrow().queued), 0);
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
}
