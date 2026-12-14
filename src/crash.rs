//! Crash reporting — turn a silent disappearance into a popup that says *why*.
//!
//! kadr links a lot of native code: libmpv (video), libheif (HEIC), libraw
//! (`raw_r.dll`), mozjpeg (JPEG) and the OpenGL driver. When any of those
//! walks off a cliff the result is a *Windows structured exception* (access
//! violation, stack overflow, …) — **not** a Rust panic. The release build is
//! `panic = "abort"` with `windows_subsystem = "windows"` (no console), so
//! today such a fault just makes the process vanish with no hint of the cause.
//!
//! `install()` wires up two catch-alls that both funnel into one reporter:
//!
//!   * `std::panic::set_hook`         — Rust panics, on any thread
//!   * `SetUnhandledExceptionFilter`  — native / OS structured exceptions
//!
//! The reporter writes a full log to kadr's state folder (fault address,
//! faulting module, and every stack frame as `module+0xoffset` so a stripped
//! release binary can still be symbolised offline), shows a modal message box
//! with the short reason, then hard-exits the process.
//!
//! Some deaths reach *neither* hook: an allocation-failure abort (a file that
//! claims impossible dimensions), a stack overflow (both are printed to a
//! stderr that a windowed build doesn't have, then `abort()`), or a C library
//! calling `exit()`. For those, [`Breadcrumb`] leaves a note on disk saying
//! what kadr was doing; if it's still there next launch, `install()` shows it.
//!
//! On Linux the native-crash half is a signal handler instead, in
//! [`linux`]: it writes the same facts without allocating, then re-runs kadr
//! to write the log and show the popup. Panics, breadcrumbs and the `exit()`
//! hook are the same code on both.
#[cfg(not(windows))]
mod linux;

#[cfg(not(windows))]
pub use linux::report_pending;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(windows)]
use std::sync::atomic::{AtomicU8, AtomicU32};

/// Flipped to `true` the moment we start reporting a crash, so the
/// panic-hook → `abort()` → structured-exception cascade only ever produces
/// one dialog.
static REPORTING: AtomicBool = AtomicBool::new(false);

/// Per-process counter so concurrent [`Breadcrumb`]s don't share a file.
static CRUMB_SEQ: AtomicU64 = AtomicU64::new(0);

/// Set once eframe's own shutdown starts, so the `atexit` hook can tell a
/// normal close apart from an unexpected `exit()` call.
static NORMAL_EXIT: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);

#[cfg(windows)]
static COM_STATE: AtomicU8 = AtomicU8::new(0);

static COM_TEST: AtomicBool = AtomicBool::new(false);

static UI_TEST: AtomicBool = AtomicBool::new(false);

static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

static UI_THREAD: std::sync::OnceLock<std::thread::ThreadId> = std::sync::OnceLock::new();

static NOTES: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

#[cfg(windows)]
static OS_VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

const KEEP_NOTES: usize = 20;

const KEEP_REPORTS: usize = 20;

const PENDING_REPORT: &str = "pending-report.txt";

#[cfg(windows)]
static COM_LAST_ALIVE: std::sync::Mutex<&'static str> = std::sync::Mutex::new("");

#[cfg(windows)]
static COM_ALIVE_SINCE: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

// ─────────────────────────────────────────────────────────────────────────────
// Breadcrumbs — the catch-all for deaths that bypass both hooks
// ─────────────────────────────────────────────────────────────────────────────

/// While alive, a file on disk records what the app is attempting. Dropped on
/// normal completion (file removed); left behind only if the process dies hard
/// without unwinding. `install()` surfaces a leftover on the next launch.
///
/// ```ignore
/// let _crumb = crash::Breadcrumb::new(format!("opening {}", path.display()));
/// // …risky decode…
/// ```
#[must_use = "bind to a variable (`let _crumb = …`); dropping it immediately clears the breadcrumb"]
pub struct Breadcrumb {
    path: PathBuf,
    file: Option<PathBuf>,
}

/// The files that have a live breadcrumb.
static LIVE_FILES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

impl Breadcrumb {
    /// Work that isn't about one file.
    pub fn new(what: impl AsRef<str>) -> Self {
        Self::start(what.as_ref(), None)
    }

    /// Work on one file. Dying during it counts against that file (see
    /// `blocklist`).
    pub fn file(action: &str, path: &std::path::Path) -> Self {
        let what = format!("{action} {}", path.display());
        Self::start(&what, Some(("file", path)))
    }

    /// A video that stays open while mpv works on it.
    pub fn playing(path: &std::path::Path) -> Self {
        let what = format!("playing {}", path.display());
        Self::start(&what, Some(("video", path)))
    }

    fn start(what: &str, file: Option<(&str, &std::path::Path)>) -> Self {
        // a crash being reported owns the breadcrumbs now
        if REPORTING.load(Ordering::SeqCst) {
            return Self {
                path: PathBuf::new(),
                file: None,
            };
        }
        let id = CRUMB_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = crate::config::state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("activity-{}-{id}.txt", std::process::id()));
        let mut text = format!("{}\n{what}", stamp_human());
        let file = file.and_then(|(kind, file)| {
            let name = file.to_str()?;
            text.push_str(&format!("\n@{kind}\t{}\t{name}", current_thread()));
            Some(file.to_path_buf())
        });
        if let Some(file) = &file {
            let mut live = LIVE_FILES.lock().unwrap_or_else(|e| e.into_inner());
            live.push(file.clone());
        }
        let _ = std::fs::write(&path, text);
        Self { path, file }
    }
}

impl Drop for Breadcrumb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let Some(file) = &self.file else {
            return;
        };
        let mut live = LIVE_FILES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = live.iter().position(|f| f == file) {
            live.swap_remove(i);
        }
        let finished = !live.contains(file);
        drop(live);
        if finished && !NORMAL_EXIT.load(Ordering::SeqCst) && !REPORTING.load(Ordering::SeqCst) {
            crate::blocklist::clear_suspect(file);
        }
    }
}

#[cfg(windows)]
fn current_thread() -> u32 {
    // GetCurrentThreadId has no preconditions
    unsafe { winapi::um::processthreadsapi::GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn current_thread() -> u32 {
    // SAFETY: gettid has no preconditions
    unsafe { libc::syscall(libc::SYS_gettid) as u32 }
}

/// The calling thread, as the place a crash happened.
fn here(in_mpv: bool) -> crate::blocklist::Site {
    let thread = current_thread();
    #[cfg(windows)]
    let main_thread = thread == MAIN_THREAD.load(Ordering::Relaxed);
    #[cfg(not(windows))]
    let main_thread = thread == std::process::id();
    crate::blocklist::Site {
        thread,
        main_thread,
        in_mpv,
    }
}

/// The text of one breadcrumb file, split into what to show and the file it was
/// about.
fn split_crumb(text: &str, order: u64) -> (&str, Option<crate::blocklist::InFlight>) {
    let Some((shown, about)) = text.split_once("\n@") else {
        return (text, None);
    };
    let mut parts = about.splitn(3, '\t');
    let kind = parts.next();
    let thread = parts.next().and_then(|t| t.parse().ok());
    let file = match (kind, thread, parts.next()) {
        (Some(kind), Some(thread), Some(path)) => Some(crate::blocklist::InFlight {
            path: path.into(),
            thread,
            playing: kind == "video",
            order,
        }),
        _ => None,
    };
    (shown, file)
}

fn crumb_owner(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("activity-")?.strip_suffix(".txt")?;
    Some(
        rest.split_once('-')
            .and_then(|(pid, _)| pid.parse().ok())
            .unwrap_or(0),
    )
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::minwinbase::STILL_ACTIVE;
    use winapi::um::processthreadsapi::{GetExitCodeProcess, OpenProcess};
    use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;
    if pid == 0 {
        return false;
    }
    // the handle is null checked and closed exactly once
    // `code` is a valid local for the duration of the call
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn process_alive(pid: u32) -> bool {
    pid != 0 && std::path::Path::new(&format!("/proc/{pid}")).exists()
}

/// Remove this process's breadcrumbs and any dead process's, flagging the files
/// they blame. `site` is where the crash being reported happened, if it was
/// caught. Returns the newest breadcrumb's text.
fn take_breadcrumbs(site: Option<crate::blocklist::Site>) -> Option<String> {
    let me = std::process::id();
    let dir = crate::config::state_dir();
    let mut newest: Option<((bool, std::time::SystemTime), String)> = None;
    let mut in_flight: std::collections::BTreeMap<u32, Vec<crate::blocklist::InFlight>> =
        std::collections::BTreeMap::new();
    let mut taken = Vec::new();
    let entries = std::fs::read_dir(&dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(owner) = crumb_owner(&name) else {
            continue;
        };
        let mine = owner == me;
        if !mine && process_alive(owner) {
            continue;
        }
        let when = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let order = name
            .trim_end_matches(".txt")
            .rsplit('-')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        taken.push(entry.path());
        let (shown, file) = split_crumb(&text, order);
        if let Some(file) = file {
            in_flight.entry(owner).or_default().push(file);
        }
        if newest.as_ref().is_none_or(|(key, _)| (mine, when) >= *key) {
            newest = Some(((mine, when), shown.to_string()));
        }
    }
    let mut skipped = Vec::new();
    for (owner, files) in in_flight {
        // a crash from an earlier run is recognised by its thread
        let site = site.filter(|s| owner == me || files.iter().any(|f| f.thread == s.thread));
        skipped.extend(crate::blocklist::blame(&files, site));
    }
    for path in taken {
        let _ = std::fs::remove_file(path);
    }
    newest.map(|(_, mut text)| {
        for path in skipped {
            text.push_str(&format!("\nkadr will skip from now on: {}", path.display()));
        }
        text
    })
}

fn clear_own_breadcrumbs() {
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir(crate::config::state_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if crumb_owner(&entry.file_name().to_string_lossy()) == Some(me) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Install the panic hook and (on Windows) the unhandled-exception filter.
/// Call this as the very first thing in `main()`.
pub fn install() {
    let _ = STARTED.set(std::time::Instant::now());
    let _ = UI_THREAD.set(std::thread::current().id());
    #[cfg(windows)]
    remember_os_version();
    #[cfg(windows)]
    remember_main_thread();
    #[cfg(windows)]
    pin_shell_modules();
    #[cfg(windows)]
    watch_dlls();
    snapshot_modules();

    // A Linux crash whose report didn't get made last time (see `linux`).
    // It takes the breadcrumbs with it, so they don't get a popup of their own.
    #[cfg(not(windows))]
    linux::report_leftover();

    // A leftover breadcrumb means the last run died in a way neither hook can
    // catch. Report it before arming anything for this run.
    if let Some(activity) = take_breadcrumbs(None) {
        let (when, what) = activity.split_once('\n').unwrap_or(("", activity.as_str()));
        let when = when.trim();
        let what = what.trim();
        write_log(
            env!("CARGO_PKG_VERSION"),
            "kadr closed without warning last time.",
            &format!(
                "kind          : kadr ended without reaching any crash handler\n\
                 last activity : {when}  —  {what}\n\n\
                 Usual causes: the machine ran out of memory, kadr was force-closed,\n\
                 or Windows shut down. If it happens again with the same file, that\n\
                 file is the likely cause."
            ),
        );
    }
    prune_reports();

    std::panic::set_hook(Box::new(move |info| {
        let (short, summary, trace) = format_panic(info);
        // Still print — helps when a console *is* attached (debug builds).
        eprintln!("\n=== kadr panic ===\n{summary}\n\n{trace}\n");
        report(
            "kadr stopped because of an internal error (panic).",
            &short,
            &summary,
            &trace,
            101,
        );
    }));

    install_exit_hook();

    #[cfg(windows)]
    install_seh();
    #[cfg(not(windows))]
    linux::install();
}

#[cfg(windows)]
fn pin_shell_modules() {
    use winapi::um::libloaderapi::{
        GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
        LoadLibraryExW,
    };
    let name: Vec<u16> = "explorerframe.dll\0".encode_utf16().collect();
    // `name` is a nul terminated utf-16 string that outlives both calls
    // LoadLibraryExW gets a null file handle as the api requires
    // LOAD_LIBRARY_SEARCH_SYSTEM32 maens only the real sys32 can be loaded
    // planted DLL can't be picked up
    // null return is handled by skipping the pin
    // GetModuleHandleExW only writes the handle into `pinned`
    // pinning just keeps the DLL loaded until the process exits so no memory is freed
    // no pointers are dereferenced and no code from the DLL is called
    unsafe {
        let module = LoadLibraryExW(
            name.as_ptr(),
            core::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if !module.is_null() {
            let mut pinned: winapi::shared::minwindef::HMODULE = core::ptr::null_mut();
            GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_PIN, name.as_ptr(), &mut pinned);
        }
    }
}

/// `file`, if given, is treated as the file being worked on when it dies.
pub fn test(kind: &str, file: Option<&std::path::Path>) {
    let what = format!("crash test: {kind}");
    let _crumb = match file {
        Some(file) => Breadcrumb::file(&what, file),
        None => Breadcrumb::new(&what),
    };
    match kind {
        "panic" => panic!("crash test"),
        "native" => raise_test_exception(),
        "exit" => {
            unsafe extern "C" {
                fn exit(code: i32) -> !;
            }
            // SAFETY: C's exit() takes any int and never returns; it runs kadr's own atexit
            // handler, which is what this test checks.
            unsafe { exit(3) }
        }
        "hard" => std::process::abort(),
        _ => show_popup(
            "kadr — crash test",
            "Usage: kadr --crash-test panic | native | exit | hard [file], or ui",
        ),
    }
}

#[cfg(windows)]
fn raise_test_exception() {
    use winapi::um::errhandlingapi::RaiseException;
    let args: [usize; 2] = [0, 0xDEAD];
    // `args` holds the 2 values passed as the count and outlives the call.
    // RaiseException only raises a windows exception nothing catches it, so it goes to kadr's own crash handler.
    unsafe { RaiseException(0xC000_0005, 0, 2, args.as_ptr()) };
}

#[cfg(not(windows))]
fn raise_test_exception() {
    linux::raise_test_fault();
}

/// Give the current thread the same stack-overflow headroom the main thread
/// gets, so `seh_filter` can still run if this thread overflows its stack.
/// Call at the top of any `thread::spawn` closure that decodes files or calls
/// into native libraries.
#[cfg(windows)]
pub fn guard_thread_stack() {
    let mut guarantee: u32 = 32 * 1024;
    unsafe {
        SetThreadStackGuarantee(&mut guarantee);
    }
}

#[cfg(not(windows))]
pub use linux::guard_thread_stack;

/// Re-arm kadr's own exception filter. Some GPU drivers install their own
/// `SetUnhandledExceptionFilter` during OpenGL context creation, silently
/// replacing ours — call this once the GL context exists to win it back.
/// (On Linux it re-installs the signal handlers, for the same reason.)
#[cfg(windows)]
pub fn reassert() {
    install_seh();
}

#[cfg(not(windows))]
pub use linux::reassert;

/// Call when eframe's shutdown begins, so `on_process_exit` below knows the
/// close was expected instead of logging a normal quit as a crash.
pub fn mark_normal_exit() {
    NORMAL_EXIT.store(true, Ordering::SeqCst);
    clear_own_breadcrumbs();
}

fn install_exit_hook() {
    unsafe extern "C" {
        fn atexit(cb: extern "C" fn()) -> i32;
    }
    unsafe {
        atexit(on_process_exit);
    }
}

/// Catches a native library calling `exit()` directly — no panic, no Windows
/// exception, so neither other hook ever sees it. No stack trace is possible
/// here, but it beats the process just vanishing.
extern "C" fn on_process_exit() {
    if NORMAL_EXIT.load(Ordering::SeqCst) {
        clear_own_breadcrumbs();
        return;
    }
    if REPORTING.swap(true, Ordering::SeqCst) {
        return;
    }
    let crumb = take_breadcrumbs(Some(here(false)));
    #[cfg(windows)]
    let kind = "kind          : process exited via exit(), not a panic or Windows exception";
    #[cfg(not(windows))]
    let kind = "kind          : process exited via exit(), not a panic or crash signal";
    let full = compose(kind, crumb.as_deref(), &capture_stack());
    let headline = "kadr exited unexpectedly.";
    let saved = write_log(env!("CARGO_PKG_VERSION"), headline, &full);
    let mut text = String::from(headline);
    match &saved {
        Some(path) => text.push_str(&format!("\n\nFull crash report:\n{}", path.display())),
        None => text.push_str("\n\n(could not write a crash log)"),
    }
    show_popup("kadr — crash report", &text);
}

// ─────────────────────────────────────────────────────────────────────────────
// Panic path
// ─────────────────────────────────────────────────────────────────────────────

fn format_panic(info: &std::panic::PanicHookInfo<'_>) -> (String, String, String) {
    let payload = info.payload();
    let msg = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_string());

    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "unknown location".to_string());

    let thread = std::thread::current();
    let thread = thread.name().unwrap_or("<unnamed>").to_string();

    // `force_capture` works even without RUST_BACKTRACE=1.
    let backtrace = std::backtrace::Backtrace::force_capture().to_string();
    let trace = if backtrace.contains("kadr::") {
        format!("---- backtrace ----\n{backtrace}")
    } else {
        capture_stack()
    };

    let short = format!("{msg}\n\nat {location}\nthread: {thread}");
    let summary = format!(
        "kind          : Rust panic\n\
         message       : {msg}\n\
         location      : {location}\n\
         thread        : {}",
        thread_label()
    );
    (short, summary, trace)
}

// ─────────────────────────────────────────────────────────────────────────────
// Windows structured-exception path
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    // kernel32 exports declared here directly to keep the `winapi` feature
    // surface (and any per-version module churn) small.
    fn RtlCaptureStackBackTrace(
        frames_to_skip: u32,
        frames_to_capture: u32,
        back_trace: *mut *mut core::ffi::c_void,
        back_trace_hash: *mut u32,
    ) -> u16;
    fn SetThreadStackGuarantee(stack_size_in_bytes: *mut u32) -> i32;
    fn SetErrorMode(u_mode: u32) -> u32;
}

#[cfg(windows)]
fn install_seh() {
    use winapi::um::errhandlingapi::SetUnhandledExceptionFilter;

    // Suppress the default "kadr.exe has stopped working" WER dialog — ours
    // replaces it.
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOGPFAULTERRORBOX: u32 = 0x0002;

    // Reserve stack for the filter to run in even when the crash *is* a stack
    // overflow. Per-thread; covers the main/UI thread where most faults land.
    let mut guarantee: u32 = 32 * 1024;

    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
        SetThreadStackGuarantee(&mut guarantee);
        SetUnhandledExceptionFilter(Some(seh_filter));
    }
}

#[cfg(windows)]
unsafe extern "system" fn seh_filter(info: *mut winapi::um::winnt::EXCEPTION_POINTERS) -> i32 {
    use std::fmt::Write as _;
    use winapi::um::processthreadsapi::GetCurrentThreadId;

    let headline = "kadr crashed inside native code (access violation or similar).";

    unsafe {
        // Pull the few fields we need out of the EXCEPTION_RECORD up front.
        let (code, addr, av_kind, av_addr) = if info.is_null() || (*info).ExceptionRecord.is_null()
        {
            (0u32, 0usize, None, 0usize)
        } else {
            let rec = &*(*info).ExceptionRecord;
            let code = rec.ExceptionCode;
            let addr = rec.ExceptionAddress as usize;
            // For access violations / in-page errors, ExceptionInformation holds
            // [operation, faulting-address], operation 0=read 1=write 8=exec.
            let (kind, bad) =
                if matches!(code, 0xC000_0005 | 0xC000_0006) && rec.NumberParameters >= 2 {
                    let kind = match rec.ExceptionInformation[0] {
                        0 => "read from",
                        1 => "write to",
                        8 => "execute (DEP) at",
                        _ => "access",
                    };
                    (Some(kind), rec.ExceptionInformation[1])
                } else {
                    (None, 0)
                };
            (code, addr, kind, bad)
        };

        // Another thread already reporting (or a fault inside this handler)?
        // Bail before doing any allocation.
        if REPORTING.swap(true, Ordering::SeqCst) {
            hard_exit(code.max(1));
        }

        let name = exception_name(code);
        let module = module_for(addr);

        let mut trace = stack_from(addr);
        #[cfg(target_arch = "x86_64")]
        if !info.is_null() && !(*info).ContextRecord.is_null() {
            trace.push('\n');
            trace.push_str(&registers(&*(*info).ContextRecord));
        }

        let in_mpv = module
            .as_ref()
            .is_some_and(|(m, _)| m.to_ascii_lowercase().contains("mpv"));
        let crumb = take_breadcrumbs(Some(here(in_mpv)));

        let mut short = String::new();
        let _ = write!(short, "{name}");
        if let Some(kind) = av_kind {
            let _ = write!(short, "  —  invalid {kind} 0x{av_addr:X}");
        }
        match &module {
            Some((m, off)) => {
                let _ = write!(short, "\nin {m}+0x{off:X}");
            }
            None => {
                let _ = write!(short, "\nat 0x{addr:X}");
            }
        }

        let mut full = String::with_capacity(4096);
        let _ = writeln!(full, "kind          : Windows structured exception");
        let _ = writeln!(full, "exception     : {name} (0x{code:08X})");
        let thread = GetCurrentThreadId();
        let role = if thread == MAIN_THREAD.load(Ordering::Relaxed) {
            "ui"
        } else {
            "worker"
        };
        let _ = writeln!(full, "thread        : {role} (id {thread})");
        if let Some(kind) = av_kind {
            let _ = writeln!(full, "invalid access: {kind} 0x{av_addr:016X}");
            match module_for(av_addr) {
                Some((m, off)) => {
                    let _ = writeln!(full, "  ...inside   : {m}+0x{off:X}");
                }
                None => {
                    let _ = writeln!(full, "  ...inside   : (not in any loaded module)");
                }
            }
        }
        match &module {
            Some((m, off)) => {
                let _ = writeln!(full, "faulting ip   : {m}+0x{off:X}  (0x{addr:016X})");
            }
            None => {
                let _ = writeln!(full, "faulting ip   : 0x{addr:016X}  (unknown module)");
            }
        }
        let full = compose(&full, crumb.as_deref(), &trace);

        let saved = write_log(env!("CARGO_PKG_VERSION"), headline, &full);
        let mut text = format!("{headline}\n\n{short}");
        match &saved {
            Some(path) => text.push_str(&format!("\n\nFull crash report:\n{}", path.display())),
            None => text.push_str("\n\n(could not write a crash log)"),
        }
        show_popup("kadr — crash report", &text);

        hard_exit(code.max(1));
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn registers(c: &winapi::um::winnt::CONTEXT) -> String {
    let all = [
        ("rax", c.Rax),
        ("rbx", c.Rbx),
        ("rcx", c.Rcx),
        ("rdx", c.Rdx),
        ("rsi", c.Rsi),
        ("rdi", c.Rdi),
        ("rbp", c.Rbp),
        ("rsp", c.Rsp),
        ("r8 ", c.R8),
        ("r9 ", c.R9),
        ("r10", c.R10),
        ("r11", c.R11),
        ("r12", c.R12),
        ("r13", c.R13),
        ("r14", c.R14),
        ("r15", c.R15),
        ("rip", c.Rip),
    ];
    let mut out = String::from("---- registers ----\n");
    for row in all.chunks(2) {
        for (name, value) in row {
            out.push_str(&format!("  {name} 0x{value:016X}"));
        }
        out.push('\n');
    }
    out
}

/// Human name for a Windows exception / NTSTATUS code.
#[cfg(windows)]
fn exception_name(code: u32) -> &'static str {
    match code {
        0xC000_0005 => "ACCESS_VIOLATION",
        0xC000_0006 => "IN_PAGE_ERROR",
        0xC000_001D => "ILLEGAL_INSTRUCTION",
        0xC000_0096 => "PRIVILEGED_INSTRUCTION",
        0xC000_00FD => "STACK_OVERFLOW",
        0xC000_0094 => "INTEGER_DIVIDE_BY_ZERO",
        0xC000_0095 => "INTEGER_OVERFLOW",
        0xC000_008C => "ARRAY_BOUNDS_EXCEEDED",
        0xC000_008E => "FLOAT_DIVIDE_BY_ZERO",
        0xC000_0090 => "FLOAT_INVALID_OPERATION",
        0xC000_00FE => "TIMEOUT",
        0x8000_0002 => "DATATYPE_MISALIGNMENT",
        0x8000_0003 => "BREAKPOINT",
        0x8000_0004 => "SINGLE_STEP",
        0xC000_0409 => "STACK_BUFFER_OVERRUN / __fastfail",
        0xC000_0374 => "HEAP_CORRUPTION",
        0xC000_0017 => "NO_MEMORY",
        0xC000_0025 => "NONCONTINUABLE_EXCEPTION",
        0xC000_001E => "INVALID_DISPOSITION",
        0xE06D_7363 => "unhandled C++ exception",
        0 => "no exception record available",
        _ => "unrecognised exception",
    }
}

/// Snapshot of every loaded module's (base, size, name), built by
/// `snapshot_modules` while the process is healthy. Crash-time code reads
/// this instead of asking the loader directly — see `snapshot_modules` for
/// why.
#[cfg(windows)]
static MODULE_CACHE: std::sync::Mutex<Vec<(usize, usize, String, bool)>> =
    std::sync::Mutex::new(Vec::new());

/// Record the current module list somewhere crash-time code can read it
/// without going through the loader. `GetModuleHandleExW`, `GetModuleFileNameW`
/// and `EnumProcessModules` all need the loader lock internally — if the
/// thread that's crashing happened to be mid-`LoadLibrary` (exactly how
/// `heif.dll`/`raw_r.dll` get loaded) when it died, calling any of those from
/// inside the exception handler blocks on a lock that's never coming back,
/// and the crash popup just never shows up. Call this while things are fine
/// (app startup, after the GL context exists) so crash time is a plain,
/// lock-free scan of an already-built list instead.
#[cfg(windows)]
pub fn snapshot_modules() {
    use std::os::windows::ffi::OsStringExt;
    use winapi::shared::minwindef::HMODULE;
    use winapi::um::libloaderapi::GetModuleFileNameW;
    use winapi::um::processthreadsapi::GetCurrentProcess;
    use winapi::um::psapi::{EnumProcessModules, GetModuleInformation, MODULEINFO};

    let mut list = Vec::new();
    unsafe {
        let process = GetCurrentProcess();
        let mut modules: [HMODULE; 256] = [core::ptr::null_mut(); 256];
        let mut needed: u32 = 0;
        let cb = (modules.len() * core::mem::size_of::<HMODULE>()) as u32;
        if EnumProcessModules(process, modules.as_mut_ptr(), cb, &mut needed) != 0 {
            let count = (needed as usize / core::mem::size_of::<HMODULE>()).min(modules.len());
            for &hmod in modules.iter().take(count) {
                let mut buf = [0u16; 260];
                let len = GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) as usize;
                if len == 0 {
                    continue;
                }
                let os = std::ffi::OsString::from_wide(&buf[..len.min(buf.len())]);
                let name = std::path::Path::new(&os)
                    .file_name()
                    .and_then(|f| f.to_str())
                    .map(str::to_string)
                    .unwrap_or_default();

                let mut info: MODULEINFO = core::mem::zeroed();
                if GetModuleInformation(
                    process,
                    hmod,
                    &mut info,
                    core::mem::size_of::<MODULEINFO>() as u32,
                ) != 0
                {
                    list.push((
                        info.lpBaseOfDll as usize,
                        info.SizeOfImage as usize,
                        name,
                        false,
                    ));
                }
            }
        }
    }

    if let Ok(mut cache) = MODULE_CACHE.lock() {
        cache.retain(|m| m.3);
        cache.extend(list);
    }
}

/// Linux reads the live library list at crash time (see `linux`), so there's
/// nothing to snapshot.
#[cfg(not(windows))]
pub fn snapshot_modules() {}

/// Resolve an address to `(module file name, offset from module base)`
/// against the snapshot from `snapshot_modules`.
#[cfg(windows)]
fn module_for(addr: usize) -> Option<(String, usize)> {
    if addr == 0 {
        return None;
    }
    let cache = MODULE_CACHE.try_lock().ok()?;
    let mut unloaded = None;
    for (base, size, name, gone) in cache.iter() {
        if addr >= *base && addr < base + size {
            if !gone {
                return Some((name.clone(), addr - base));
            }
            unloaded = Some((format!("{name}[unloaded]"), addr - base))
        }
    }
    unloaded
}

/// Every loaded module's name, base address and size, from the snapshot —
/// lets a stack frame or bad-access address be matched against a module by
/// hand if it doesn't resolve directly.
#[cfg(windows)]
fn loaded_modules() -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "---- loaded modules ----");
    match MODULE_CACHE.try_lock() {
        Ok(cache) if !cache.is_empty() => {
            for (base, size, name, gone) in cache.iter() {
                let mark = if *gone { " [unloaded]" } else { "" };
                let _ = writeln!(
                    out,
                    "  {name:<28} base=0x{base:016X}  size=0x{size:X}{mark}"
                );
            }
        }
        _ => {
            let _ = writeln!(out, "(no module snapshot taken)");
        }
    }
    out
}

#[cfg(not(windows))]
use linux::loaded_modules;

#[cfg(windows)]
fn capture_stack() -> String {
    stack_from(0)
}

#[cfg(windows)]
fn stack_from(fault: usize) -> String {
    use std::fmt::Write as _;
    let mut frames: [*mut core::ffi::c_void; 62] = [core::ptr::null_mut(); 62];
    // `frames` is a writable buffer of the length passed
    // and the hash pointer may be null
    let n = unsafe {
        RtlCaptureStackBackTrace(
            0,
            frames.len() as u32,
            frames.as_mut_ptr(),
            core::ptr::null_mut(),
        )
    } as usize;
    let all = &frames[..n.min(frames.len())];
    let start = all.iter().position(|f| *f as usize == fault).unwrap_or(0);
    let shown = &all[start..];
    let mut stack = String::new();
    let _ = writeln!(
        stack,
        "---- stack ({} frames, return addresses) ----",
        shown.len()
    );
    stack.push_str(&frames_text(shown, "   "));
    stack
}

#[cfg(not(windows))]
use linux::capture_stack;

#[cfg(windows)]
fn frames_text(frames: &[*mut core::ffi::c_void], indent: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for (i, frame) in frames.iter().enumerate() {
        let retard = *frame as usize;
        match module_for(retard) {
            Some((m, off)) => {
                let _ = writeln!(out, "{indent}#{i:02} {m}+0x{off:X}");
            }
            None => {
                let _ = writeln!(out, "{indent}#{i:02} 0x{retard:016X}");
            }
        }
    }
    out
}

#[cfg(windows)]
#[repr(C)]
struct UniString {
    length: u16,
    _maximum_length: u16,
    buffer: *const u16,
}

#[cfg(windows)]
#[repr(C)]
struct DLLNotifData {
    _flags: u32,
    _full_dll_name: *const UniString,
    base_dll_name: *const UniString,
    dll_base: *mut core::ffi::c_void,
    image_size: u32,
}

#[cfg(windows)]
#[repr(C)]
struct DLLEvent {
    when: String,
    thread: u32,
    loaded: bool,
    name: String,
    base: usize,
    stack: String,
}

#[cfg(windows)]
static DLL_EVENTS: std::sync::Mutex<std::collections::VecDeque<DLLEvent>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

#[cfg(windows)]
extern "system" fn dll_notif(
    reason: u32,
    data: *const DLLNotifData,
    _context: *mut core::ffi::c_void,
) {
    use winapi::um::processthreadsapi::GetCurrentThreadId;

    if data.is_null() || REPORTING.load(Ordering::SeqCst) {
        return;
    }
    let loaded = reason == 1;
    // data is null checked and the loadder keeps it valid
    // length is halved for the u16 count
    let (name, base, size, thread) = unsafe {
        let data = &*data;
        let name = match data.base_dll_name.as_ref() {
            Some(s) if !s.buffer.is_null() => String::from_utf16_lossy(
                core::slice::from_raw_parts(s.buffer, s.length as usize / 2),
            ),
            _ => String::from("?"),
        };
        (
            name,
            data.dll_base as usize,
            data.image_size as usize,
            GetCurrentThreadId(),
        )
    };
    let stack = if loaded {
        String::new()
    } else {
        let mut frames: [*mut core::ffi::c_void; 24] = [core::ptr::null_mut(); 24];
        // frames is writeable buffer of passed length
        // and the hash pointer may be null
        let miguel = unsafe {
            RtlCaptureStackBackTrace(
                1,
                frames.len() as u32,
                frames.as_mut_ptr(),
                core::ptr::null_mut(),
            )
        } as usize;
        frames_text(&frames[..miguel.min(frames.len())], "      ")
    };
    if let Ok(mut cache) = MODULE_CACHE.lock() {
        if loaded {
            if !cache.iter().any(|m| m.0 == base && !m.3) {
                cache.push((base, size, name.clone(), false));
            }
        } else if let Some(m) = cache.iter_mut().find(|m| m.0 == base && !m.3) {
            m.3 = true;
        }
    }
    let event = DLLEvent {
        when: stamp_human(),
        thread,
        loaded,
        name,
        base,
        stack,
    };
    if let Ok(mut events) = DLL_EVENTS.lock() {
        if events.len() >= 48 {
            match events.iter().position(|e| e.loaded) {
                Some(i) => {
                    events.remove(i);
                }
                None => {
                    events.pop_front();
                }
            }
        }
        events.push_back(event);
    }
}

#[cfg(windows)]
fn watch_dlls() {
    use winapi::shared::minwindef::FARPROC;
    use winapi::um::libloaderapi::{GetModuleHandleW, GetProcAddress};
    type Callback = unsafe extern "system" fn(u32, *const DLLNotifData, *mut core::ffi::c_void);
    type Register = unsafe extern "system" fn(
        u32,
        Callback,
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> i32;
    let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
    // `ntdll` is nul terminated and outlives the calls
    // ntdll is always loaded so the handle is never freed
    // LdrRegisterDllNotification has exactly the `Register` signature
    // and `dll_notif` matches the callback type it expects
    unsafe {
        let module = GetModuleHandleW(ntdll.as_ptr());
        if module.is_null() {
            return;
        }
        let proc = GetProcAddress(module, c"LdrRegisterDllNotification".as_ptr());
        if proc.is_null() {
            return;
        }
        let register = core::mem::transmute::<FARPROC, Register>(proc);
        let mut cookie: *mut core::ffi::c_void = core::ptr::null_mut();
        register(0, dll_notif, core::ptr::null_mut(), &mut cookie);
    }
}

#[cfg(windows)]
fn dll_history() -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "---- DLL history ----");
    match DLL_EVENTS.try_lock() {
        Ok(events) if !events.is_empty() => {
            for e in events.iter() {
                let what = if e.loaded { "load  " } else { "UNLOAD" };
                let _ = writeln!(
                    out,
                    "  {}  {what}  {:<28} base=0x{:016X}  thread {}",
                    e.when, e.name, e.base, e.thread
                );
                out.push_str(&e.stack);
            }
        }
        Ok(_) => {
            let _ = writeln!(out, "  (none since startup)");
        }
        Err(_) => {
            let _ = writeln!(out, "  (busy)");
        }
    }
    out
}

/// Linux has no load/unload notifications to keep a history from.
#[cfg(not(windows))]
fn dll_history() -> String {
    String::new()
}

#[cfg(windows)]
fn build_id() -> String {
    use winapi::um::libloaderapi::GetModuleHandleW;
    use winapi::um::winnt::{IMAGE_DOS_HEADER, IMAGE_NT_HEADERS64};
    // GetModuleHandleW(null) returns .exe's own image base
    // and stays mapped for the whole process lifetime
    // and always begins with valid dos and nt headers which both read unaligned by value
    // so no references to that memory are created
    unsafe {
        let base = GetModuleHandleW(core::ptr::null()) as *const u8;
        if base.is_null() {
            return String::from("unknown");
        }
        let dos = base.cast::<IMAGE_DOS_HEADER>().read_unaligned();
        let nt = base
            .add(dos.e_lfanew as usize)
            .cast::<IMAGE_NT_HEADERS64>()
            .read_unaligned();
        format!(
            "{:08X}{:X}",
            nt.FileHeader.TimeDateStamp, nt.OptionalHeader.SizeOfImage
        )
    }
}

#[cfg(not(windows))]
fn build_id() -> String {
    linux::build_id().to_string()
}

#[cfg(windows)]
fn exe_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_default()
}

#[cfg(windows)]
fn symbolize_text(text: &str) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use winapi::um::dbghelp::{
        IMAGEHLP_LINEW64, SYMBOL_INFOW, SYMOPT_DEFERRED_LOADS, SYMOPT_LOAD_LINES, SYMOPT_UNDNAME,
        SymCleanup, SymFromAddrW, SymGetLineFromAddrW64, SymInitializeW, SymSetOptions,
    };
    use winapi::um::libloaderapi::GetModuleHandleW;
    use winapi::um::processthreadsapi::GetCurrentProcess;

    #[repr(C)]
    struct SymBuf {
        info: SYMBOL_INFOW,
        name: [u16; 512],
    }

    let search: Vec<u16> = exe_dir()
        .as_os_str()
        .encode_wide()
        .chain(core::iter::once(0))
        .collect();
    let build = build_id();
    let mut out = String::with_capacity(text.len() * 2);
    if !text.contains(&format!("build: {build}")) {
        out.push_str(&format!(
            "WARNING: this kadr.exe is build {build}, which does not match this log. The names below are wrong.\n\n"
        ));
    }

    // dbghelp is used from this one thread only
    // between SymInitializeW and SymCleanup
    // `search` is nul terminated and outlives the calls
    // `buf` is a zeroed repr(C) followed by 512 spare wchars
    // matching MaxNameLen and is passed as a pointer to the whole buffer
    // so dbghelp may write the name past the struct. name is read back from that same buffer
    // capped at 512 and `FileName` points into dbghelp's own nul terminated storage
    unsafe {
        let process = GetCurrentProcess();
        SymSetOptions(SYMOPT_UNDNAME | SYMOPT_DEFERRED_LOADS | SYMOPT_LOAD_LINES);
        if SymInitializeW(process, search.as_ptr(), 1) == 0 {
            return None;
        }
        let base = GetModuleHandleW(core::ptr::null()) as u64;
        for line in text.lines() {
            out.push_str(line);
            if let Some(pos) = line.find("kadr.exe+0x") {
                let hex: String = line[pos + 11..]
                    .chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();

                if let Ok(off) = u64::from_str_radix(&hex, 16) {
                    let is_return = line.trim_start().starts_with('#');
                    let addr = base + off - u64::from(is_return);
                    let mut buf: SymBuf = core::mem::zeroed();
                    buf.info.SizeOfStruct = core::mem::size_of::<SYMBOL_INFOW>() as u32;
                    buf.info.MaxNameLen = 512;
                    let mut disp: u64 = 0;
                    if SymFromAddrW(
                        process,
                        addr,
                        &mut disp,
                        (&raw mut buf).cast::<SYMBOL_INFOW>(),
                    ) != 0
                    {
                        let name_ptr = (&raw const buf)
                            .cast::<u8>()
                            .add(core::mem::offset_of!(SYMBOL_INFOW, Name))
                            .cast::<u16>();
                        let len = (buf.info.NameLen as usize).min(512);
                        out.push_str("  ");
                        out.push_str(&String::from_utf16_lossy(core::slice::from_raw_parts(
                            name_ptr, len,
                        )));
                        let mut li: IMAGEHLP_LINEW64 = core::mem::zeroed();
                        li.SizeOfStruct = core::mem::size_of::<IMAGEHLP_LINEW64>() as u32;
                        let mut ldisp: u32 = 0;
                        if SymGetLineFromAddrW64(process, addr, &mut ldisp, &mut li) != 0
                            && !li.FileName.is_null()
                        {
                            let mut n = 0;
                            while *li.FileName.add(n) != 0 {
                                n += 1;
                            }
                            let file = String::from_utf16_lossy(core::slice::from_raw_parts(
                                li.FileName,
                                n,
                            ));
                            out.push_str(&format!(" ({file}:{})", li.LineNumber));
                        }
                    }
                }
            }
            out.push('\n');
        }
        SymCleanup(process);
    }
    Some(out)
}

/// Whether there are symbols to name kadr's frames with: `kadr.pdb` next to the exe.
#[cfg(windows)]
fn has_symbols() -> bool {
    exe_dir().join("kadr.pdb").exists()
}

#[cfg(windows)]
const NO_NAMES: &str = "Could not initialise dbghelp.";

#[cfg(not(windows))]
use linux::{has_symbols, symbolize_text};

#[cfg(not(windows))]
const NO_NAMES: &str = "Found no function names: this kadr has no symbols (a stripped build), \
     or addr2line (binutils) isn't installed.";

pub fn symbolize(log: &std::path::Path) {
    let Ok(text) = std::fs::read_to_string(log) else {
        show_popup(
            "kadr - symbolize",
            &format!("Could not read {}", log.display()),
        );
        return;
    };
    let Some(out) = symbolize_text(&text) else {
        show_popup("kadr - symbolize", NO_NAMES);
        return;
    };
    let dest = log.with_extension("sym.log");
    let msg = match std::fs::write(&dest, out) {
        Ok(()) => format!("Wrote {}", dest.display()),
        Err(e) => format!("Could not write {}: {e}", dest.display()),
    };
    show_popup("kadr - symbolize", &msg);
}

pub fn symbolize_pending() {
    if !has_symbols() {
        return;
    }
    let exe_time = std::env::current_exe()
        .and_then(std::fs::metadata)
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    let build = format!("build: {}", build_id());
    let Ok(entries) = std::fs::read_dir(crate::config::state_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if !is_report(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let newer = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t >= exe_time);
        if !newer {
            continue;
        }
        let path = entry.path();
        let dest = path.with_extension("sym.log");
        if dest.exists() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !text.contains(&build) {
            continue;
        }
        if let Some(out) = symbolize_text(&text) {
            let _ = std::fs::write(&dest, out);
        }
    }
}

#[cfg(windows)]
fn remember_main_thread() {
    use winapi::um::processthreadsapi::GetCurrentThreadId;
    // GetCurrentThreadId has no preconditions
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
}

pub fn enable_com_test() {
    COM_TEST.store(true, Ordering::Relaxed);
}

#[cfg(windows)]
fn com_apartment() -> (bool, i32, u32, u32) {
    use winapi::um::combaseapi::CoGetApartmentType;
    use winapi::um::objidlbase::{APTTYPE_MAINSTA, APTTYPE_STA};
    let mut kind: u32 = 0;
    let mut qualifier: u32 = 0;
    // both out pointers are valid locals that live for the call
    let hr = unsafe { CoGetApartmentType(&mut kind, &mut qualifier) };
    let alive = hr == 0 && (kind == APTTYPE_STA || kind == APTTYPE_MAINSTA);
    (alive, hr, kind, qualifier)
}

#[cfg(windows)]
pub fn com_check(label: &'static str) {
    use winapi::um::combaseapi::CoUninitialize;
    use winapi::um::processthreadsapi::GetCurrentThreadId;
    let state = COM_STATE.load(Ordering::Relaxed);
    if state == 2 {
        return;
    }
    // GetCurrentThreadId has no preconditions
    if unsafe { GetCurrentThreadId() } != MAIN_THREAD.load(Ordering::Relaxed) {
        return;
    }
    let (mut alive, mut hr, mut kind, mut qualifier) = com_apartment();
    let mut label = label;
    if state == 1
        && alive
        && COM_TEST.load(Ordering::Relaxed)
        && COM_ALIVE_SINCE
            .get()
            .is_some_and(|t| t.elapsed().as_secs() >= 3)
    {
        COM_TEST.store(false, Ordering::Relaxed);
        for _ in 0..32 {
            // CoUninitialize has no memory preconditions
            // this is the deliberate --com-test teardown and extra calls are no-ops
            unsafe { CoUninitialize() };
            (alive, hr, kind, qualifier) = com_apartment();
            if !alive {
                break;
            }
        }
        label = "com-test";
    }
    match (state, alive) {
        (0, true) => {
            COM_STATE.store(1, Ordering::Relaxed);
            let _ = COM_ALIVE_SINCE.set(std::time::Instant::now());
            if let Ok(mut last) = COM_LAST_ALIVE.lock() {
                *last = label;
            }
        }
        (1, true) => {
            if let Ok(mut last) = COM_LAST_ALIVE.lock() {
                *last = label;
            }
        }
        (1, false) => {
            COM_STATE.store(2, Ordering::Relaxed);
            let last = COM_LAST_ALIVE.lock().map(|l| *l).unwrap_or("?");
            write_com_diag(last, label, hr, kind, qualifier);
        }
        _ => {}
    }
}

#[cfg(not(windows))]
pub fn com_check(_label: &'static str) {}

#[cfg(windows)]
fn write_com_diag(last: &str, label: &str, hr: i32, kind: u32, qualifier: u32) {
    let kind = if kind == u32::MAX {
        String::from("none")
    } else {
        kind.to_string()
    };
    let summary = format!(
        "kind          : COM was shut down on the UI thread (kadr kept running)\n\
         alive at      : {last}\n\
         dead at       : {label}\n\
         apartment     : hr=0x{:08X} type={kind} qualifier={qualifier}",
        hr as u32
    );
    let full = compose(&summary, None, &capture_stack());
    write_report(
        "diag",
        "diagnostic report",
        env!("CARGO_PKG_VERSION"),
        "COM was shut down on the UI thread. kadr kept running; this shows what did it.",
        &full,
    );
}

pub fn note(what: impl AsRef<str>) {
    let line = format!("{}  [{}]  {}", stamp_human(), thread_label(), what.as_ref());
    if let Ok(mut notes) = NOTES.lock() {
        if notes.len() >= KEEP_NOTES {
            notes.pop_front();
        }
        notes.push_back(line);
    }
}

fn thread_label() -> String {
    let current = std::thread::current();
    if UI_THREAD.get() == Some(&current.id()) {
        return String::from("ui");
    }
    match current.name() {
        Some(name) => name.to_string(),
        None => format!("{:?}", current.id()),
    }
}

fn activity() -> String {
    match NOTES.try_lock() {
        Ok(notes) if !notes.is_empty() => {
            let mut out = String::from("---- activity (oldest first) ----");
            for line in notes.iter() {
                out.push_str("\n  ");
                out.push_str(line);
            }
            out
        }
        _ => String::new(),
    }
}

fn context() -> String {
    let mut out = String::from("---- context ----");
    if let Some(started) = STARTED.get() {
        let secs = started.elapsed().as_secs();
        out.push_str(&format!(
            "\nuptime        : {}h {:02}m {:02}s",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        ));
    }
    out.push_str(&system_info());
    out
}

#[cfg(windows)]
fn remember_os_version() {
    use winapi::um::winnt::OSVERSIONINFOW;
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> i32;
    }
    // `info` is zeroed plain data with its size set as the api requires
    // and is only read after the call reports success
    unsafe {
        let mut info: OSVERSIONINFOW = core::mem::zeroed();
        info.dwOSVersionInfoSize = core::mem::size_of::<OSVERSIONINFOW>() as u32;
        if RtlGetVersion(&mut info) == 0 {
            let _ = OS_VERSION.set(format!(
                "{}.{} build {}",
                info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
            ));
        }
    }
}

#[cfg(windows)]
fn system_info() -> String {
    use winapi::um::processthreadsapi::GetCurrentProcess;
    use winapi::um::psapi::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use winapi::um::sysinfoapi::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    const MB: u64 = 1024 * 1024;
    let mut out = String::new();
    if let Some(version) = OS_VERSION.get() {
        out.push_str(&format!("\nwindows       : {version}"));
    }
    // both structs are zeroed plain data with their sizes set
    // and are only read after the matching call reports success
    unsafe {
        let mut process: PROCESS_MEMORY_COUNTERS = core::mem::zeroed();
        let size = core::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut process, size) != 0 {
            out.push_str(&format!(
                "\nkadr memory   : {} MB (peak {} MB)",
                process.WorkingSetSize as u64 / MB,
                process.PeakWorkingSetSize as u64 / MB
            ));
        }
        let mut system: MEMORYSTATUSEX = core::mem::zeroed();
        system.dwLength = core::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut system) != 0 {
            out.push_str(&format!(
                "\nsystem memory : {} MB free of {} MB",
                system.ullAvailPhys / MB,
                system.ullTotalPhys / MB
            ));
        }
    }
    out
}

#[cfg(not(windows))]
fn system_info() -> String {
    String::new()
}

fn compose(summary: &str, crumb: Option<&str>, trace: &str) -> String {
    let mut head = summary.trim_end().to_string();
    if let Some(what) = crumb {
        head.push_str(&format!(
            "\nlast activity : {}",
            what.replace('\n', "  —  ")
        ));
    }
    [
        head,
        context(),
        trace.to_string(),
        activity(),
        dll_history(),
        loaded_modules(),
    ]
    .iter()
    .map(|section| section.trim_end())
    .filter(|section| !section.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

fn is_report(name: &str) -> bool {
    (name.starts_with("crash-") || name.starts_with("diag-"))
        && name.ends_with(".log")
        && !name.ends_with(".sym.log")
}

fn prune_reports() {
    let Ok(entries) = std::fs::read_dir(crate::config::state_dir()) else {
        return;
    };
    let mut reports: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| is_report(&e.file_name().to_string_lossy()))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    reports.sort_by_key(|report| std::cmp::Reverse(report.0));
    for (_, path) in reports.into_iter().skip(KEEP_REPORTS) {
        let _ = std::fs::remove_file(path.with_extension("sym.log"));
        let _ = std::fs::remove_file(path);
    }
}

pub fn take_pending_report() -> Option<PathBuf> {
    let dir = crate::config::state_dir();
    let marker = dir.join(PENDING_REPORT);
    let name = std::fs::read_to_string(&marker).ok()?;
    let _ = std::fs::remove_file(&marker);
    let log = dir.join(name.trim());
    [log.with_extension("sym.log"), log]
        .into_iter()
        .find(|p| p.is_file())
}

pub fn enable_ui_test() {
    UI_TEST.store(true, Ordering::Relaxed);
}

pub fn ui_test_tick() -> bool {
    if !UI_TEST.load(Ordering::Relaxed) {
        return false;
    }
    if STARTED.get().is_some_and(|t| t.elapsed().as_secs() >= 5) {
        note("crash test: ui");
        raise_test_exception();
    }
    true
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared reporter
// ─────────────────────────────────────────────────────────────────────────────

/// `headline` — one plain-language line. `short` — reason for the message box.
/// `full` — everything, written to the crash log. Never returns.
fn report(headline: &str, short: &str, summary: &str, trace: &str, exit_code: u32) -> ! {
    if REPORTING.swap(true, Ordering::SeqCst) {
        // A crash is already being reported (e.g. the panic hook fired, then
        // `panic = "abort"` re-entered us as a structured exception). Leave
        // now without a second dialog.
        hard_exit(exit_code);
    }
    let crumb = take_breadcrumbs(Some(here(false)));
    let full = compose(summary, crumb.as_deref(), trace);

    let version = env!("CARGO_PKG_VERSION");
    let saved = write_log(version, headline, &full);

    let mut text = format!("{headline}\n\n{short}");
    match &saved {
        Some(path) => {
            text.push_str(&format!("\n\nFull crash report:\n{}", path.display()));
        }
        None => text.push_str("\n\n(could not write a crash log)"),
    }

    show_popup("kadr — crash report", &text);
    hard_exit(exit_code);
}

fn write_log(version: &str, headline: &str, full: &str) -> Option<std::path::PathBuf> {
    write_report("crash", "crash report", version, headline, full)
}

fn write_report(
    prefix: &str,
    title: &str,
    version: &str,
    headline: &str,
    full: &str,
) -> Option<std::path::PathBuf> {
    write_report_at(
        prefix,
        title,
        version,
        &build_id(),
        now_parts(),
        headline,
        full,
    )
}

/// [`write_report`] for a crash that happened earlier, in a kadr that may have
/// been a different build (the Linux reporter, see `linux`).
fn write_report_at(
    prefix: &str,
    title: &str,
    version: &str,
    build: &str,
    when: TimeParts,
    headline: &str,
    full: &str,
) -> Option<std::path::PathBuf> {
    let dir = crate::config::state_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("{prefix}-{}.log", stamp_compact_of(when)));

    let when = stamp_human_of(when);
    let rule = "-".repeat(64);
    let contents = format!(
        "kadr {version} — {title}\n\
         build: {build}\n\
         when : {when}\n\
         {headline}\n\
         {rule}\n\n\
         {full}\n"
    );

    std::fs::write(&path, contents).ok()?;
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let _ = std::fs::write(dir.join(PENDING_REPORT), name);
    }
    Some(path)
}

fn show_popup(title: &str, text: &str) {
    #[cfg(windows)]
    unsafe {
        use std::os::windows::ffi::OsStrExt;
        use winapi::um::winuser::{
            MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_TOPMOST, MessageBoxW,
        };

        let text: Vec<u16> = std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(core::iter::once(0))
            .collect();
        let title: Vec<u16> = std::ffi::OsStr::new(title)
            .encode_wide()
            .chain(core::iter::once(0))
            .collect();

        MessageBoxW(
            core::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SYSTEMMODAL | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }

    #[cfg(not(windows))]
    linux::show_popup(title, text);
}

fn hard_exit(code: u32) -> ! {
    #[cfg(windows)]
    unsafe {
        use winapi::um::processthreadsapi::{GetCurrentProcess, TerminateProcess};
        TerminateProcess(GetCurrentProcess(), code);
    }
    std::process::exit(code as i32);
}

// ── timestamps (no chrono dependency) ────────────────────────────────────────

/// Local `(year, month, day, hour, minute, second)`.
type TimeParts = (u16, u16, u16, u16, u16, u16);

#[cfg(windows)]
fn now_parts() -> TimeParts {
    unsafe {
        use winapi::um::minwinbase::SYSTEMTIME;
        use winapi::um::sysinfoapi::GetLocalTime;
        let mut st: SYSTEMTIME = core::mem::zeroed();
        GetLocalTime(&mut st);
        (
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond,
        )
    }
}

#[cfg(not(windows))]
use linux::now_parts;

fn stamp_compact_of((y, mo, d, h, mi, s): TimeParts) -> String {
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

fn stamp_human_of((y, mo, d, h, mi, s): TimeParts) -> String {
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

fn stamp_human() -> String {
    stamp_human_of(now_parts())
}
