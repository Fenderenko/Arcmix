//! The tray icon: adding and updating it, the balance / battery animation, the menu, the mouse
//! wheel over the icon and balloon notifications. Everything here runs on the UI thread.

use std::{
    cell::RefCell,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{LPARAM, POINT, RECT, WPARAM},
        UI::{
            Shell::{NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFY_ICON_DATA_FLAGS, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW},
            WindowsAndMessaging::{
                CallNextHookEx, DestroyIcon, GetCursorPos, GetSystemMetrics, HHOOK, HICON, KillTimer, MSLLHOOKSTRUCT, PostMessageW, SM_CXSMICON, SetTimer, SetWindowsHookExW,
                UnhookWindowsHookEx, WH_MOUSE_LL, WM_MOUSEWHEEL,
            },
        },
    },
};

use crate::{
    APP_NAME, APP_VER, POS, audio, config, devices, headset,
    hotkeys, i18n::t,
    icon::{self, IconParams},
    logf, util,
};

pub const TIMER_ANIM: usize = 1;
pub const TIMER_BATT: usize = 2;
pub const TIMER_TRAY: usize = 3;
/// Charging: the battery pulses towards full.
pub const TIMER_CHG: usize = 4;
pub const TIMER_HOVER: usize = 11;

const ID_OPEN: u32 = 1000;
const ID_RESET: u32 = 1001;
const ID_QUIT: u32 = 1199;
const ID_PROF: u32 = 6000;

/// UI thread state of the tray icon.
struct Ui {
    /// target balance -100..100
    pos: f64,
    cur_pos: f64,
    cur_b: f64,
    cur_bat: f64,
    /// the mouse wheel flipped mark / battery for a while (config holdSec)
    batt_flip: bool,
    animating: bool,
    last_tick: Instant,
    light_task: bool,
    icon: HICON,
    icon_size: usize,
    retries: u32,
    mouse_hook: HHOOK,
    hover: bool,
    wheel_accum: i32,
    wheel_last: Instant,
    wheel_toggle: Instant,
    /// the charging pulse runs; its phase 0..1
    chg_on: bool,
    chg_phase: f64,
    /// what the taskbar shows now: the icon's inputs and the tip (unchanged — no NIM_MODIFY)
    shown: Option<IconParams>,
    shown_tip: String,
    /// for the mouse hook, taken while the cursor is over the icon (the hook makes no calls to Explorer and
    /// no allocations): the icon rectangle and config wheelMode
    rect: Option<RECT>,
    wheel: Wheel,
}

/// What the wheel over the icon does (config wheelMode).
#[derive(Clone, Copy, PartialEq)]
enum Wheel {
    Off,
    Battery,
    Balance,
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui {
        pos: 0.0, cur_pos: 0.0, cur_b: 1.0, cur_bat: 0.0, batt_flip: false, animating: false,
        last_tick: Instant::now(), light_task: false, icon: HICON::default(), icon_size: 16, retries: 0,
        mouse_hook: HHOOK::default(), hover: false, wheel_accum: 0,
        wheel_last: Instant::now(), wheel_toggle: Instant::now() - Duration::from_secs(1),
        chg_on: false, chg_phase: 0.0, shown: None, shown_tip: String::new(), rect: None, wheel: Wheel::Off,
    });
}

/// Short borrow of the UI state (never call anything that may dispatch messages inside).
fn ui<R>(f: impl FnOnce(&mut Ui) -> R) -> R {
    UI.with(|u| f(&mut u.borrow_mut()))
}

pub fn pos() -> f64 {
    ui(|u| u.pos)
}

pub fn init() {
    let m = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let light = crate::wintheme::system_light();
    ui(|u| {
        if m >= 16 {
            u.icon_size = m as usize;
        }
        u.light_task = light;
    });
}

/// The tray icon's id.
const ICON_MAIN: u32 = 1;

fn nid(flags: NOTIFY_ICON_DATA_FLAGS) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: util::main_hwnd(),
        uID: ICON_MAIN,
        uFlags: flags,
        ..Default::default()
    }
}

fn params() -> IconParams {
    // called on every animation frame: the settings are read in place, not copied
    let (cg, cc) = config::with(|c| config::colors_of(&c.theme, c));
    let (glyph, round) = config::with(|c| (c.batt_glyph, c.corners == "round"));
    let src = batt_source();
    let (level, nova, charging) = src.as_ref().map(|(_, l, ch, nova)| (*l, *nova, *ch)).unwrap_or((0, false, false));
    let mic = crate::mic::badge();
    ui(|u| IconParams {
        size: u.icon_size,
        pos: u.cur_pos,
        b: u.cur_b,
        bat: u.cur_bat,
        level,
        nova,
        light: u.light_task,
        mic,
        cg,
        cc,
        glyph,
        round,
        charge: if charging { u.chg_phase } else { -1.0 },
    })
}

fn build_icon(p: &IconParams) -> HICON {
    icon::make_hicon(p.size, &icon::render(p))
}

fn tip_text() -> String {
    let hs = headset::snapshot();
    let p = pos();
    let g = 100 - p.max(0.0) as i32;
    let c = 100 - (-p).max(0.0) as i32;
    let mut s = format!("{APP_NAME}\n{} {g}% · {} {c}%", t("Гра"), t("Чат"));
    if hs.connected && hs.have_batt {
        s += &format!("\n{} {}%", t("Заряд"), hs.batt_pct);
        if hs.charging {
            s += &format!(" ({})", t("заряджається"));
        } else {
            let h = devices::batt_hours();
            if h > 0.0 {
                let hs = format!("{h:.1}");
                s += &format!(" · ≈ {} {}", hs.trim_end_matches(".0"), t("год"));
            }
        }
    }
    s
}

fn swap_icon(ic: HICON) {
    let old = ui(|u| std::mem::replace(&mut u.icon, ic));
    if !old.is_invalid() {
        unsafe {
            let _ = DestroyIcon(old);
        }
    }
}

/// Adds the icon. While Windows signs in (autostart) the taskbar may not be ready or busy — then
/// the call fails and is retried on a timer.
pub fn add() -> bool {
    let p = params();
    let ic = build_icon(&p);
    let tip = tip_text();
    let mut n = nid(NIF_MESSAGE | NIF_ICON | NIF_TIP);
    n.uCallbackMessage = crate::WM_TRAY;
    n.hIcon = ic;
    util::copy_wide(&mut n.szTip, &tip);
    let mut ok = unsafe { Shell_NotifyIconW(NIM_ADD, &n) }.as_bool();
    if !ok {
        // maybe the icon is there already (adding "failed" by timeout but worked)
        ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &n) }.as_bool();
    }
    swap_icon(ic);
    ui(|u| {
        u.shown = ok.then_some(p);
        u.shown_tip = tip;
    });
    if !ok {
        logf!("tray icon not added yet, will retry");
    }
    ok
}

pub fn add_or_retry() {
    if !add() {
        ui(|u| u.retries = 0);
        unsafe {
            SetTimer(Some(util::main_hwnd()), TIMER_TRAY, 2000, None);
        }
    }
}

pub fn retry() {
    let n = ui(|u| {
        u.retries += 1;
        u.retries
    });
    if add() {
        unsafe {
            let _ = KillTimer(Some(util::main_hwnd()), TIMER_TRAY);
        }
        logf!("tray icon added after {n} retries");
    } else if n >= 90 {
        // 3 minutes
        unsafe {
            let _ = KillTimer(Some(util::main_hwnd()), TIMER_TRAY);
        }
    }
}

/// The battery shows instead of the mark: by the setting (trayBattery), flipped for a while by the mouse
/// wheel; only while the device that plays reports one.
fn batt_wanted() -> bool {
    let show = config::with(|c| c.tray_battery);
    (show != ui(|u| u.batt_flip)) && batt_source().is_some()
}

/// The battery of the device that plays: the supported headset while it is on and its audio device is the
/// output, or Bluetooth headphones as Windows knows them — name, level, charging, the Nova LED steps.
/// None for any other output (headphones on a jack, a sound card) or the headset off: the tray shows the mark
/// then.
fn batt_source() -> Option<(String, i32, bool, bool)> {
    let o = crate::audio::out_state();
    let hs = headset::snapshot();
    if o.headset && hs.connected && hs.powered && hs.have_batt {
        let nova = hs.dev_name.to_lowercase().contains("nova");
        return Some((hs.dev_name, hs.batt_pct, hs.charging, nova));
    }
    (o.batt >= 0).then(|| (if o.short.is_empty() { o.name } else { o.short }, o.batt, false, false))
}

/// (UI thread) While the battery shown in the tray charges, it pulses towards full: 10 frames a second, only
/// then.
fn sync_charge() {
    let src = batt_source();
    let charging = src.as_ref().is_some_and(|s| s.2);
    let want = charging && batt_wanted();
    let run = ui(|u| u.chg_on);
    let hwnd = util::main_hwnd();
    if want && !run {
        ui(|u| u.chg_on = true);
        unsafe {
            SetTimer(Some(hwnd), TIMER_CHG, 100, None);
        }
    } else if !want && run {
        ui(|u| {
            u.chg_on = false;
            u.chg_phase = 0.0;
        });
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_CHG);
        }
    }
}

/// A frame of the charging pulse (a 2.4 s cycle).
pub fn charge_tick() {
    ui(|u| u.chg_phase = (u.chg_phase + 0.1 / 2.4) % 1.0);
    if ui(|u| u.cur_bat > 0.0) {
        let p = params();
        let ic = build_icon(&p);
        let mut n = nid(NIF_ICON);
        n.hIcon = ic;
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &n) }.as_bool();
        swap_icon(ic);
        ui(|u| u.shown = ok.then_some(p));
    }
}

/// The balance moved with the wheel while the icon shows the battery: the mark and the capsules come back
/// for a while (holdSec, at least 2 s), so the move is seen.
pub fn peek_balance() {
    if !config::with(|c| c.tray_battery) || batt_source().is_none() {
        return;
    }
    ui(|u| u.batt_flip = true);
    let sec = config::with(|c| c.hold_sec).max(2) as u32;
    unsafe {
        SetTimer(Some(util::main_hwnd()), TIMER_BATT, sec * 1000, None);
    }
    start_anim();
}

pub fn update(with_tip: bool) {
    // the setting or the headset changed what the icon should show
    let want = batt_wanted();
    if ui(|u| if want { u.cur_bat < 1.0 } else { u.cur_bat > 0.0 }) {
        start_anim();
    }
    // the taskbar (Explorer) is asked only when the icon or the tip really changes
    let p = params();
    let tip = with_tip.then(tip_text);
    let (icon_new, tip_new) = ui(|u| (u.shown != Some(p), tip.as_ref().is_some_and(|t| *t != u.shown_tip)));
    if icon_new || tip_new {
        let ic = build_icon(&p);
        let mut fl = NIF_ICON;
        if tip.is_some() {
            fl |= NIF_TIP;
        }
        let mut n = nid(fl);
        n.hIcon = ic;
        if let Some(t) = &tip {
            util::copy_wide(&mut n.szTip, t);
        }
        let ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &n) }.as_bool();
        swap_icon(ic);
        ui(|u| {
            u.shown = ok.then_some(p);
            if let Some(t) = tip.filter(|_| ok) {
                u.shown_tip = t;
            }
        });
    }
    // the charging pulse follows changes of state, not the frames of an animation
    if with_tip {
        sync_charge();
    }
}

pub fn remove() {
    let n = nid(NOTIFY_ICON_DATA_FLAGS(0));
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &n);
    }
    swap_icon(HICON::default());
    ui(|u| {
        u.shown = None;
        u.shown_tip.clear();
    });
}

pub fn balloon(title: &str, text: &str, warn: bool) {
    let mut n = nid(NIF_INFO);
    util::copy_wide(&mut n.szInfoTitle, title);
    util::copy_wide(&mut n.szInfo, text);
    n.dwInfoFlags = if warn { NIIF_WARNING } else { NIIF_INFO };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &n);
    }
}

// ---------- animation ----------

pub fn start_anim() {
    let start = ui(|u| {
        if u.animating {
            return false;
        }
        u.animating = true;
        u.last_tick = Instant::now();
        true
    });
    if start {
        unsafe {
            SetTimer(Some(util::main_hwnd()), TIMER_ANIM, 16, None);
        }
    }
}

fn approach(cur: f64, target: f64, dt: f64, tau: f64, eps: f64) -> (f64, bool) {
    let d = target - cur;
    if d.abs() <= eps {
        return (target, true);
    }
    (cur + d * (1.0 - (-dt / tau).exp()), false)
}

pub fn anim_tick() {
    let want = batt_wanted();
    let done = ui(|u| {
        let now = Instant::now();
        let dt = now.duration_since(u.last_tick).as_secs_f64().min(0.1);
        u.last_tick = now;
        let (p, s1) = approach(u.cur_pos, u.pos, dt, 0.07, 0.15);
        u.cur_pos = p;
        let tb = if u.pos.abs() < 4.0 { 1.0 } else { 0.0 };
        let (b, s2) = approach(u.cur_b, tb, dt, 0.16, 0.01); // mark ↔ capsules: slow enough to be seen
        u.cur_b = b;
        // the morph runs on time (0.55 s); easing is in the renderer
        let step = dt / 0.55;
        if want && u.cur_bat < 1.0 {
            u.cur_bat = (u.cur_bat + step).min(1.0);
        } else if !want && u.cur_bat > 0.0 {
            u.cur_bat = (u.cur_bat - step).max(0.0);
        }
        let s3 = (want && u.cur_bat >= 1.0) || (!want && u.cur_bat <= 0.0);
        let done = s1 && s2 && s3;
        if done {
            u.animating = false;
        }
        done
    });
    update(false);
    if done {
        unsafe {
            let _ = KillTimer(Some(util::main_hwnd()), TIMER_ANIM);
        }
        update(true);
    }
}

/// Flips the mark / battery for config holdSec seconds (on) or back (off).
pub fn set_battery(on: bool) {
    // turning the mark into the battery needs a battery to show
    if on && !config::with(|c| c.tray_battery) && batt_source().is_none() {
        return;
    }
    ui(|u| u.batt_flip = on);
    let hwnd = util::main_hwnd();
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_BATT);
    }
    if on {
        let sec = config::get().hold_sec;
        if sec > 0 {
            unsafe {
                SetTimer(Some(hwnd), TIMER_BATT, sec as u32 * 1000, None);
            }
        }
    }
    start_anim();
}

pub fn toggle_battery() {
    let on = ui(|u| u.batt_flip);
    set_battery(!on);
}

pub fn set_pos(p: f64) {
    let p = p.round().clamp(-100.0, 100.0);
    ui(|u| u.pos = p);
    POS.store(p as i32, Ordering::Relaxed);
    crate::server::notify_subs();
    apply_audio();
    start_anim();
}

/// Sets the target position without the animation of the audio (headset dial): the balance came
/// from the headset itself.
pub fn set_pos_quiet(p: f64) {
    ui(|u| u.pos = p);
    POS.store(p as i32, Ordering::Relaxed);
}

pub fn apply_audio() {
    let p = pos();
    let (mut g, mut c) = (100 - p.max(0.0) as i32, 100 - (-p).max(0.0) as i32);
    if devices::hardware_chatmix() {
        // hardware ChatMix (Arctis 7/9/Pro): the headset mixes itself
        (g, c) = (100, 100);
    }
    audio::set(g, c);
}

pub fn set_light_task(l: bool) -> bool {
    ui(|u| {
        let changed = u.light_task != l;
        u.light_task = l;
        changed
    })
}

// ---------- menu ----------

/// The tray menu in the app's own style (menu.rs): only what is needed every day, the rest is in the window.
pub fn show_menu() {
    use crate::menu::Entry;
    let c = config::get();
    let mut e = vec![Entry::Title(APP_NAME.into(), APP_VER.into()), Entry::Separator];
    e.push(Entry::Item { id: ID_OPEN, icon: '\u{E8A7}', text: t("Відкрити вікно"), hint: String::new(), danger: false });
    let hint = hotkeys::label(hotkeys::hotkey_of(&c, "balance"));
    e.push(Entry::Item { id: ID_RESET, icon: '\u{E9E9}', text: t("Баланс: порівну"), hint, danger: false });
    if !c.profiles.is_empty() && c.on("profiles") {
        e.push(Entry::Caption(t("Профіль")));
        for (i, p) in c.profiles.iter().enumerate() {
            e.push(Entry::Item { id: ID_PROF + i as u32, icon: '\u{E77B}', text: p.name.clone(), hint: String::new(), danger: false });
        }
    }
    e.push(Entry::Separator);
    e.push(Entry::Item { id: ID_QUIT, icon: '\u{E7E8}', text: t("Вийти"), hint: String::new(), danger: true });
    crate::menu::show(e, on_menu);
}

fn on_menu(id: u32) {
    match id {
        ID_OPEN => crate::fly::open(),
        ID_RESET => set_pos(0.0),
        _ if id >= ID_PROF && ((id - ID_PROF) as usize) < config::get().profiles.len() => {
            let name = config::get().profiles[(id - ID_PROF) as usize].name.clone();
            crate::settings::apply_profile(&name);
        }
        ID_QUIT => unsafe { windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0) },
        _ => {}
    }
    crate::server::notify_subs();
}

// ---------- mouse wheel over the icon ----------

/// The low-level mouse hook sees every mouse move in the system, so it is installed only when
/// needed: while the cursor is over the tray icon (wheel — battery or balance) or when
/// push-to-talk is on a mouse button. The rest of the time the app knows nothing of the mouse.
pub fn update_mouse_hook() {
    let want = ui(|u| u.hover) || crate::mic::ptt_mouse_wanted();
    let hook = ui(|u| u.mouse_hook);
    if want && hook.is_invalid() {
        match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0) } {
            Ok(h) => ui(|u| u.mouse_hook = h),
            Err(e) => logf!("failed to install mouse hook: {e}"),
        }
    } else if !want && !hook.is_invalid() {
        unsafe {
            let _ = UnhookWindowsHookEx(hook);
        }
        ui(|u| u.mouse_hook = HHOOK::default());
    }
}

pub fn unhook_mouse() {
    let hook = ui(|u| std::mem::take(&mut u.mouse_hook));
    if !hook.is_invalid() {
        unsafe {
            let _ = UnhookWindowsHookEx(hook);
        }
    }
}

/// What the wheel over the icon does (config wheelMode).
fn wheel_mode() -> Wheel {
    config::with(|c| match c.wheel_mode.as_str() {
        "battery" => Wheel::Battery,
        "balance" => Wheel::Balance,
        _ => Wheel::Off,
    })
}

/// The cursor is over the icon (Windows reports moves over it) — listen to the wheel.
pub fn on_hover() {
    if ui(|u| u.hover) {
        return;
    }
    let mode = wheel_mode();
    if mode == Wheel::Off {
        return;
    }
    let rect = icon_rect();
    ui(|u| (u.hover, u.wheel, u.rect) = (true, mode, rect));
    update_mouse_hook();
    unsafe {
        SetTimer(Some(util::main_hwnd()), TIMER_HOVER, 300, None);
    }
}

/// The cursor left the icon — stop listening to the wheel; meanwhile the rectangle and the mode for the hook
/// stay fresh.
pub fn hover_tick() {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let rect = icon_rect();
    let mode = wheel_mode();
    ui(|u| (u.wheel, u.rect) = (mode, rect));
    if rect.is_some_and(|r| inside(&r, pt)) {
        return;
    }
    unsafe {
        let _ = KillTimer(Some(util::main_hwnd()), TIMER_HOVER);
    }
    ui(|u| u.hover = false);
    update_mouse_hook();
}

/// One wheel "click" is 120 units; precise wheels send smaller steps — they add up.
unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> windows::Win32::Foundation::LRESULT {
    if code >= 0 {
        let info = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        crate::mic::ptt_mouse(wp.0 as u32, info.mouseData);
        let (hover, mode, rect) = if wp.0 as u32 == WM_MOUSEWHEEL { ui(|u| (u.hover, u.wheel, u.rect)) } else { (false, Wheel::Off, None) };
        if hover && mode != Wheel::Off && rect.is_some_and(|r| inside(&r, info.pt)) {
            let delta = (info.mouseData >> 16) as i16 as i32;
            let hwnd = util::main_hwnd();
            ui(|u| {
                let now = Instant::now();
                if now.duration_since(u.wheel_last) > Duration::from_millis(600) {
                    u.wheel_accum = 0;
                }
                u.wheel_last = now;
                u.wheel_accum += delta;
                if mode == Wheel::Balance {
                    // every wheel click is a 5 % step, like the slider in the window
                    while u.wheel_accum >= 120 {
                        u.wheel_accum -= 120;
                        unsafe {
                            let _ = PostMessageW(Some(hwnd), crate::WM_WHEEL_BAL, WPARAM(1), LPARAM(0));
                        }
                    }
                    while u.wheel_accum <= -120 {
                        u.wheel_accum += 120;
                        unsafe {
                            let _ = PostMessageW(Some(hwnd), crate::WM_WHEEL_BAL, WPARAM(0), LPARAM(0));
                        }
                    }
                } else if u.wheel_accum.abs() >= 120 && now.duration_since(u.wheel_toggle) > Duration::from_millis(220) {
                    u.wheel_accum = 0;
                    u.wheel_toggle = now;
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), crate::WM_WHEEL_TRY, WPARAM(0), LPARAM(0));
                    }
                }
            });
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

/// The tray icon rectangle (screen coordinates).
pub fn icon_rect() -> Option<RECT> {
    let id = NOTIFYICONIDENTIFIER { cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32, hWnd: util::main_hwnd(), uID: ICON_MAIN, ..Default::default() };
    unsafe { Shell_NotifyIconGetRect(&id) }.ok()
}

fn inside(r: &RECT, pt: POINT) -> bool {
    pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
}
