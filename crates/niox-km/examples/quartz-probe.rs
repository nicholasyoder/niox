//! macOS desktop spike: posts through Quartz everything NKMS's macOS client
//! posts, fed as evdev events the way the host sends them, and checks the
//! permissions, displays, and network behaviour a macOS client depends on.
//!
//! ```text
//! quartz-probe perm [--request] [--watch SECS]
//! quartz-probe displays [--watch SECS] [--runloop] [--app]
//! quartz-probe tapwatch --secs 20           # print delivered scroll events
//! quartz-probe type "Hello, world"          # into the focused window
//! quartz-probe chord LEFTALT+TAB            # Alt = Command, as in NKMS
//! quartz-probe repeat A --secs 2            # value 1, value 2 x N, value 0
//! quartz-probe click left --count 2
//! quartz-probe drag --dx 300 --dy 0
//! quartz-probe scroll --v -3
//! quartz-probe move --dx 100000 --dy 100000 # clamped at the edge
//! quartz-probe udp 192.168.1.10:4780
//! quartz-probe lockwatch --secs 120
//! ```
//!
//! Every command that posts waits `--delay` seconds first, so a window can
//! be focused. Run it from Terminal, whose Accessibility and Local Network
//! standing it inherits. What it verified is in ARCHITECTURE.md ("macOS
//! client"). On other platforms it builds to an empty `main`.

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    mac::main()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, clippy::print_stdout, clippy::print_stderr)]
mod mac {
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::net::UdpSocket;
    use std::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use anyhow::{Context as _, bail};
    use clap::{Parser, Subcommand};
    use objc2_core_foundation::{
        CFBoolean, CFDictionary, CFMachPort, CFRetained, CFRunLoop, CFString, CFType, CGPoint,
        kCFRunLoopDefaultMode,
    };
    use objc2_core_graphics::{
        CGDirectDisplayID, CGDisplayBounds, CGDisplayChangeSummaryFlags,
        CGDisplayRegisterReconfigurationCallback, CGEvent, CGEventField, CGEventFlags, CGEventMask,
        CGEventSource, CGEventSourceStateID, CGEventTapLocation, CGEventTapOptions,
        CGEventTapPlacement, CGEventTapProxy, CGEventType, CGGetActiveDisplayList, CGMainDisplayID,
        CGMouseButton, CGPreflightListenEventAccess, CGPreflightPostEventAccess,
        CGRequestPostEventAccess, CGScrollEventUnit, CGSessionCopyCurrentDictionary,
    };

    #[derive(Debug, Parser)]
    struct Args {
        /// Seconds to wait before posting anything.
        #[arg(long, global = true, default_value_t = 3)]
        delay: u64,
        /// Set kCGKeyboardEventAutorepeat on value-2 key repeats.
        #[arg(long, global = true)]
        autorepeat_field: bool,
        /// Lines scrolled per wheel detent (NKMS uses 5).
        #[arg(long, global = true, default_value_t = 5)]
        lines_per_detent: i32,
        #[command(subcommand)]
        cmd: Cmd,
    }

    #[derive(Debug, Subcommand)]
    enum Cmd {
        /// Report (and optionally request) the posting permission.
        Perm {
            #[arg(long)]
            request: bool,
            /// Keep polling for this many seconds, printing changes.
            #[arg(long, default_value_t = 0)]
            watch: u64,
        },
        /// Print the active displays and watch reconfiguration callbacks.
        Displays {
            #[arg(long, default_value_t = 0)]
            watch: u64,
            /// Run a CFRunLoop while watching instead of plain sleeping.
            #[arg(long)]
            runloop: bool,
            /// Call NSApplicationLoad first (a window-server connection).
            #[arg(long)]
            app: bool,
        },
        /// Print every scroll event the session sees, for comparing with a
        /// real wheel or trackpad.
        Tapwatch {
            #[arg(long, default_value_t = 20)]
            secs: u64,
        },
        /// Type ASCII text (US layout).
        Type { text: String },
        /// Press keys in order and release them in reverse: `LEFTALT+TAB`.
        Chord { keys: String },
        /// Hold a key with host-style autorepeat.
        Repeat {
            key: String,
            #[arg(long, default_value_t = 2.0)]
            secs: f64,
            /// Host autorepeat delay before the first repeat.
            #[arg(long, default_value_t = 250)]
            delay_ms: u64,
            /// Repeats per second.
            #[arg(long, default_value_t = 30)]
            rate: u64,
        },
        /// Click a button (left, right, middle, side, extra).
        Click {
            #[arg(default_value = "left")]
            button: String,
            #[arg(long, default_value_t = 1)]
            count: u32,
            /// Milliseconds between clicks.
            #[arg(long, default_value_t = 120)]
            gap_ms: u64,
        },
        /// Drag with a button held, in small frames.
        Drag {
            #[arg(long, default_value_t = 300)]
            dx: i32,
            #[arg(long, default_value_t = 0)]
            dy: i32,
            #[arg(long, default_value_t = 30)]
            steps: i32,
            #[arg(long, default_value = "left")]
            button: String,
        },
        /// Scroll by wheel detents (evdev sign: v>0 up, h>0 right).
        Scroll {
            #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
            v: i32,
            #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
            h: i32,
        },
        /// Relative motion in one frame; prints the position before and after.
        Move {
            #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
            dx: i32,
            #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
            dy: i32,
        },
        /// Send a datagram and wait for any reply (Local Network check).
        Udp {
            addr: String,
            #[arg(long, default_value_t = 3)]
            wait: u64,
        },
        /// Every few seconds: lock state, permission, and whether a 1px
        /// nudge moves the pointer.
        Lockwatch {
            #[arg(long, default_value_t = 120)]
            secs: u64,
            #[arg(long, default_value_t = 2)]
            every: u64,
        },
    }

    pub fn main() -> anyhow::Result<()> {
        let args = Args::parse();
        let opts = Opts {
            autorepeat_field: args.autorepeat_field,
            lines_per_detent: args.lines_per_detent,
        };
        match args.cmd {
            Cmd::Perm { request, watch } => perm(request, watch),
            Cmd::Displays {
                watch,
                runloop,
                app,
            } => displays(watch, runloop, app),
            Cmd::Tapwatch { secs } => {
                let _tap = scroll_tap()?;
                // SAFETY: kCFRunLoopDefaultMode is a valid static mode.
                CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, secs as f64, false);
                Ok(())
            }
            Cmd::Udp { addr, wait } => udp(&addr, wait),
            cmd => {
                report_perm();
                if !CGPreflightPostEventAccess() {
                    eprintln!("warning: posting isn't permitted; events will be dropped");
                }
                eprintln!("posting in {}s...", args.delay);
                sleep(Duration::from_secs(args.delay));
                let mut q = Quartz::new(opts)?;
                run(&mut q, cmd)
            }
        }
    }

    fn run(q: &mut Quartz, cmd: Cmd) -> anyhow::Result<()> {
        match cmd {
            Cmd::Type { text } => {
                for c in text.chars() {
                    let (code, shift) = char_key(c).with_context(|| format!("can't type {c:?}"))?;
                    if shift {
                        q.key(KEY_LEFTSHIFT, 1);
                    }
                    q.key(code, 1);
                    q.key(code, 0);
                    if shift {
                        q.key(KEY_LEFTSHIFT, 0);
                    }
                    sleep(Duration::from_millis(15));
                }
            }
            Cmd::Chord { keys } => {
                let codes = keys
                    .split('+')
                    .map(|k| key_code(k).with_context(|| format!("unknown key {k}")))
                    .collect::<anyhow::Result<Vec<_>>>()?;
                for &c in &codes {
                    q.key(c, 1);
                    sleep(Duration::from_millis(30));
                }
                for &c in codes.iter().rev() {
                    q.key(c, 0);
                    sleep(Duration::from_millis(30));
                }
            }
            Cmd::Repeat {
                key,
                secs,
                delay_ms,
                rate,
            } => {
                let code = key_code(&key).with_context(|| format!("unknown key {key}"))?;
                let end = Instant::now() + Duration::from_secs_f64(secs);
                q.key(code, 1);
                sleep(Duration::from_millis(delay_ms));
                let mut n = 0;
                while Instant::now() < end {
                    q.key(code, 2);
                    n += 1;
                    sleep(Duration::from_millis(1000 / rate.max(1)));
                }
                q.key(code, 0);
                eprintln!("sent 1 press, {n} repeats, 1 release");
            }
            Cmd::Click {
                button,
                count,
                gap_ms,
            } => {
                let code = button_code(&button)?;
                for i in 0..count {
                    if i > 0 {
                        sleep(Duration::from_millis(gap_ms));
                    }
                    q.key(code, 1);
                    q.syn();
                    sleep(Duration::from_millis(40));
                    q.key(code, 0);
                    q.syn();
                }
            }
            Cmd::Drag {
                dx,
                dy,
                steps,
                button,
            } => {
                let code = button_code(&button)?;
                q.key(code, 1);
                q.syn();
                sleep(Duration::from_millis(80));
                let steps = steps.max(1);
                for i in 0..steps {
                    let sx = dx * (i + 1) / steps - dx * i / steps;
                    let sy = dy * (i + 1) / steps - dy * i / steps;
                    q.rel(REL_X, sx);
                    q.rel(REL_Y, sy);
                    q.syn();
                    sleep(Duration::from_millis(16));
                }
                sleep(Duration::from_millis(80));
                q.key(code, 0);
                q.syn();
            }
            Cmd::Scroll { v, h } => {
                let tap = scroll_tap();
                if let Err(e) = &tap {
                    eprintln!("no scroll tap: {e}");
                }
                q.rel(REL_WHEEL, v);
                q.rel(REL_HWHEEL, h);
                q.syn();
                // SAFETY: kCFRunLoopDefaultMode is a valid static mode.
                CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.5, false);
            }
            Cmd::Move { dx, dy } => {
                eprintln!("before: {:?}", q.position());
                q.rel(REL_X, dx);
                q.rel(REL_Y, dy);
                q.syn();
                sleep(Duration::from_millis(50));
                eprintln!("after:  {:?}", q.position());
                eprintln!("bounds: {:?}", q.bounds());
            }
            Cmd::Lockwatch { secs, every } => lockwatch(q, secs, every),
            Cmd::Perm { .. } | Cmd::Displays { .. } | Cmd::Udp { .. } | Cmd::Tapwatch { .. } => {
                unreachable!()
            }
        }
        Ok(())
    }

    // ---- permissions -------------------------------------------------------

    fn perm_state() -> (bool, bool, bool) {
        // SAFETY: no arguments; just asks TCC about this process.
        let ax = unsafe { objc2_application_services::AXIsProcessTrusted() };
        (
            CGPreflightPostEventAccess(),
            CGPreflightListenEventAccess(),
            ax,
        )
    }

    fn report_perm() {
        let (post, listen, ax) = perm_state();
        eprintln!(
            "CGPreflightPostEventAccess={post} CGPreflightListenEventAccess={listen} AXIsProcessTrusted={ax}"
        );
        if let Ok(exe) = std::env::current_exe() {
            eprintln!("binary: {}", exe.display());
        }
    }

    fn perm(request: bool, watch: u64) -> anyhow::Result<()> {
        report_perm();
        if request {
            let granted = CGRequestPostEventAccess();
            eprintln!("CGRequestPostEventAccess -> {granted}");
            report_perm();
        }
        let start = Instant::now();
        let mut last = perm_state();
        while start.elapsed() < Duration::from_secs(watch) {
            sleep(Duration::from_secs(1));
            let now = perm_state();
            if now != last {
                eprintln!(
                    "[{:>4}s] changed: post={} listen={} ax={}",
                    start.elapsed().as_secs(),
                    now.0,
                    now.1,
                    now.2
                );
                last = now;
            }
        }
        Ok(())
    }

    // ---- displays ----------------------------------------------------------

    static DISPLAY_DIRTY: AtomicBool = AtomicBool::new(true);
    static RECONFIG_CALLS: AtomicU32 = AtomicU32::new(0);

    unsafe extern "C-unwind" fn reconfig_cb(
        _display: CGDirectDisplayID,
        _flags: CGDisplayChangeSummaryFlags,
        _info: *mut c_void,
    ) {
        RECONFIG_CALLS.fetch_add(1, Ordering::Relaxed);
        DISPLAY_DIRTY.store(true, Ordering::Relaxed);
    }

    fn register_reconfig() {
        // SAFETY: the callback only touches statics and is never removed;
        // user_info is unused.
        let err = unsafe {
            CGDisplayRegisterReconfigurationCallback(Some(reconfig_cb), std::ptr::null_mut())
        };
        if err.0 != 0 {
            eprintln!("CGDisplayRegisterReconfigurationCallback failed: {}", err.0);
        }
    }

    /// (min_x, min_y, max_x, max_y) over the active displays, inclusive.
    fn display_union() -> (f64, f64, f64, f64) {
        let mut ids = [0 as CGDirectDisplayID; 32];
        let mut count = 0u32;
        // SAFETY: both pointers are valid for the sizes given.
        let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        let ids: &[CGDirectDisplayID] = if err.0 != 0 || count == 0 {
            &[CGMainDisplayID()]
        } else {
            &ids[..count as usize]
        };
        let mut u = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for &id in ids {
            let b = CGDisplayBounds(id);
            u.0 = u.0.min(b.origin.x);
            u.1 = u.1.min(b.origin.y);
            u.2 = u.2.max(b.origin.x + b.size.width - 1.0);
            u.3 = u.3.max(b.origin.y + b.size.height - 1.0);
        }
        u
    }

    fn print_displays() {
        let mut ids = [0 as CGDirectDisplayID; 32];
        let mut count = 0u32;
        // SAFETY: as in display_union.
        unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        for &id in &ids[..count as usize] {
            let b = CGDisplayBounds(id);
            eprintln!(
                "display {id}: origin ({}, {}) size {}x{}{}",
                b.origin.x,
                b.origin.y,
                b.size.width,
                b.size.height,
                if id == CGMainDisplayID() {
                    " (main)"
                } else {
                    ""
                }
            );
        }
        eprintln!("union: {:?}", display_union());
    }

    /// NSApplication's class needs more AppKit features than this needs.
    #[allow(deprecated)]
    fn app_load() -> bool {
        objc2_app_kit::NSApplicationLoad()
    }

    fn displays(watch: u64, runloop: bool, app: bool) -> anyhow::Result<()> {
        let t = Instant::now();
        for _ in 0..1000 {
            std::hint::black_box(display_union());
        }
        eprintln!("display_union: {:?} per call", t.elapsed() / 1000);
        if app {
            eprintln!("NSApplicationLoad -> {}", app_load());
        }
        print_displays();
        if watch == 0 {
            return Ok(());
        }
        register_reconfig();
        eprintln!(
            "watching {watch}s ({}); change the display arrangement now",
            if runloop { "CFRunLoop" } else { "plain sleep" }
        );
        let start = Instant::now();
        let mut seen = 0;
        while start.elapsed() < Duration::from_secs(watch) {
            if runloop {
                // SAFETY: kCFRunLoopDefaultMode is a valid static mode.
                CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.5, false);
            } else {
                sleep(Duration::from_millis(500));
            }
            let n = RECONFIG_CALLS.load(Ordering::Relaxed);
            if n != seen {
                seen = n;
                eprintln!("[{:>4}s] {n} callback(s) so far", start.elapsed().as_secs());
                print_displays();
            }
        }
        eprintln!("total callbacks: {seen}");
        Ok(())
    }

    // ---- scroll tap ------------------------------------------------------

    unsafe extern "C-unwind" fn scroll_cb(
        _proxy: CGEventTapProxy,
        ty: CGEventType,
        event: NonNull<CGEvent>,
        _info: *mut c_void,
    ) -> *mut CGEvent {
        // SAFETY: the tap hands us a valid event for the callback's duration.
        let e = Some(unsafe { event.as_ref() });
        if ty == CGEventType::ScrollWheel {
            let f = |field| CGEvent::integer_value_field(e, field);
            eprintln!(
                "tap: scroll pid={} delta(v,h)=({},{}) point=({},{}) continuous={} phase={} momentum={}",
                f(CGEventField::EventSourceUnixProcessID),
                f(CGEventField::ScrollWheelEventDeltaAxis1),
                f(CGEventField::ScrollWheelEventDeltaAxis2),
                f(CGEventField::ScrollWheelEventPointDeltaAxis1),
                f(CGEventField::ScrollWheelEventPointDeltaAxis2),
                f(CGEventField::ScrollWheelEventIsContinuous),
                f(CGEventField::ScrollWheelEventScrollPhase),
                f(CGEventField::ScrollWheelEventMomentumPhase),
            );
        } else {
            eprintln!("tap: event type {}", ty.0);
        }
        event.as_ptr()
    }

    /// A listen-only session tap for scroll events on this thread's run loop.
    fn scroll_tap() -> anyhow::Result<CFRetained<CFMachPort>> {
        let mask: CGEventMask = 1 << CGEventType::ScrollWheel.0;
        // SAFETY: scroll_cb only reads the event; user_info is unused.
        let port = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::ListenOnly,
                mask,
                Some(scroll_cb),
                std::ptr::null_mut(),
            )
        }
        .context("CGEventTapCreate failed (Input Monitoring?)")?;
        let src = CFMachPort::new_run_loop_source(None, Some(&port), 0)
            .context("CFMachPortCreateRunLoopSource failed")?;
        let rl = CFRunLoop::current().context("no run loop")?;
        // SAFETY: kCFRunLoopDefaultMode is a valid static mode.
        rl.add_source(Some(&src), unsafe { kCFRunLoopDefaultMode });
        Ok(port)
    }

    // ---- network -----------------------------------------------------------

    /// Unconnected first (as niox-transport's socket is), then connected, so
    /// a closed port's ICMP unreachable shows up as ECONNREFUSED: proof the
    /// datagram reached the host. Local Network denial shows as EHOSTUNREACH.
    fn udp(addr: &str, wait: u64) -> anyhow::Result<()> {
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        sock.set_read_timeout(Some(Duration::from_secs(wait)))?;
        let mut buf = [0u8; 2048];
        match sock.send_to(b"niox quartz-probe", addr) {
            Ok(n) => eprintln!(
                "unconnected: sent {n} bytes to {addr} from {}",
                sock.local_addr()?
            ),
            Err(e) => eprintln!("unconnected: send_to {addr}: {e}"),
        }
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => eprintln!("unconnected: reply {n} bytes from {from}"),
            Err(e) => eprintln!("unconnected: no reply within {wait}s: {e}"),
        }
        let sock = UdpSocket::bind("0.0.0.0:0")?;
        sock.set_read_timeout(Some(Duration::from_secs(wait)))?;
        sock.connect(addr)?;
        match sock.send(b"niox quartz-probe") {
            Ok(n) => eprintln!("connected: sent {n} bytes"),
            Err(e) => eprintln!("connected: send: {e}"),
        }
        match sock.recv(&mut buf) {
            Ok(n) => eprintln!("connected: reply {n} bytes"),
            Err(e) => eprintln!("connected: {e}"),
        }
        Ok(())
    }

    // ---- lock / sleep ------------------------------------------------------

    fn screen_locked() -> Option<bool> {
        let dict = CGSessionCopyCurrentDictionary()?;
        // SAFETY: the session dictionary has CFString keys.
        let dict: CFRetained<CFDictionary<CFString, CFType>> =
            unsafe { CFRetained::cast_unchecked(dict) };
        let v = dict.get(&CFString::from_static_str("CGSSessionScreenIsLocked"));
        Some(
            v.and_then(|v| v.downcast_ref::<CFBoolean>().map(|b| b.as_bool()))
                .unwrap_or(false),
        )
    }

    fn lockwatch(q: &mut Quartz, secs: u64, every: u64) {
        let start = Instant::now();
        let mut flip = 1;
        while start.elapsed() < Duration::from_secs(secs) {
            let before = q.position();
            q.rel(REL_X, flip);
            q.syn();
            sleep(Duration::from_millis(50));
            let after = q.position();
            flip = -flip;
            let (post, _, ax) = perm_state();
            eprintln!(
                "[{:>4}s] locked={:?} post={post} ax={ax} nudge {} ({:.0},{:.0} -> {:.0},{:.0})",
                start.elapsed().as_secs(),
                screen_locked(),
                if before.x != after.x {
                    "moved"
                } else {
                    "DIDN'T move"
                },
                before.x,
                before.y,
                after.x,
                after.y
            );
            sleep(Duration::from_secs(every));
        }
    }

    // ---- playback: NKMS's MacOSVirtualInput, fed evdev events --------------

    const KEY_LEFTSHIFT: u16 = 42;
    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_EXTRA: u16 = 0x114;
    const REL_X: u16 = 0;
    const REL_Y: u16 = 1;
    const REL_HWHEEL: u16 = 6;
    const REL_WHEEL: u16 = 8;

    #[derive(Debug, Clone, Copy)]
    struct Opts {
        autorepeat_field: bool,
        lines_per_detent: i32,
    }

    struct Quartz {
        opts: Opts,
        source: CFRetained<CGEventSource>,
        flags: CGEventFlags,
        buttons: HashSet<u16>,
        dbl_interval: Duration,
        last_press: HashMap<u16, (Instant, i64)>,
        release_count: HashMap<u16, i64>,
        dx: f64,
        dy: f64,
        wheel: i32,
        hwheel: i32,
        bounds: (f64, f64, f64, f64),
    }

    impl Quartz {
        fn new(opts: Opts) -> anyhow::Result<Self> {
            let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
                .context("CGEventSourceCreate failed")?;
            let dbl = objc2_app_kit::NSEvent::doubleClickInterval();
            eprintln!("NSEvent.doubleClickInterval = {dbl}s");
            register_reconfig();
            Ok(Self {
                opts,
                source,
                flags: CGEventFlags::empty(),
                buttons: HashSet::new(),
                dbl_interval: Duration::from_secs_f64(dbl),
                last_press: HashMap::new(),
                release_count: HashMap::new(),
                dx: 0.0,
                dy: 0.0,
                wheel: 0,
                hwheel: 0,
                bounds: display_union(),
            })
        }

        fn post(event: Option<CFRetained<CGEvent>>) {
            CGEvent::post(CGEventTapLocation::HIDEventTap, event.as_deref());
        }

        fn position(&self) -> CGPoint {
            let e = CGEvent::new(Some(&self.source));
            CGEvent::location(e.as_deref())
        }

        fn bounds(&mut self) -> (f64, f64, f64, f64) {
            if DISPLAY_DIRTY.swap(false, Ordering::Relaxed) {
                self.bounds = display_union();
            }
            self.bounds
        }

        fn key(&mut self, code: u16, value: i32) {
            if (BTN_LEFT..=BTN_EXTRA).contains(&code) {
                if value == 2 {
                    return;
                }
                self.flush();
                self.button(code, value != 0);
                return;
            }
            if let Some((vk, flag)) = modifier(code) {
                if value != 0 {
                    if self.flags.contains(flag) {
                        return; // modifier repeats are dropped
                    }
                    self.flags |= flag;
                } else {
                    self.flags.remove(flag);
                }
                let e = CGEvent::new_keyboard_event(Some(&self.source), vk, false);
                CGEvent::set_type(e.as_deref(), CGEventType::FlagsChanged);
                CGEvent::set_flags(e.as_deref(), self.flags);
                Self::post(e);
                return;
            }
            let Some(vk) = kvk(code) else {
                eprintln!("no kVK for evdev {code}; dropped");
                return;
            };
            let e = CGEvent::new_keyboard_event(Some(&self.source), vk, value != 0);
            CGEvent::set_flags(e.as_deref(), self.flags);
            if value == 2 && self.opts.autorepeat_field {
                CGEvent::set_integer_value_field(
                    e.as_deref(),
                    CGEventField::KeyboardEventAutorepeat,
                    1,
                );
            }
            Self::post(e);
        }

        fn rel(&mut self, code: u16, value: i32) {
            match code {
                REL_X => self.dx += f64::from(value),
                REL_Y => self.dy += f64::from(value),
                REL_WHEEL => self.wheel += value,
                REL_HWHEEL => self.hwheel += value,
                _ => {}
            }
        }

        fn syn(&mut self) {
            self.flush();
        }

        fn flush(&mut self) {
            if self.dx != 0.0 || self.dy != 0.0 {
                let (dx, dy) = (self.dx, self.dy);
                self.dx = 0.0;
                self.dy = 0.0;
                self.motion(dx, dy);
            }
            if self.wheel != 0 || self.hwheel != 0 {
                let n = self.opts.lines_per_detent;
                // evdev REL_HWHEEL > 0 is rightward; Quartz's wheel2 > 0 is
                // leftward (NKMS passes it through and scrolls backwards).
                let e = CGEvent::new_scroll_wheel_event2(
                    Some(&self.source),
                    CGScrollEventUnit::Line,
                    2,
                    self.wheel * n,
                    -self.hwheel * n,
                    0,
                );
                Self::post(e);
                self.wheel = 0;
                self.hwheel = 0;
            }
        }

        fn motion(&mut self, dx: f64, dy: f64) {
            let (x0, y0, x1, y1) = self.bounds();
            let p = self.position();
            let to = CGPoint::new((p.x + dx).clamp(x0, x1), (p.y + dy).clamp(y0, y1));
            let (ty, btn) = if self.buttons.contains(&BTN_LEFT) {
                (CGEventType::LeftMouseDragged, CGMouseButton::Left)
            } else if self.buttons.contains(&BTN_RIGHT) {
                (CGEventType::RightMouseDragged, CGMouseButton::Right)
            } else if let Some(&b) = self.buttons.iter().next() {
                (
                    CGEventType::OtherMouseDragged,
                    CGMouseButton((b - BTN_LEFT).into()),
                )
            } else {
                (CGEventType::MouseMoved, CGMouseButton::Left)
            };
            Self::post(CGEvent::new_mouse_event(Some(&self.source), ty, to, btn));
        }

        fn button(&mut self, code: u16, pressed: bool) {
            let pos = self.position();
            let (ty, btn) = match (code, pressed) {
                (BTN_LEFT, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
                (BTN_LEFT, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                (BTN_RIGHT, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
                (BTN_RIGHT, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
                (_, true) => (
                    CGEventType::OtherMouseDown,
                    CGMouseButton((code - BTN_LEFT).into()),
                ),
                (_, false) => (
                    CGEventType::OtherMouseUp,
                    CGMouseButton((code - BTN_LEFT).into()),
                ),
            };
            let count = if pressed {
                self.buttons.insert(code);
                let now = Instant::now();
                let count = match self.last_press.get(&code) {
                    Some(&(t, c)) if now - t <= self.dbl_interval => c + 1,
                    _ => 1,
                };
                self.last_press.insert(code, (now, count));
                self.release_count.insert(code, count);
                count
            } else {
                self.buttons.remove(&code);
                self.release_count.get(&code).copied().unwrap_or(1)
            };
            let e = CGEvent::new_mouse_event(Some(&self.source), ty, pos, btn);
            CGEvent::set_integer_value_field(
                e.as_deref(),
                CGEventField::MouseEventClickState,
                count,
            );
            Self::post(e);
        }
    }

    fn button_code(name: &str) -> anyhow::Result<u16> {
        Ok(match name {
            "left" => 0x110,
            "right" => 0x111,
            "middle" => 0x112,
            "side" => 0x113,
            "extra" => 0x114,
            _ => bail!("unknown button {name}"),
        })
    }

    /// evdev modifier → (kVK, flag), with NKMS's Alt→Command, Meta→Option.
    fn modifier(code: u16) -> Option<(u16, CGEventFlags)> {
        Some(match code {
            29 => (59, CGEventFlags::MaskControl),
            97 => (62, CGEventFlags::MaskControl),
            42 => (56, CGEventFlags::MaskShift),
            54 => (60, CGEventFlags::MaskShift),
            56 => (55, CGEventFlags::MaskCommand),
            100 => (54, CGEventFlags::MaskCommand),
            125 => (58, CGEventFlags::MaskAlternate),
            126 => (61, CGEventFlags::MaskAlternate),
            _ => return None,
        })
    }

    /// NKMS's evdev → kVK table (non-modifiers).
    fn kvk(code: u16) -> Option<u16> {
        Some(match code {
            1 => 53,
            2 => 18,
            3 => 19,
            4 => 20,
            5 => 21,
            6 => 23,
            7 => 22,
            8 => 26,
            9 => 28,
            10 => 25,
            11 => 29,
            12 => 27,
            13 => 24,
            14 => 51,
            15 => 48,
            16 => 12,
            17 => 13,
            18 => 14,
            19 => 15,
            20 => 17,
            21 => 16,
            22 => 32,
            23 => 34,
            24 => 31,
            25 => 35,
            26 => 33,
            27 => 30,
            28 => 36,
            30 => 0,
            31 => 1,
            32 => 2,
            33 => 3,
            34 => 5,
            35 => 4,
            36 => 38,
            37 => 40,
            38 => 37,
            39 => 41,
            40 => 39,
            41 => 50,
            43 => 42,
            44 => 6,
            45 => 7,
            46 => 8,
            47 => 9,
            48 => 11,
            49 => 45,
            50 => 46,
            51 => 43,
            52 => 47,
            53 => 44,
            55 => 67,
            57 => 49,
            58 => 57,
            59 => 122,
            60 => 120,
            61 => 99,
            62 => 118,
            63 => 96,
            64 => 97,
            65 => 98,
            66 => 100,
            67 => 101,
            68 => 109,
            69 => 71,
            70 => 107,
            71 => 89,
            72 => 91,
            73 => 92,
            74 => 78,
            75 => 86,
            76 => 87,
            77 => 88,
            78 => 69,
            79 => 83,
            80 => 84,
            81 => 85,
            82 => 82,
            83 => 65,
            87 => 103,
            88 => 111,
            96 => 76,
            98 => 75,
            102 => 115,
            103 => 126,
            104 => 116,
            105 => 123,
            106 => 124,
            107 => 119,
            108 => 125,
            109 => 121,
            110 => 114,
            111 => 117,
            _ => return None,
        })
    }

    /// evdev KEY_* name (without the prefix) → code, for the keys tests use.
    fn key_code(name: &str) -> Option<u16> {
        let name = name.to_ascii_uppercase();
        let name = name.strip_prefix("KEY_").unwrap_or(&name);
        if name.len() == 1 {
            let c = name.chars().next()?.to_ascii_lowercase();
            return char_key(c).map(|(code, _)| code);
        }
        Some(match name {
            "ESC" => 1,
            "BACKSPACE" => 14,
            "TAB" => 15,
            "ENTER" => 28,
            "LEFTCTRL" => 29,
            "LEFTSHIFT" => 42,
            "RIGHTSHIFT" => 54,
            "LEFTALT" => 56,
            "SPACE" => 57,
            "CAPSLOCK" => 58,
            "F1" => 59,
            "F12" => 88,
            "RIGHTCTRL" => 97,
            "RIGHTALT" => 100,
            "HOME" => 102,
            "UP" => 103,
            "PAGEUP" => 104,
            "LEFT" => 105,
            "RIGHT" => 106,
            "END" => 107,
            "DOWN" => 108,
            "PAGEDOWN" => 109,
            "DELETE" => 111,
            "MUTE" => 113,
            "LEFTMETA" => 125,
            "RIGHTMETA" => 126,
            _ => return None,
        })
    }

    /// ASCII char → (evdev code, shift) on a US layout.
    fn char_key(c: char) -> Option<(u16, bool)> {
        const ROW: &[(&str, &str, u16)] = &[
            ("1234567890-=", "!@#$%^&*()_+", 2),
            ("qwertyuiop[]", "QWERTYUIOP{}", 16),
            ("asdfghjkl;'`", "ASDFGHJKL:\"~", 30),
        ];
        for &(plain, shifted, base) in ROW {
            if let Some(i) = plain.find(c) {
                return Some((base + i as u16, false));
            }
            if let Some(i) = shifted.find(c) {
                return Some((base + i as u16, true));
            }
        }
        // 43 is backslash; z-row starts at 44.
        if let Some(i) = "\\zxcvbnm,./".find(c) {
            return Some((43 + i as u16, false));
        }
        if let Some(i) = "|ZXCVBNM<>?".find(c) {
            return Some((43 + i as u16, true));
        }
        match c {
            ' ' => Some((57, false)),
            '\n' => Some((28, false)),
            '\t' => Some((15, false)),
            _ => None,
        }
    }
}
