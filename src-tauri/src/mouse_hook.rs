use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_MOUSEWHEEL, WM_SYSKEYDOWN,
};

#[derive(Debug, Clone, Copy)]
enum HookEvent {
    Escape,
    Snip,
    LiveScroll,
    Snapshot,
}

static mut MOUSE_HOOK: Option<HHOOK> = None;
static mut KEYBOARD_HOOK: Option<HHOOK> = None;

static IS_SCROLL_MODE_ACTIVE: AtomicBool = AtomicBool::new(false);
static IS_OVERLAY_VISIBLE: AtomicBool = AtomicBool::new(false);

static mut SCROLL_CALLBACK: Option<Box<dyn Fn() + Send + Sync>> = None;
static mut KEY_EVENT_TX: Option<Sender<HookEvent>> = None;

static LAST_SNIP_TRIGGER: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_LIVE_SCROLL_TRIGGER: Mutex<Option<Instant>> = Mutex::new(None);
static LAST_SNAPSHOT_TRIGGER: Mutex<Option<Instant>> = Mutex::new(None);

fn should_fire_debounced(slot: &Mutex<Option<Instant>>, window_ms: u64) -> bool {
    let now = Instant::now();
    let mut last = slot.lock().unwrap();
    let ok = match *last {
        Some(prev) => now.duration_since(prev) > Duration::from_millis(window_ms),
        None => true,
    };
    if ok {
        *last = Some(now);
    }
    ok
}

fn dispatch_key_event(event: HookEvent) {
    unsafe {
        if let Some(ref tx) = KEY_EVENT_TX {
            let _ = tx.send(event);
        }
    }
}

unsafe extern "system" fn mouse_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code >= 0 && w_param.0 as u32 == WM_MOUSEWHEEL {
        if IS_SCROLL_MODE_ACTIVE.load(Ordering::Relaxed) {
            unsafe {
                if let Some(ref cb) = SCROLL_CALLBACK {
                    cb();
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, n_code, w_param, l_param) }
}

unsafe extern "system" fn keyboard_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    let msg = w_param.0 as u32;
    if n_code >= 0 && (msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN) {
        let kbd = unsafe { *(l_param.0 as *const KBDLLHOOKSTRUCT) };
        let ctrl = unsafe { GetAsyncKeyState(0x11) < 0 }; // VK_CONTROL
        let alt = unsafe { GetAsyncKeyState(0x12) < 0 }; // VK_MENU (Alt)
        let shift = unsafe { GetAsyncKeyState(0x10) < 0 }; // VK_SHIFT

        match kbd.vkCode {
            0x1B => {
                // VK_ESCAPE
                if IS_OVERLAY_VISIBLE.load(Ordering::Relaxed) {
                    dispatch_key_event(HookEvent::Escape);
                    // Consume the Escape event so it closes our overlay without side-effects on underlying window
                    return LRESULT(1);
                }
            }
            0x53 => {
                // 'S': Ctrl+Alt+S or Alt+Shift+S
                if (ctrl && alt) || (alt && shift) {
                    if should_fire_debounced(&LAST_SNIP_TRIGGER, 400) {
                        dispatch_key_event(HookEvent::Snip);
                    }
                    return LRESULT(1);
                }
            }
            0x57 => {
                // 'W': Ctrl+Alt+W (Live Scroll Follow Mode)
                if ctrl && alt && !shift {
                    if should_fire_debounced(&LAST_LIVE_SCROLL_TRIGGER, 400) {
                        dispatch_key_event(HookEvent::LiveScroll);
                    }
                    return LRESULT(1);
                }
            }
            0x54 => {
                // 'T': Ctrl+Alt+T (Snapshot Translate)
                if ctrl && alt && !shift {
                    if should_fire_debounced(&LAST_SNAPSHOT_TRIGGER, 400) {
                        dispatch_key_event(HookEvent::Snapshot);
                    }
                    return LRESULT(1);
                }
            }
            _ => {}
        }
    }
    unsafe { CallNextHookEx(None, n_code, w_param, l_param) }
}

pub struct GlobalInputMonitor {
    _is_running: Arc<AtomicBool>,
}

impl GlobalInputMonitor {
    pub fn new<FStart, FEnd, FEsc, FSnip, FLiveScroll, FSnapshot>(
        on_scroll_start: FStart,
        on_scroll_debounced: FEnd,
        on_escape_pressed: FEsc,
        on_snip_pressed: FSnip,
        on_live_scroll_pressed: FLiveScroll,
        on_snapshot_pressed: FSnapshot,
    ) -> Self
    where
        FStart: Fn() + Send + Sync + 'static,
        FEnd: Fn() + Send + Sync + 'static,
        FEsc: Fn() + Send + Sync + 'static,
        FSnip: Fn() + Send + Sync + 'static,
        FLiveScroll: Fn() + Send + Sync + 'static,
        FSnapshot: Fn() + Send + Sync + 'static,
    {
        let is_running = Arc::new(AtomicBool::new(true));
        let is_running_scroll = is_running.clone();
        let is_running_keys = is_running.clone();

        let (scroll_tx, scroll_rx) = std::sync::mpsc::channel::<()>();
        let (key_tx, key_rx) = std::sync::mpsc::channel::<HookEvent>();

        unsafe {
            SCROLL_CALLBACK = Some(Box::new(move || {
                let _ = scroll_tx.send(());
            }));
            KEY_EVENT_TX = Some(key_tx);
        }

        // Spawn scroll debouncing worker thread
        std::thread::spawn(move || {
            let debounce_time = Duration::from_millis(280);
            while is_running_scroll.load(Ordering::Relaxed) {
                if let Ok(()) = scroll_rx.recv() {
                    on_scroll_start();
                    while let Ok(()) = scroll_rx.recv_timeout(debounce_time) {}
                    on_scroll_debounced();
                }
            }
        });

        // Spawn non-blocking keyboard event worker thread so WH_KEYBOARD_LL never stalls
        std::thread::spawn(move || {
            while is_running_keys.load(Ordering::Relaxed) {
                match key_rx.recv() {
                    Ok(HookEvent::Escape) => on_escape_pressed(),
                    Ok(HookEvent::Snip) => on_snip_pressed(),
                    Ok(HookEvent::LiveScroll) => on_live_scroll_pressed(),
                    Ok(HookEvent::Snapshot) => on_snapshot_pressed(),
                    Err(_) => break,
                }
            }
        });

        // Spawn Windows Hooks thread (handles both mouse wheel and keyboard hotkeys)
        std::thread::spawn(move || unsafe {
            let m_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
            if let Ok(h) = m_hook {
                MOUSE_HOOK = Some(h);
            } else if let Err(e) = m_hook {
                eprintln!("[mouse_hook] Failed to install WH_MOUSE_LL: {:?}", e);
            }

            let k_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0);
            if let Ok(h) = k_hook {
                KEYBOARD_HOOK = Some(h);
            } else if let Err(e) = k_hook {
                eprintln!("[mouse_hook] Failed to install WH_KEYBOARD_LL: {:?}", e);
            }

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).into() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            if let Some(h) = MOUSE_HOOK {
                let _ = UnhookWindowsHookEx(h);
            }
            if let Some(h) = KEYBOARD_HOOK {
                let _ = UnhookWindowsHookEx(h);
            }
        });

        Self {
            _is_running: is_running,
        }
    }

    pub fn set_scroll_active(&self, active: bool) {
        IS_SCROLL_MODE_ACTIVE.store(active, Ordering::SeqCst);
    }

    pub fn set_overlay_visible(&self, visible: bool) {
        IS_OVERLAY_VISIBLE.store(visible, Ordering::SeqCst);
    }

    pub fn is_scroll_active(&self) -> bool {
        IS_SCROLL_MODE_ACTIVE.load(Ordering::SeqCst)
    }

    pub fn is_overlay_visible(&self) -> bool {
        IS_OVERLAY_VISIBLE.load(Ordering::SeqCst)
    }
}
