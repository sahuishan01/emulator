use emulator_a64::{Cpu, StepEvent};
#[cfg(feature = "no-pixels")]
mod no_pixels;
use emulator_loader::MAX_NRO_FILE_SIZE;
use emulator_memory::{AddressSpace, Permissions};
use emulator_session::{RunOutcome, Session};
use std::{env, fs::File, io::Read, process::ExitCode};

const CODE_BASE: u64 = 0x10_0000;
const STACK_BASE: u64 = 0x8000_0000;
const STACK_SIZE: usize = 0x1_0000;
const MAX_IMAGE: usize = 16 * 1024 * 1024;
const DEFAULT_STEPS: u64 = 100_000;
const NSP_MAX_STEPS: u64 = 1_000_000_000_000;
const NSP_SAMPLE_INTERVAL: u64 = 4096;
const DEMO: &[u8] = include_bytes!("../../../examples/a64/demo.bin");

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    if arguments
        .first()
        .is_some_and(|argument| argument == "run-nro")
    {
        return run_nro(&arguments);
    }
    if arguments
        .first()
        .is_some_and(|argument| argument == "run-nca")
    {
        return run_nca(&arguments);
    }
    if arguments
        .first()
        .is_some_and(|argument| argument == "run-nsp")
    {
        return run_nsp(&arguments);
    }
    if arguments == ["bench"] {
        println!("display bench {}", emulator_session::bench::run()?);
        match emulator_session::bench::native_mips() {
            Ok(rate) => println!("display bench native_mips={rate:.1}"),
            Err(why) => println!("display bench native unavailable ({why})"),
        }
        return Ok(());
    }
    let (program, max_steps, demo) = match arguments.as_slice() {
        [command] if command == "demo" => (DEMO.to_vec(), DEFAULT_STEPS, true),
        [command, file] if command == "run-raw" => (read_image(file)?, DEFAULT_STEPS, false),
        [command, file, flag, limit] if command == "run-raw" && flag == "--max-steps" => {
            let max_steps: u64 = limit.parse()?;
            if max_steps == 0 || max_steps > 10_000_000 {
                return Err("step limit must be between 1 and 10000000".into());
            }
            (read_image(file)?, max_steps, false)
        }
        _ => return Err("usage: emulator-cli demo | run-raw FILE [--max-steps N] | run-nro FILE [--max-steps N] | run-nca FILE [--keys KEYFILE] [--titlekeys TITLEKEYS] [--max-steps N] | run-nsp FILE [--keys KEYFILE] [--titlekeys TITLEKEYS] [--max-steps N]".into()),
    };
    let mut memory = AddressSpace::default();
    memory.map(CODE_BASE, program, Permissions::READ_EXECUTE)?;
    memory.map(0x2000, vec![0; 4096], Permissions::READ_WRITE)?;
    memory.map(STACK_BASE, vec![0; STACK_SIZE], Permissions::READ_WRITE)?;
    let mut cpu = Cpu::new(CODE_BASE, STACK_BASE + STACK_SIZE as u64);
    for step in 1..=max_steps {
        if let StepEvent::SupervisorCall { immediate } = cpu.step(&mut memory)? {
            println!("Stopped at SVC #{immediate:#x} after {step} instructions; no OS service was executed.");
            println!(
                "x0={} x1={} x2={:#x} x3={} pc={:#x}",
                cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3], cpu.pc
            );
            if demo {
                let stored = memory.read_u64(0x2000)?;
                if immediate != 0x42 || cpu.x[0] != 35 || cpu.x[3] != 42 || stored != 35 {
                    return Err(
                        "demo result did not match its independently assembled program".into(),
                    );
                }
                println!("Demo passed: loop sum=35, guest memory=35, subroutine result=42.");
            }
            return Ok(());
        }
    }
    Err(format!(
        "step budget exhausted at pc={:#x}; no supervisor call reached",
        cpu.pc
    )
    .into())
}

fn run_nro(arguments: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let (file, budget) = match arguments {
        [_, file] => (file, DEFAULT_STEPS),
        [_, file, flag, budget] if flag == "--max-steps" => (file, budget.parse::<u64>()?),
        _ => return Err("usage: emulator-cli run-nro FILE [--max-steps N]".into()),
    };
    if budget == 0 || budget > 10_000_000 {
        return Err("step limit must be between 1 and 10000000".into());
    }
    let mut bytes = Vec::new();
    File::open(file)?
        .take((MAX_NRO_FILE_SIZE + 1) as u64)
        .read_to_end(&mut bytes)?;
    let mut session = Session::from_nro(&bytes)?;
    let outcome = session.run(budget);
    for record in session.debug_records() {
        let text = String::from_utf8_lossy(record);
        for character in text.chars() {
            if character.is_control() && !matches!(character, '\n' | '\r' | '\t') {
                print!("{}", character.escape_default());
            } else {
                print!("{character}");
            }
        }
    }
    match outcome? {
        RunOutcome::Exited => {
            println!(
                "Guest process exited after {} instructions.",
                session.instructions()
            );
            Ok(())
        }
        RunOutcome::BudgetExhausted => {
            Err(format!("NRO step budget exhausted at pc={:#x}", session.cpu().pc).into())
        }
        RunOutcome::Blocked => {
            Err("guest process is blocked with no runnable thread or scheduled timeout".into())
        }
    }
}

/// Real console dumps carry RSA blobs and other entries that are not 16/32-byte
/// AES keys, so explicit files use the lenient parser (as the Android path does).
/// A file that yields no usable key at all is still an explicit error.
fn read_key_file(path: &str) -> Result<emulator_crypto::keys::KeyFile, Box<dyn std::error::Error>> {
    let content = std::fs::read(path)?;
    let keys = emulator_crypto::keys::KeyFile::parse_lenient(&content);
    if keys.entry_count() == 0 {
        return Err(format!("{path}: no usable 16- or 32-byte `name = hex` entries").into());
    }
    Ok(keys)
}

fn load_keys(
    keys_path: Option<&str>,
    titlekeys_path: Option<&str>,
) -> Result<emulator_crypto::keys::KeyFile, Box<dyn std::error::Error>> {
    let mut keys = if let Some(path) = keys_path {
        read_key_file(path)?
    } else {
        let default_paths = ["prod.keys", "keys.dat", "/root/.switch/prod.keys"];
        let mut loaded = None;
        for p in default_paths {
            if let Ok(content) = std::fs::read(p) {
                if let Ok(kf) = emulator_crypto::keys::KeyFile::parse(&content) {
                    loaded = Some(kf);
                    break;
                }
            }
        }
        loaded.unwrap_or_default()
    };

    if let Some(path) = titlekeys_path {
        let title_keys = read_key_file(path)?;
        keys.merge(&title_keys);
    } else {
        let default_title_paths = ["title.keys", "/root/.switch/title.keys"];
        for p in default_title_paths {
            if let Ok(content) = std::fs::read(p) {
                if let Ok(tk) = emulator_crypto::keys::KeyFile::parse(&content) {
                    keys.merge(&tk);
                    break;
                }
            }
        }
    }

    Ok(keys)
}

fn run_nca(arguments: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut file: Option<&str> = None;
    let mut keys_path: Option<&str> = None;
    let mut titlekeys_path: Option<&str> = None;
    let mut budget = DEFAULT_STEPS;

    let mut i = 1;
    while i < arguments.len() {
        match arguments[i].as_str() {
            "--keys" => {
                i += 1;
                if i >= arguments.len() {
                    return Err("--keys requires a file path".into());
                }
                keys_path = Some(&arguments[i]);
            }
            "--titlekeys" => {
                i += 1;
                if i >= arguments.len() {
                    return Err("--titlekeys requires a file path".into());
                }
                titlekeys_path = Some(&arguments[i]);
            }
            "--max-steps" => {
                i += 1;
                if i >= arguments.len() {
                    return Err("--max-steps requires an integer argument".into());
                }
                budget = arguments[i].parse::<u64>()?;
            }
            arg if !arg.starts_with("--") && file.is_none() => {
                file = Some(arg);
            }
            arg => return Err(format!("unexpected argument: {arg}").into()),
        }
        i += 1;
    }

    let file = file.ok_or("usage: emulator-cli run-nca FILE [--keys KEYFILE] [--titlekeys TITLEKEYS] [--max-steps N] [--max-seconds S] [--disasm HEXADDR:COUNT]... [--peek HEXADDR:COUNT]...")?;
    if budget == 0 || budget > 10_000_000 {
        return Err("step limit must be between 1 and 10000000".into());
    }

    let keys = load_keys(keys_path, titlekeys_path)?;

    let mut nca_bytes = Vec::new();
    File::open(file)?.read_to_end(&mut nca_bytes)?;

    println!("Loading NCA3 archive: {file} ({} bytes)", nca_bytes.len());
    let mut session = Session::from_nca(&nca_bytes, &keys)?;
    println!(
        "Program successfully mapped into guest address space. Initial PC={:#x}, SP={:#x}",
        session.cpu().pc,
        session.cpu().sp
    );

    let outcome = session.run(budget);
    for record in session.debug_records() {
        let text = String::from_utf8_lossy(record);
        for character in text.chars() {
            if character.is_control() && !matches!(character, '\n' | '\r' | '\t') {
                print!("{}", character.escape_default());
            } else {
                print!("{character}");
            }
        }
    }

    match outcome? {
        RunOutcome::Exited => {
            println!(
                "Guest process exited successfully after {} instructions.",
                session.instructions()
            );
            Ok(())
        }
        RunOutcome::BudgetExhausted => {
            println!(
                "NCA prototype reached instruction step budget ({}) at PC={:#x}",
                session.instructions(),
                session.cpu().pc
            );
            Ok(())
        }
        RunOutcome::Blocked => Err("guest process is blocked waiting for kernel resources".into()),
    }
}

/// Callback-to-callback intervals, independent of how often the CLI polls.
#[derive(Default, Debug)]
struct Intervals {
    last: Option<std::time::Instant>,
    times: Vec<std::time::Duration>,
}
impl Intervals {
    fn record(&mut self, now: std::time::Instant) {
        if let Some(previous) = self.last.replace(now) {
            self.times.push(now.duration_since(previous));
        }
    }

    fn summarize(&mut self) -> Option<(usize, f64, f64)> {
        let n = self.times.len();
        if n == 0 {
            return None;
        }
        self.times.sort_unstable();
        let ms = |i: usize| self.times[i].as_secs_f64() * 1e3;
        let median = (ms((n - 1) / 2) + ms(n / 2)) / 2.0;
        let p95 = ms((n * 95 - 1) / 100);
        self.times.clear();
        Some((n, median, p95))
    }
}

#[derive(Default, Debug)]
struct HeadlessDisplay {
    intervals: std::cell::RefCell<Intervals>,
    queued: std::cell::Cell<u64>,
    resolved: std::cell::Cell<u64>,
    varied_rgb: std::cell::Cell<u64>,
    failure: std::cell::Cell<Option<&'static str>>,
}
impl emulator_services::DisplayBackend for HeadlessDisplay {
    fn present(
        &self,
        image: Result<emulator_services::DisplayImage, &'static str>,
    ) -> Result<(), String> {
        self.queued.set(self.queued.get() + 1);
        if let Err(reason) = image {
            // VI decoder errors are static strings, never guest text.
            self.failure.set(Some(reason));
            return Err(reason.into());
        }
        // A varied image is only a candidate. Retain no game pixels,
        // colors, hashes or identifying content after the callback.
        let image = image?;
        let mut pixels = image.pixels.chunks_exact(4);
        if let Some(first) = pixels.next() {
            if pixels.any(|p| p[..3] != first[..3]) {
                self.varied_rgb.set(self.varied_rgb.get() + 1);
            }
        }
        self.resolved.set(self.resolved.get() + 1);
        self.intervals
            .borrow_mut()
            .record(std::time::Instant::now());
        Ok(())
    }
}

/// Aggregate register families only. Never expose offsets, payloads or the
/// source string. These counts describe distinct state per rejection kind.
fn state_families(error: &str) -> Vec<&'static str> {
    let Some(body) = error
        .strip_prefix("GPU method execution error: UnmodelledState(first ")
        .and_then(|s| s.split_once(" offsets: "))
        .and_then(|(_, s)| s.split_once(") operation="))
        .map(|(list, _)| list)
    else {
        return Vec::new();
    };
    body.split_ascii_whitespace()
        .take(512)
        .filter_map(|token| {
            let reg = u32::from_str_radix(token.strip_prefix("0x")?, 16).ok()?;
            Some(match reg {
                0x150 | 0x154 => "instrumentation",
                0x16a8 | 0x1794 => "version",
                0x1514 | 0x151c | 0x1530 => "counter",
                0x15cc => "layer",
                0x2310 => "firmware",
                0x2e8 | 0x7c0..=0x7cc | 0x7e0 | 0x7e4 | 0x15c8 | 0x15fc | 0x1600 => "zcull-region",
                0x12c8 => "zcull-invalidate",
                0x204 => "early-z-hysteresis",
                0x214 => "geometry-fifo",
                0x218 => "rop-prefetch",
                0x21c => "shader-cache",
                0x2d4 => "rop-cache",
                0x2e0 => "surface-decompress",
                0x2e4 => "zcull-bypass",
                0x2f4 => "iterated-blend",
                0x308 => "l1-mode",
                0x30c => "render-control",
                0x318 | 0x31c => "snap-grid",
                0x320..=0x338 => "tessellation",
                0x37c => "raster-enable",
                0x380..=0x73c => "stream-output",
                0x740 => "raster-stream",
                0x744 => "stream-select",
                0x748 => "restart-topology",
                0x7a0 => "shader-local-e",
                0x7a4 | 0x7a8 => "zero-bandwidth-clear",
                0x7dc => "fetch-policy",
                0x7e8..=0x7f4 => "zcull-storage",
                0x7f8 => "depth-readonly",
                0x104..=0x10c => "notify",
                0x130..=0x138 => "global-render-condition",
                0x180..=0x1fc => "inline-engine",
                0x2d8 => "clip-id-block",
                0x2f8 | 0x2fc => "zcull-allocation",
                0x304 => "zero-index",
                0x314 => "ieee-update",
                0x368 => "subtile-c",
                0x36c | 0x370 => "zcull-reports",
                0x378 => "patch-limit",
                0x7ac => "isbe-program",
                0x100..=0x1fc => "engine-control",
                0x200 => "distributor",
                0x20c => "line-width",
                0x210 => "mandatory-early-z",
                0x2c8 => "syncpoint",
                0x2d0 => "primitive-throttle",
                0x2dc => "alpha-cache",
                0x2ec => "bounding-box",
                0x2f0 => "peer-release",
                0x220..=0x25c => "reserved-scheduling-a",
                0x260..=0x29c => "reserved-scheduling-b",
                0x2a0..=0x2c4 => "reserved-scheduling-c",
                0x2cc => "reserved-sync",
                0x300..=0x37c => "engine-pipeline",
                0x740..=0x7fc => "engine-raster",
                0x800..=0x9fc => "attachment",
                0xa00..=0xcfc => "viewport",
                0xda0 => "stencil-clear-value",
                0xd94 => "prefetch",
                0xda8 | 0xdbc => "zcull-policy",
                0xdb8 => "depth-mark",
                0xde0 => "pixel-barrier",
                0xdf8 | 0xdfc => "window-offset",
                0xe00..=0xefc => "scissor",
                0xd00..=0xdfc => "raster-controls",
                0xf44..=0xf50 => "constant-color",
                0xf9c | 0xfa0 => "depth-bounds",
                0xfa4..=0xfa8 => "sample-mask",
                0xfac => "mrt-enable",
                0xfb0..=0xfb8 => "sample-control",
                0xffc => "tiled-cache",
                0x1118 => "vertex-id-base",
                0x113c => "triangle-fill",
                0x1160..=0x11dc => "attribute",
                0xf60 => "tile-enable",
                0xf64 => "tile-size",
                0xf68..=0xf70 => "tile-policy",
                0xf74 => "texture-cache",
                0xf78 => "discard-target",
                0xf7c => "tile-barrier",
                0xf80 => "tile-flush",
                0xf90 => "single-target-write",
                0xf98 => "warp-watermarks",
                0xfcc | 0xfd0 => "clip-id",
                0xfd4 => "modulation",
                0xf00..=0xffc => "pixel-controls",
                0x1000..=0x10fc => "cache-controls",
                0x1100..=0x11fc => "configuration",
                0x1200..=0x13fc => "raster",
                0x1550..=0x1558 => "conditional-render",
                0x1598..=0x15a4 => "stencil-back",
                0x15f4..=0x1600 => "vertex-global",
                0x1644..=0x1648 => "restart",
                0x156c | 0x15bc => "bias",
                0x15b8 => "srgb",
                0x1400..=0x17fc => "pipeline",
                0x1800..=0x1bfc => "output",
                0x1c00..=0x1ffc => "vertex/blend",
                0x2000..=0x2ffc => "shader",
                _ => "other",
            })
        })
        .collect()
}

/// Says what every 25 pictures took.
#[derive(Default)]
struct Mark {
    pictures: u64,
    steps: u64,
    seconds: f64,
    draws: u64,
    prepared: std::time::Duration,
}
impl Mark {
    fn passed(&mut self, display: &HeadlessDisplay, steps: u64, seconds: f64, draws: u64) {
        let pictures = display.resolved.get();
        let n = pictures - self.pictures;
        if n < 25 {
            return;
        }
        let prepared = emulator_services::render_times()
            .get("prepare-submit")
            .map_or_else(Default::default, |t| t.0);
        let (samples, median, p95) = display
            .intervals
            .borrow_mut()
            .summarize()
            .expect("at least 25 completed pictures");
        println!(
            "display pictures={pictures} ms_each={:.0} median={median:.0} p95={p95:.0} samples={samples} prepare_ms_each={:.0} minst_each={:.1} draws_each={}",
            (seconds - self.seconds) * 1e3 / n as f64,
            prepared.saturating_sub(self.prepared).as_secs_f64() * 1e3 / n as f64,
            (steps - self.steps) as f64 / 1e6 / n as f64,
            (draws - self.draws) / n,
        );
        *self = Self {
            pictures,
            steps,
            seconds,
            draws,
            prepared,
        };
    }
}

fn display_summary(
    bytes: Vec<u8>,
    keys: &mut emulator_crypto::keys::KeyFile,
    budget: u64,
    max_seconds: Option<f64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let display = std::rc::Rc::new(HeadlessDisplay::default());
    let manager = emulator_services::ServiceManager::with_display(display.clone());
    let pump = manager.display_pump().expect("headless display");
    let submits = manager.gpu_submissions();
    let stats = manager.channel_stats();
    let mut session = Session::from_nsp_shared(std::rc::Rc::new(bytes), keys, manager)
        .map_err(|_| "package load failed")?;
    let started = std::time::Instant::now();
    // A refused submit leaves the guest waiting for work that never completes.
    // Run a little further for its reaction, then report instead of idling.
    let mut refused_at: Option<u64> = None;
    let mut checkpoint = 0;
    let mut last = (0, 0, 0);
    #[cfg(feature = "no-pixels")]
    let mut presser = {
        println!("display device=no-pixels input=presses-a");
        match emulator_session::bench::run() {
            Ok(results) => println!("display bench {results}"),
            Err(error) => println!("display bench failed={error}"),
        }
        emulator_gpu::set_accelerator(Some(Box::new(no_pixels::NoPixels)));
        no_pixels::Presser::default()
    };
    #[cfg(feature = "replay-submit")]
    let mut replay_armed = false;
    let mut mark = Mark::default();
    loop {
        #[cfg(feature = "no-pixels")]
        presser.step(&mut session, display.queued.get(), stats.get().draws);
        #[cfg(feature = "replay-submit")]
        if !replay_armed && display.resolved.get() >= 700 {
            emulator_gpu::replay::arm(3000);
            replay_armed = true;
        }
        let outcome = session.run((budget - session.instructions()).min(NSP_SAMPLE_INTERVAL));
        let steps = session.instructions();
        let elapsed = started.elapsed().as_secs_f64();
        if refused_at.is_none() && !emulator_services::nv_submit_errors().is_empty() {
            refused_at = Some(steps);
        }
        mark.passed(&display, steps, elapsed, stats.get().draws);
        let state = match outcome {
            Err(_) => "fault",
            Ok(RunOutcome::Exited) => "exit",
            Ok(RunOutcome::Blocked) => "blocked",
            _ if steps >= budget => "budget",
            _ if max_seconds.is_some_and(|limit| elapsed >= limit) => "timeout",
            _ if refused_at.is_some_and(|at| steps >= at + 100_000_000) => "refused",
            _ => "running",
        };
        let pending = session.pending_frames() as u64;
        let counts = (
            submits.get(),
            display.queued.get() + pending,
            stats.get().draws,
        );
        if state != "running"
            || steps >= checkpoint
            || (last.0 == 0 && counts.0 > 0)
            || (last.1 == 0 && counts.1 > 0)
            || (last.2 == 0 && counts.2 > 0)
        {
            let k = session.kernel();
            let v = stats.get();
            let mut reasons = std::collections::BTreeMap::new();
            let mut families = std::collections::BTreeMap::new();
            for (error, (count, _)) in emulator_services::nv_submit_errors() {
                // Output only fixed categories. Never interpolate the error or its arguments.
                for family in state_families(&error) {
                    *families.entry(family).or_insert(0usize) += 1;
                }
                let category = emulator_services::rejection_category(&error);
                *reasons.entry(category).or_insert(0u64) += count;
            }
            let rejected: u64 = reasons.values().sum();
            let failed_ioctls: u64 = emulator_services::nv_failures()
                .iter()
                .filter(|((device, code, _), _)| {
                    device == "nvhost-gpu" && matches!(*code & 0xc000ffff, 0xc0004808 | 0xc000481b)
                })
                .map(|(_, (n, _))| n)
                .sum();
            println!(
                "display state={state} steps={steps} seconds={elapsed:.1} svc={} ipc={} \
                 submits={} methods={} copies={} clears={} draws={} releases={} \
                 submit_errors={failed_ioctls} recorded_rejections={rejected} \
                 reasons={reasons:?} state_families={families:?} queued={} resolved={} varied_rgb={} pending={pending} blocked_dequeues={}",
                k.svc_count(),
                k.ipc_count(),
                counts.0,
                v.methods,
                v.copies,
                v.clears,
                v.draws,
                v.releases,
                counts.1,
                display.resolved.get(),
                display.varied_rgb.get(), pump.blocked_dequeues()
            );
            if let Err(error) = &outcome {
                println!(
                    "display fault_category={} access={} binder_last={}",
                    error.fault_category(),
                    session.cpu().access_category(session.memory()),
                    k.last_ipc_service() == "IHOSBinderDriver"
                );
                if let Some((service, command)) = error.unsupported_command() {
                    println!("display fault_service={service} command={command}");
                }
            }
            // These totals accumulate, so only the last report needs them.
            let last_report = state != "running";
            for site in emulator_a64::nan_sites()
                .into_iter()
                .filter(|_| last_report)
            {
                println!(
                    "display nan_site pc={:#x} op={:?} operands={:?} count={}",
                    site.pc, site.operation, site.operands, site.count
                );
            }
            let layered = emulator_services::layered_stats();
            if last_report {
                // Loggers cut long lines.
                let notes: Vec<_> = layered.iter().collect();
                for part in notes.chunks(100) {
                    let part: std::collections::BTreeMap<_, _> = part.iter().copied().collect();
                    println!("display layered={part:?}");
                }
            }
            if last_report {
                let (interval, at) = emulator_services::last_shown();
                println!(
                    "display last_picture swap_interval={interval} guest_ms={}",
                    at / 1_000_000
                );
                println!(
                    "display skipped_draws={}",
                    emulator_services::skipped_draws()
                );
                for (name, count) in emulator_services::refused_draws() {
                    println!("display refused_draw [{name}] count={count}");
                }
                for ((service, command), count) in k.ipc_histogram() {
                    println!("display ipc {service} command={command} count={count}");
                }
                for (name, (time, count)) in emulator_services::render_times() {
                    println!("display time {name} ms={} count={count}", time.as_millis());
                }
            }
            if last_report && rejected != 0 {
                let programs = emulator_services::shader_summary();
                println!("display shader_summary={programs:?}");
                println!(
                    "display refused_draw_state={:?}",
                    emulator_services::last_draw_profile()
                );
                println!(
                    "display refused_clear_plans={:?}",
                    emulator_services::last_clear_profile()
                );
            }
            if let Some(reason) = display.failure.get() {
                println!("display unresolved={reason}");
            }
            use std::io::Write as _;
            std::io::stdout().flush()?;
            checkpoint = steps + 250_000_000;
            last = counts;
        }
        session.clear_ipc_trace();
        if state != "running" {
            #[cfg(feature = "replay-submit")]
            match emulator_gpu::replay::finish() {
                Some(Ok(r)) => println!(
                    "display replay draws={} samples={} median_us={} slowest_us={}",
                    r.draws,
                    emulator_gpu::replay::SAMPLES,
                    r.median.as_micros(),
                    r.slowest.as_micros()
                ),
                Some(Err(reason)) => println!("display replay failed={reason}"),
                None => println!("display replay no-qualifying-submission"),
            }
            return if state == "fault" {
                Err("guest execution fault".into())
            } else {
                Ok(())
            };
        }
    }
}

fn run_nsp(arguments: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let mut summary = false;
    let mut layered = false;
    let mut robust_array = false;
    let mut file: Option<&str> = None;
    let mut keys_path: Option<&str> = None;
    let mut titlekeys_path: Option<&str> = None;
    let mut budget = DEFAULT_STEPS;
    let mut max_seconds: Option<f64> = None;
    let mut disasm: Vec<(u64, u64)> = Vec::new();
    let mut peek: Vec<(u64, u64)> = Vec::new();
    let mut watch: Option<(u64, u64)> = None;
    let mut trace: Vec<u64> = Vec::new();
    let mut symbols: Vec<u64> = Vec::new();
    let mut imports: Vec<(u64, String)> = Vec::new();

    let mut i = 1;
    while i < arguments.len() {
        match arguments[i].as_str() {
            "--display-summary" => summary = true,
            "--experimental-layered" => layered = true,
            "--experimental-array-border" => robust_array = true,
            "--keys" => {
                i += 1;
                if i >= arguments.len() {
                    return Err("--keys requires a file path".into());
                }
                keys_path = Some(&arguments[i]);
            }
            "--titlekeys" => {
                i += 1;
                if i >= arguments.len() {
                    return Err("--titlekeys requires a file path".into());
                }
                titlekeys_path = Some(&arguments[i]);
            }
            "--max-steps" => {
                i += 1;
                if i >= arguments.len() {
                    return Err("--max-steps requires an integer argument".into());
                }
                budget = arguments[i].parse::<u64>()?;
            }
            // Wall-clock limit: stop at a slice boundary and still print the
            // run report (an external kill would lose it).
            "--max-seconds" => {
                i += 1;
                let seconds = arguments
                    .get(i)
                    .ok_or("--max-seconds requires a number")?
                    .parse::<f64>()?;
                if !(seconds > 0.0) {
                    return Err("--max-seconds must be positive".into());
                }
                max_seconds = Some(seconds);
            }
            "--disasm" => {
                i += 1;
                let spec = arguments.get(i).ok_or("--disasm requires ADDR:COUNT")?;
                let (address, count) = spec.split_once(':').ok_or("--disasm expects ADDR:COUNT")?;
                let address = u64::from_str_radix(address.trim_start_matches("0x"), 16)?;
                let count = count.parse::<u64>()?;
                if count == 0 || count > 4096 {
                    return Err("--disasm COUNT must be between 1 and 4096".into());
                }
                disasm.push((address, count));
            }
            "--peek" => {
                i += 1;
                let spec = arguments.get(i).ok_or("--peek requires ADDR:COUNT")?;
                let (address, count) = spec.split_once(':').ok_or("--peek expects ADDR:COUNT")?;
                let address = u64::from_str_radix(address.trim_start_matches("0x"), 16)?;
                let count = count.parse::<u64>()?;
                if count == 0 || count > 4096 {
                    return Err("--peek COUNT must be between 1 and 4096".into());
                }
                peek.push((address, count));
            }
            "--watch" => {
                i += 1;
                let spec = arguments.get(i).ok_or("--watch requires HEXADDR:LEN")?;
                let (address, len) = spec.split_once(':').ok_or("--watch expects HEXADDR:LEN")?;
                let address = u64::from_str_radix(address.trim_start_matches("0x"), 16)?;
                let len = len.parse::<u64>()?;
                if len == 0 || len > 4096 {
                    return Err("--watch LEN must be between 1 and 4096".into());
                }
                watch = Some((address, len));
            }
            "--imports" => {
                i += 1;
                let spec = arguments
                    .get(i)
                    .ok_or("--imports requires HEXADDR:SUBSTRING")?;
                let (address, pattern) = spec
                    .split_once(':')
                    .ok_or("--imports expects HEXADDR:SUBSTRING")?;
                let address = u64::from_str_radix(address.trim_start_matches("0x"), 16)?;
                imports.push((address, pattern.to_string()));
            }
            "--symbol" => {
                i += 1;
                let spec = arguments.get(i).ok_or("--symbol requires HEXADDR")?;
                symbols.push(u64::from_str_radix(spec.trim_start_matches("0x"), 16)?);
                if symbols.len() > 64 {
                    return Err("at most 64 --symbol addresses".into());
                }
            }
            "--trace" => {
                i += 1;
                let spec = arguments.get(i).ok_or("--trace requires HEXPC")?;
                trace.push(u64::from_str_radix(spec.trim_start_matches("0x"), 16)?);
                if trace.len() > 64 {
                    return Err("at most 64 --trace PCs".into());
                }
            }
            arg if !arg.starts_with("--") && file.is_none() => {
                file = Some(arg);
            }
            arg => return Err(format!("unexpected argument: {arg}").into()),
        }
        i += 1;
    }

    let file = file.ok_or("usage: emulator-cli run-nsp FILE [--display-summary] [--keys KEYFILE] [--titlekeys TITLEKEYS] [--max-steps N] [--disasm HEXADDR:COUNT]... [--peek HEXADDR:COUNT]... [--watch HEXADDR:LEN] [--trace HEXPC]... [--symbol HEXADDR]... [--imports HEXADDR:SUBSTRING]...")?;
    // Commercial titles need far more than the microprogram cap; the caller bounds
    // wall-clock time (the smoke sandbox sets a runtime limit).
    if budget == 0 || budget > NSP_MAX_STEPS {
        return Err(format!("step limit must be between 1 and {NSP_MAX_STEPS}").into());
    }

    if robust_array && !(summary && layered) {
        return Err("array border requires layered display summary".into());
    }
    let mut keys = load_keys(keys_path, titlekeys_path)?;

    let mut nsp_bytes = Vec::new();
    File::open(file)?.read_to_end(&mut nsp_bytes)?;

    if summary {
        if layered {
            // As in the app.
            return emulator_services::skip_refused_draws(|| {
                emulator_services::layered_policy(robust_array, || {
                    display_summary(nsp_bytes, &mut keys, budget, max_seconds)
                })
            });
        }
        return display_summary(nsp_bytes, &mut keys, budget, max_seconds);
    }
    println!("Loading NSP package: {file} ({} bytes)", nsp_bytes.len());
    let nsp = emulator_loader::nsp::NspArchive::parse(&nsp_bytes)?;
    println!("NSP contains {} file entries:", nsp.filenames().len());
    for name in nsp.filenames() {
        println!("  - {name}");
    }

    let tickets_imported = nsp.import_tickets(&mut keys);
    if tickets_imported > 0 {
        println!("Imported {tickets_imported} title key(s) from NSP ticket(s).");
    }

    if let Ok(Some(cnmt)) = nsp.parse_cnmt(&keys) {
        println!(
            "Parsed CNMT metadata: Title ID {:#018x}, Version {:#x}, {} content records",
            cnmt.title_id,
            cnmt.version,
            cnmt.contents.len()
        );
        for content in &cnmt.contents {
            println!(
                "  Content {:?}: {} ({} bytes)",
                content.content_type,
                content.nca_filename(),
                content.size
            );
        }
    }

    let mut session = Session::from_nsp_owned(std::rc::Rc::new(nsp_bytes), &mut keys)?;
    println!(
        "Program successfully mapped into guest address space. Initial PC={:#x}, SP={:#x}",
        session.cpu().pc,
        session.cpu().sp
    );
    if !trace.is_empty() {
        session.set_pc_trace(trace.clone());
    }
    if let Some((address, len)) = watch {
        session.set_write_watch(address, len);
    }

    // Run in slices and sample the PC at each boundary: a cheap profile that
    // separates real progress from a spin loop when the budget runs out.
    let started = std::time::Instant::now();
    let mut samples: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    let mut remaining = budget;
    let mut next_progress = 60.0;
    let mut time_limited = false;
    let mut slices: u64 = 0;
    let outcome = loop {
        let slice = remaining.min(NSP_SAMPLE_INTERVAL);
        match session.run(slice) {
            Ok(RunOutcome::BudgetExhausted) => {
                remaining -= slice;
                *samples.entry(session.cpu().pc).or_insert(0) += 1;
                if remaining == 0 {
                    break Ok(RunOutcome::BudgetExhausted);
                }
                // Checking the clock every 64 slices keeps it off the hot path.
                slices += 1;
                if slices % 64 == 0 {
                    let seconds = started.elapsed().as_secs_f64();
                    if seconds >= next_progress {
                        next_progress += 60.0;
                        println!(
                            "progress: steps={} elapsed={seconds:.0}s rate={:.1} MIPS",
                            session.instructions(),
                            session.instructions() as f64 / seconds / 1e6
                        );
                        use std::io::Write as _;
                        std::io::stdout().flush().ok();
                    }
                    if max_seconds.is_some_and(|limit| seconds >= limit) {
                        time_limited = true;
                        break Ok(RunOutcome::BudgetExhausted);
                    }
                }
            }
            other => break other,
        }
    };
    if time_limited {
        println!("stopped: --max-seconds wall-clock limit reached");
    }
    let elapsed = started.elapsed().as_secs_f64();
    for record in session.debug_records() {
        let text = String::from_utf8_lossy(record);
        for character in text.chars() {
            if character.is_control() && !matches!(character, '\n' | '\r' | '\t') {
                print!("{}", character.escape_default());
            } else {
                print!("{character}");
            }
        }
    }

    print_run_report(&session, &samples, elapsed);
    for &address in &symbols {
        println!(
            "symbol {address:#x}: {}",
            describe_symbol(session.memory(), address)
        );
    }
    for (address, pattern) in &imports {
        print_imports(session.memory(), *address, pattern);
    }
    for (start, count) in &peek {
        println!("peek {start:#x} (+{count} u64):");
        for index in 0..*count {
            let address = start.wrapping_add(index * 8);
            match session.memory().read_u64(address) {
                Ok(value) => println!("  {address:#010x}: {value:#018x}"),
                Err(_) => println!("  {address:#010x}: <unmapped>"),
            }
        }
    }
    if !trace.is_empty() {
        println!(
            "traced PCs ({} hits recorded, cap 4096):",
            session.trace_log().len()
        );
        for r in session.trace_log() {
            let regs: Vec<String> =
                r.x.iter()
                    .enumerate()
                    .filter(|(_, v)| **v != 0)
                    .map(|(n, v)| format!("x{n}={v:#x}"))
                    .collect();
            println!(
                "  inst={} thread={} pc={:#x} lr={:#x} sp={:#x} {}",
                r.instruction,
                r.thread,
                r.pc,
                r.lr,
                r.sp,
                regs.join(" ")
            );
            if !r.frames.is_empty() {
                let frames: Vec<String> = r.frames.iter().map(|ret| format!("{ret:#x}")).collect();
                println!("    frames: {}", frames.join(" <- "));
            }
        }
    }
    if watch.is_some() {
        println!(
            "watched writes ({} recorded, cap 4096):",
            session.watch_log().len()
        );
        for record in session.watch_log() {
            let value: String = record
                .bytes
                .iter()
                .rev()
                .map(|b| format!("{b:02x}"))
                .collect();
            println!(
                "  inst={} thread={} pc={:#x} lr={:#x} addr={:#x} len={} value=0x{}",
                record.instruction,
                record.thread,
                record.pc,
                record.lr,
                record.address,
                record.bytes.len(),
                value
            );
        }
    }
    for (start, count) in &disasm {
        println!("disassembly {start:#x} (+{count} instructions):");
        for index in 0..*count {
            let address = start.wrapping_add(index * 4);
            match session.memory().read_u32(address) {
                Ok(word) => println!(
                    "  {address:#010x}: {word:08x}  {}",
                    emulator_a64::disassemble(address, word)
                ),
                Err(_) => println!("  {address:#010x}: <unmapped>"),
            }
        }
    }

    match outcome? {
        RunOutcome::Exited => {
            println!(
                "Guest process exited successfully after {} instructions.",
                session.instructions()
            );
            Ok(())
        }
        RunOutcome::BudgetExhausted => {
            println!(
                "NSP prototype reached instruction step budget ({}) at PC={:#x}",
                session.instructions(),
                session.cpu().pc
            );
            Ok(())
        }
        RunOutcome::Blocked => Err("guest process is blocked waiting for kernel resources".into()),
    }
}

/// Host-side diagnostics after a commercial-title run: where the guest is, what it
/// last asked the kernel for, and where the sampled time went.
/// Dynamic-linking view of one loaded module, read back from guest memory.
struct GuestModule {
    base: u64,
    strtab: u64,
    symtab: u64,
    symbols: u64,
    relocations: Vec<(u64, u64)>,
}

/// Finds the module containing `address`: the closest page at or below it
/// whose word at +4 points at a `MOD0` header.
fn guest_module(memory: &AddressSpace, address: u64) -> Option<GuestModule> {
    let mut page = address & !0xfff;
    let floor = address.saturating_sub(0x1000_0000);
    let base = loop {
        if let Ok(offset) = memory.read_u32(page + 4) {
            let mut magic = [0u8; 4];
            if offset % 4 == 0
                && offset < 0x1000_0000
                && memory.read(page + u64::from(offset), &mut magic).is_ok()
                && &magic == b"MOD0"
            {
                break page;
            }
        }
        if page <= floor || page < 0x1000 {
            return None;
        }
        page -= 0x1000;
    };
    let header = base + u64::from(memory.read_u32(base + 4).ok()?);
    let dynamic = header.wrapping_add(memory.read_u32(header + 4).ok()? as i32 as i64 as u64);
    let (mut strtab, mut symtab) = (0, 0);
    let (mut rela, mut rela_size, mut jmprel, mut jmprel_size) = (0, 0, 0, 0);
    for index in 0..512 {
        let tag = memory.read_u64(dynamic + index * 16).ok()?;
        let value = memory.read_u64(dynamic + index * 16 + 8).ok()?;
        match tag {
            0 => break,
            2 => jmprel_size = value,
            5 => strtab = base + value,
            6 => symtab = base + value,
            7 => rela = base + value,
            8 => rela_size = value,
            23 => jmprel = base + value,
            _ => {}
        }
    }
    if strtab == 0 || symtab == 0 {
        return None;
    }
    let mut relocations = Vec::new();
    for (table, size) in [(rela, rela_size), (jmprel, jmprel_size)] {
        for entry in 0..(size / 24).min(1 << 20) {
            let (Ok(offset), Ok(info)) = (
                memory.read_u64(table + entry * 24),
                memory.read_u64(table + entry * 24 + 8),
            ) else {
                break;
            };
            if info >> 32 != 0 {
                relocations.push((base + offset, info >> 32));
            }
        }
    }
    // The symbol table directly precedes the string table in NSO images.
    let symbols = if strtab > symtab {
        ((strtab - symtab) / 24).min(1 << 20)
    } else {
        0
    };
    Some(GuestModule {
        base,
        strtab,
        symtab,
        symbols,
        relocations,
    })
}

fn guest_string(memory: &AddressSpace, address: u64) -> String {
    let mut bytes = Vec::new();
    for offset in 0..256 {
        match memory.read_u8(address + offset) {
            Ok(0) | Err(_) => break,
            Ok(byte) => bytes.push(byte),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn guest_symbol_name(memory: &AddressSpace, module: &GuestModule, index: u64) -> String {
    let name = memory.read_u32(module.symtab + index * 24).unwrap_or(0);
    guest_string(memory, module.strtab + u64::from(name))
}

/// Names a guest address: an import slot by its relocation symbol (and the
/// export it resolved to), otherwise the closest defined export below it.
fn describe_symbol(memory: &AddressSpace, address: u64) -> String {
    let Some(module) = guest_module(memory, address) else {
        return "no module".into();
    };
    if let Some(&(_, index)) = module.relocations.iter().find(|(slot, _)| *slot == address) {
        let name = guest_symbol_name(memory, &module, index);
        let target = memory.read_u64(address).unwrap_or(0);
        let resolved = guest_module(memory, target)
            .and_then(|other| nearest_export(memory, &other, target))
            .unwrap_or_else(|| "unresolved".into());
        return format!(
            "import slot of module {:#x} for {name} -> {target:#x} ({resolved})",
            module.base
        );
    }
    nearest_export(memory, &module, address)
        .map(|name| format!("module {:#x}: {name}", module.base))
        .unwrap_or_else(|| format!("module {:#x}: no export below", module.base))
}

/// Lists the import slots of the module containing `address` whose symbol
/// contains `pattern`, with the PLT stub (`adrp x16; ldr x17, [x16, #off];
/// add x16; br x17`) that jumps through each slot.
fn print_imports(memory: &AddressSpace, address: u64, pattern: &str) {
    let Some(module) = guest_module(memory, address) else {
        println!("imports {address:#x}: no module");
        return;
    };
    let mut stubs: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    let mut pc = module.base;
    // PLT stubs live in the text segment, which ends before the symbol table.
    while pc + 12 < module.symtab {
        let Ok(word) = memory.read_u32(pc) else { break };
        if word & 0x9f00_001f == 0x9000_0010 {
            if let (Ok(load), Ok(branch)) = (memory.read_u32(pc + 4), memory.read_u32(pc + 12)) {
                if load & 0xffc0_03ff == 0xf940_0211 && branch == 0xd61f_0220 {
                    let immediate = (((word >> 29) & 3) | ((word >> 3) & 0x1f_fffc)) as u64;
                    let page = (pc & !0xfff).wrapping_add(((immediate << 44) as i64 >> 32) as u64);
                    let slot = page + u64::from((load >> 10) & 0xfff) * 8;
                    stubs.insert(slot, pc);
                }
            }
        }
        pc += 4;
    }
    println!("imports of module {:#x} matching {pattern:?}:", module.base);
    for &(slot, index) in &module.relocations {
        let name = guest_symbol_name(memory, &module, index);
        if !name.contains(pattern) {
            continue;
        }
        let stub = stubs
            .get(&slot)
            .map_or_else(|| "none".to_string(), |pc| format!("{pc:#x}"));
        let target = memory.read_u64(slot).unwrap_or(0);
        println!("  slot={slot:#x} stub={stub} target={target:#x} {name}");
    }
}

fn nearest_export(memory: &AddressSpace, module: &GuestModule, address: u64) -> Option<String> {
    let mut best: Option<(u64, u64)> = None;
    for index in 1..module.symbols {
        let entry = module.symtab + index * 24;
        let (Ok(section), Ok(value)) = (memory.read_u16(entry + 6), memory.read_u64(entry + 8))
        else {
            break;
        };
        if section == 0 || value == 0 {
            continue;
        }
        let start = module.base + value;
        if start <= address && best.is_none_or(|(_, at)| start > at) {
            best = Some((index, start));
        }
    }
    best.map(|(index, start)| {
        format!(
            "{}+{:#x}",
            guest_symbol_name(memory, module, index),
            address - start
        )
    })
}

fn print_run_report(
    session: &Session,
    samples: &std::collections::BTreeMap<u64, u64>,
    elapsed: f64,
) {
    let cpu = session.cpu();
    let kernel = session.kernel();
    let steps = session.instructions();
    println!("--- run report ---");
    println!(
        "steps={steps} elapsed={elapsed:.2}s rate={:.1} MIPS state={:?}",
        if elapsed > 0.0 {
            steps as f64 / elapsed / 1e6
        } else {
            0.0
        },
        session.state()
    );
    println!(
        "svc_count={} last_svc={:#x} last_svc_pc={:#x} ipc_count={} last_ipc={} cmd {} live_handles={}",
        kernel.svc_count(),
        kernel.last_svc_id(),
        kernel.last_svc_pc(),
        kernel.ipc_count(),
        kernel.last_ipc_service(),
        kernel.last_ipc_cmd(),
        kernel.live_handle_count()
    );
    let mut ipcs: Vec<_> = kernel.ipc_histogram().iter().collect();
    ipcs.sort_by(|a, b| b.1.cmp(a.1));
    println!("ipc by service/command (top 15):");
    for ((service, command), count) in ipcs.into_iter().take(15) {
        let short = service.rsplit("::").next().unwrap_or(service);
        println!("  {count:>10}  {short} cmd {command}");
    }
    println!("threads (saved context; current = live registers below):");
    let current = kernel.current_thread_id();
    for t in kernel.thread_summaries() {
        let [a0, a1, a2, a3] = t.args;
        println!(
            "  {}{:<3} prio={:<2} core={}/{:#x} pc={:#x} lr={:#x} fp={:#x} x0..3=({a0:#x}, {a1:#x}, {a2:#x}, {a3:#x}) {}",
            if t.id == current { '*' } else { ' ' },
            t.id, t.priority, t.ideal_core, t.core_mask, t.pc, t.lr, t.fp, t.state
        );
    }
    // Resolve WaitSynchronization handle lists of blocked threads.
    for t in kernel.thread_summaries() {
        let (pc, [_, list, count, _]) = if t.id == current {
            (cpu.pc, [cpu.x[0], cpu.x[1], cpu.x[2], cpu.x[3]])
        } else {
            (t.pc, t.args)
        };
        let svc_word = session.memory().read_u32(pc.wrapping_sub(4)).unwrap_or(0);
        if svc_word != 0xd400_0301 || count == 0 || count > 64 {
            continue;
        }
        for i in 0..count {
            if let Ok(h) = session.memory().read_u32(list + i * 4) {
                let what = kernel
                    .describe_handle(h)
                    .unwrap_or_else(|| "invalid".into());
                println!("  thread {} waits on handle {h:#x}: {what}", t.id);
            }
        }
    }
    println!("recent supervisor calls (oldest first):");
    for record in kernel.svc_records() {
        let [a0, a1, a2, a3] = record.arguments;
        match record.results {
            Some([r0, r1, r2]) => println!(
                "  #{:<4} svc {:#04x} pc={:#x} in=({a0:#x}, {a1:#x}, {a2:#x}, {a3:#x}) out=({r0:#x}, {r1:#x}, {r2:#x})",
                record.sequence, record.id, record.pc
            ),
            None => println!(
                "  #{:<4} svc {:#04x} pc={:#x} in=({a0:#x}, {a1:#x}, {a2:#x}, {a3:#x}) REJECTED",
                record.sequence, record.id, record.pc
            ),
        }
    }
    println!("recent memory supervisor calls (oldest first):");
    for entry in kernel.memory_svc_records() {
        let record = entry.call;
        let [a0, a1, a2, a3] = record.arguments;
        let out = record.results.map_or_else(
            || "REJECTED".to_string(),
            |[r0, r1, r2]| format!("out=({r0:#x}, {r1:#x}, {r2:#x})"),
        );
        println!(
            "  #{:<10} svc {:#04x} pc={:#x} in=({a0:#x}, {a1:#x}, {a2:#x}, {a3:#x}) {out} mapped={:#x}",
            record.sequence, record.id, record.pc, entry.mapped_after
        );
    }
    println!("recent IPC messages (oldest first):");
    for record in kernel.ipc_trace() {
        let kind = match (record.control, record.tipc) {
            (true, _) => "control",
            (_, true) => "tipc",
            _ => "cmif",
        };
        let command = record
            .command_id
            .map_or_else(|| "close".to_string(), |id| format!("cmd {id}"));
        let object = record
            .domain_object
            .map_or_else(String::new, |id| format!(" object={id}"));
        let outcome = record.result.map_or_else(
            || "REJECTED".to_string(),
            |code| format!("result={code:#x}"),
        );
        let [a, b, x, c] = record.buffers;
        println!(
            "  #{:<4} handle={:#x} {} {kind} {command}{object} data={} buffers(a/b/x/c)={a}/{b}/{x}/{c} copy={} {outcome}",
            record.sequence,
            record.handle,
            record.service.rsplit("::").next().unwrap_or(record.service),
            record.request_bytes,
            record.copy_handles
        );
        {
            let words: Vec<String> = record.words.iter().map(|w| format!("{w:08x}")).collect();
            println!("        words: {}", words.join(" "));
        }
    }
    println!(
        "pc={:#x} sp={:#x} lr={:#x} tpidrro_el0={:#x} tpidr_el0={:#x} nzcv={:?}",
        cpu.pc, cpu.sp, cpu.x[30], cpu.tpidrro_el0, cpu.tpidr_el0, cpu.nzcv
    );
    for row in 0..8 {
        let base = row * 4;
        let cells: Vec<String> = (base..(base + 4).min(31))
            .map(|index| format!("x{index:<2}={:016x}", cpu.x[index]))
            .collect();
        println!("  {}", cells.join(" "));
    }
    // Frame-pointer backtrace: walk the AAPCS64 x29 chain ([fp] = caller fp,
    // [fp + 8] = return address). Stops on unmapped, misaligned or
    // non-ascending frames so a corrupt chain cannot loop.
    println!("backtrace (frame pointers):");
    println!("  #0  pc={:#x} lr={:#x}", cpu.pc, cpu.x[30]);
    let mut fp = cpu.x[29];
    for depth in 1..=24 {
        if fp == 0 || fp % 16 != 0 {
            break;
        }
        let (Ok(next), Ok(ret)) = (
            session.memory().read_u64(fp),
            session.memory().read_u64(fp + 8),
        ) else {
            break;
        };
        println!("  #{depth:<2} fp={fp:#x} ret={ret:#x}");
        if next <= fp {
            break;
        }
        fp = next;
    }
    println!("code around pc:");
    for offset in -8i64..=8 {
        let address = cpu.pc.wrapping_add((offset * 4) as u64);
        match session.memory().read_u32(address) {
            Ok(word) => println!(
                "  {}{address:#010x}: {word:08x}  {}",
                if offset == 0 { ">" } else { " " },
                emulator_a64::disassemble(address, word)
            ),
            Err(_) => println!("   {address:#010x}: <unmapped>"),
        }
    }
    let failures = emulator_services::nv_failures();
    if !failures.is_empty() {
        println!("nvdrv failures (device, ioctl, nv error: count):");
        for ((device, code, error), (count, first)) in failures {
            let words: Vec<String> = first.iter().map(|w| format!("{w:08x}")).collect();
            println!(
                "  {device} {code:#010x} error={error:#x}: {count} (first args: {})",
                words.join(" ")
            );
        }
    }
    let submit_errors = emulator_services::nv_submit_errors();
    if !submit_errors.is_empty() {
        println!("GPFIFO submits rejected by the GPU model (reason: count):");
        for (error, (count, first)) in submit_errors {
            println!("  {error}: {count} (first: {first})");
        }
    }
    let shaders = emulator_services::shader_census();
    if !shaders.is_empty() {
        let mut known = std::collections::BTreeMap::<&str, (usize, usize)>::new();
        let mut unknown = std::collections::BTreeMap::<u16, (usize, usize)>::new();
        let (mut instructions, mut unterminated) = (0, 0);
        for (_, record) in &shaders {
            instructions += record.census.instructions;
            unterminated += usize::from(!record.census.terminated);
            for (name, n) in &record.census.known {
                let e = known.entry(name).or_default();
                e.0 += n;
                e.1 += 1;
            }
            for (top, n) in &record.census.unknown {
                let e = unknown.entry(*top).or_default();
                e.0 += n;
                e.1 += 1;
            }
        }
        println!(
            "shader programs at refused draws: {} ({instructions} instruction words, {unterminated} without the end self-branch; opcode names unverified)",
            shaders.len()
        );
        let mut known: Vec<_> = known.into_iter().collect();
        known.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
        let line: Vec<String> = known
            .iter()
            .map(|(n, (c, p))| format!("{n}={c}/{p}"))
            .collect();
        println!("  known (name=words/programs): {}", line.join(" "));
        let mut unknown: Vec<_> = unknown.into_iter().collect();
        unknown.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
        let line: Vec<String> = unknown
            .iter()
            .take(64)
            .map(|(t, (c, p))| format!("{t:04x}={c}/{p}"))
            .collect();
        println!("  unknown top16 (top 64): {}", line.join(" "));
        let mut stages: std::collections::BTreeMap<&str, (usize, usize, usize)> =
            Default::default();
        for (_, record) in &shaders {
            let e = stages.entry(record.stage).or_default();
            e.0 += 1;
            e.1 += usize::from(matches!(record.exec, Some(Ok(()))));
            e.2 += usize::from(matches!(record.spirv, Some(Ok(_))));
        }
        let line: Vec<String> = stages
            .iter()
            .map(|(s, (n, e, v))| format!("{s}={n} (exec ok {e}, spirv {v})"))
            .collect();
        println!("  stages: {}", line.join(" "));
        let slots: Vec<String> = emulator_services::pipeline_slots()
            .iter()
            .map(|((slot, control, off), n)| match control {
                Some(c) => format!("s{slot}:{c:#x}{}x{n}", if *off { "+off" } else { "" }),
                None => format!("s{slot}:unset x{n}"),
            })
            .collect();
        println!(
            "  pipeline slots (slot:control x census points): {}",
            slots.join(" ")
        );
        // Vertex-like stages first so they are never cut by the cap.
        let mut ordered: Vec<_> = shaders.iter().collect();
        ordered.sort_by_key(|(_, r)| r.stage == "Fragment");
        for (address, record) in ordered.into_iter().take(32) {
            println!(
                "  {address:#012x} {} draws={} sph0={} bytes={} words={} unknown={}",
                record.stage,
                record.draws,
                record.header.map_or("?".into(), |h| format!("{h:#010x}")),
                record.code_bytes,
                record.census.instructions,
                record.census.unknown.values().sum::<usize>()
            );
            println!(
                "    decoder: {} decoded, {} zero words, {} undecoded{}",
                record.decoded,
                record.zero_words,
                record.undecoded,
                record
                    .first_undecoded
                    .map_or(String::new(), |(o, w)| format!(
                        ", first at code+{o:#x}: {w:#018x} ({})",
                        emulator_shader::census::identify(w).unwrap_or("?")
                    ))
            );
            for (o, w) in &record.undecoded_examples {
                println!(
                    "      undecoded code+{o:#x}: {w:#018x} ({})",
                    emulator_shader::census::identify(*w).unwrap_or("?")
                );
            }
            match &record.cfg {
                Ok(blocks) => println!("    cfg: {blocks} reachable blocks"),
                Err(e) => println!("    cfg: {e:?}"),
            }
            if let Some(h) = &record.sph {
                let outputs = h.fragment_outputs().map(|o| {
                    let c: Vec<String> = o
                        .colors
                        .iter()
                        .map(|c| {
                            format!(
                                "rt{}.{}=R{}",
                                c.target, b"xyzw"[c.component as usize] as char, c.register
                            )
                        })
                        .collect();
                    format!(
                        " outputs[{}] mask={:?} depth={:?}",
                        c.join(" "),
                        o.sample_mask,
                        o.depth
                    )
                });
                println!(
                    "    sph: {:?} v{} sass{} mrt={} kills={} omap={:#x} w19={:#x}{}",
                    h.kind(),
                    h.version(),
                    h.sass_version(),
                    h.mrt_enable(),
                    h.kills_pixels(),
                    h.words[18],
                    h.words[19],
                    outputs.unwrap_or_default()
                );
            }
            match &record.exec {
                Some(Ok(())) => println!("    exec (zero inputs): exits"),
                Some(Err(e)) => println!("    exec (zero inputs): {e:?}"),
                None => {}
            }
            match &record.spirv {
                Some(Ok(words)) => println!(
                    "    spirv: {} words, spirv-val: {}",
                    words.len(),
                    spirv_val(words)
                ),
                Some(Err(e)) => println!("    spirv: {e:?}"),
                None => {}
            }
            for (o, form) in &record.forms {
                println!("    form code+{o:#x}: {form}");
            }
        }
    }
    let total: u64 = samples.values().sum();
    if total > 0 {
        let mut hot: Vec<(u64, u64)> = samples.iter().map(|(pc, count)| (*pc, *count)).collect();
        hot.sort_by(|left, right| right.1.cmp(&left.1));
        println!(
            "pc samples: {total} taken, {} distinct; hottest:",
            hot.len()
        );
        for (pc, count) in hot.iter().take(12) {
            println!(
                "  {pc:#010x}: {count} ({:.1}%)",
                *count as f64 * 100.0 / total as f64
            );
        }
    }
    println!("--- end report ---");
}

fn read_image(path: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_IMAGE + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE || bytes.len() % 4 != 0 {
        return Err(
            "raw A64 image must be nonempty, at most 16 MiB, and a multiple of 4 bytes".into(),
        );
    }
    Ok(bytes)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Validate a translated module with `spirv-val` when it is installed
/// (diagnostics only; the emulator never depends on it).
fn spirv_val(words: &[u32]) -> String {
    use std::io::Write;
    let path = std::env::temp_dir().join(format!("emulator-census-{}.spv", std::process::id()));
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    if let Err(e) = std::fs::File::create(&path).and_then(|mut f| f.write_all(&bytes)) {
        return format!("not run ({e})");
    }
    let result = std::process::Command::new("spirv-val")
        .args(["--target-env", "vulkan1.1"])
        .arg(&path)
        .output();
    let _ = std::fs::remove_file(&path);
    match result {
        Ok(o) if o.status.success() => "ok".into(),
        Ok(o) => format!(
            "FAILED {}",
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .next()
                .unwrap_or("")
        ),
        Err(e) => format!("not run ({e})"),
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;
    use emulator_services::rejection_category;

    #[test]
    fn intervals_exclude_startup_and_keep_stalls_between_polls() {
        use std::time::{Duration, Instant};
        let mut samples = Intervals::default();
        let mut at = Instant::now();
        samples.record(at);
        assert_eq!(samples.summarize(), None);
        for ms in [10; 18].into_iter().chain([80, 120]) {
            at += Duration::from_millis(ms);
            samples.record(at);
        }
        assert_eq!(samples.summarize(), Some((20, 10.0, 80.0)));
        assert_eq!(samples.summarize(), None);
        samples.record(at + Duration::from_millis(4));
        samples.record(at + Duration::from_millis(10));
        assert_eq!(samples.summarize(), Some((2, 5.0, 6.0)));
    }

    #[test]
    fn image_variation_is_distinct_from_resolution_and_ignores_alpha() {
        use emulator_services::{DisplayBackend, DisplayImage};
        let display = HeadlessDisplay::default();
        for (pixels, count) in [
            (vec![0; 8], 0),
            (vec![8, 0, 0, 255, 8, 0, 0, 0], 0),
            (vec![8, 0, 0, 255, 0, 0, 0, 255], 1),
        ] {
            display
                .present(Ok(DisplayImage {
                    width: 2,
                    height: 1,
                    bgra: false,
                    pixels,
                }))
                .unwrap();
            assert_eq!(display.varied_rgb.get(), count);
        }
        assert!(display.present(Err("VI pending producer fence")).is_err());
        assert_eq!(
            (
                display.queued.get(),
                display.resolved.get(),
                display.varied_rgb.get()
            ),
            (4, 3, 1)
        );
    }

    #[test]
    fn state_family_summary_never_echoes_private_details() {
        assert!(state_families("private offsets: 0x1514) operation=draw").is_empty());
        assert_eq!(state_families("GPU method execution error: UnmodelledState(first private; 3 offsets: 0x1514 0x150 secret) operation=draw"),["counter","instrumentation"]);
    }
    #[test]
    fn summary_only_reports_static_categories() {
        assert_eq!(
            rejection_category("GPU method execution error: UnmodelledState(first secret)"),
            "UnmodelledState"
        );
        assert_eq!(
            rejection_category("GPU submission error: Decode(unknown)"),
            "Decode"
        );
        assert_eq!(
            rejection_category(
                "GPU submission error: Decode(UnsupportedPacket { word_offset: 7, header: 9 })"
            ),
            "Decode/packet"
        );
        assert_eq!(rejection_category("private detail"), "Other");
        for name in [
            "SubmitOverlapsReply",
            "SubmitWriteRanges",
            "SubmitOtherSyncpoint",
        ] {
            assert_eq!(rejection_category(name), name);
            assert_eq!(rejection_category(&format!("{name} private")), "Other");
        }
        for (error, category) in [
            ("SemaphoreOperation(7)", "SemaphoreOperation"),
            ("Semaphore(\"private\")", "Semaphore"),
            ("SemaphoreAcquire { address: 1 }", "SemaphoreAcquire"),
            ("UninitializedRegister", "UninitializedRegister"),
        ] {
            assert_eq!(
                rejection_category(&format!("GPU method execution error: {error}")),
                category
            );
        }
        assert_eq!(
            rejection_category(
                "GPU method execution error: UnmodelledState(private) operation=color-clear"
            ),
            "UnmodelledState/color-clear"
        );
        assert_eq!(rejection_category("GPU method execution error: UnmodelledState(private) operation=unknown private argument"),"UnmodelledState");
    }

    #[test]
    fn offscreen_guest_and_vi_guest_have_distinct_counters() {
        for (image, draws, queued) in [
            (
                include_bytes!("../../../examples/homebrew/nv-draw.nro").as_slice(),
                3, // Two draws plus one retained-state redraw. Rejected work does not count.
                0,
            ),
            (
                include_bytes!("../../../examples/homebrew/vi-scanout.nro").as_slice(),
                0,
                2,
            ),
        ] {
            let sink = std::rc::Rc::new(HeadlessDisplay::default());
            let manager = emulator_services::ServiceManager::with_display(sink.clone());
            let stats = manager.channel_stats();
            let mut session = Session::from_nro_with_services(image, manager).unwrap();
            assert_eq!(session.run(10000).unwrap(), RunOutcome::Exited);
            assert_eq!(stats.get().draws, draws);
            assert_eq!(stats.get().clears, u64::from(draws > 0));
            assert_eq!(sink.queued.get(), queued);
            assert_eq!(sink.resolved.get(), queued);
        }
    }

    #[test]
    fn invalid_image_is_not_resolved() {
        use emulator_services::DisplayBackend;
        let sink = HeadlessDisplay::default();
        assert!(sink.present(Err("unsupported")).is_err());
        assert_eq!((sink.queued.get(), sink.resolved.get()), (1, 0));
        assert_eq!(sink.failure.get(), Some("unsupported"));
    }
}
