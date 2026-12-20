//! USER32.dll: windows, messages, timers, input.

use std::collections::{BTreeMap, HashMap};

use super::{boxed, call_guest, set_last_error, Args, Registry, Ret};
use crate::process::{with, Emu};
use crate::thread::Wait;

const U: &str = "USER32.DLL";
/// The desktop size when the embedding does not set one (rt_set_screen).
pub const DEFAULT_SCREEN: (u32, u32) = (1024, 768);
pub const DESKTOP: u32 = 0x0001_0010;

pub const WM_CREATE: u32 = 0x01;
pub const WM_DESTROY: u32 = 0x02;
pub const WM_MOVE: u32 = 0x03;
pub const WM_SIZE: u32 = 0x05;
pub const WM_ACTIVATE: u32 = 0x06;
pub const WM_SETFOCUS: u32 = 0x07;
pub const WM_KILLFOCUS: u32 = 0x08;
pub const WM_PAINT: u32 = 0x0F;
pub const WM_CLOSE: u32 = 0x10;
pub const WM_QUIT: u32 = 0x12;
pub const WM_ERASEBKGND: u32 = 0x14;
pub const WM_SHOWWINDOW: u32 = 0x18;
pub const WM_ACTIVATEAPP: u32 = 0x1C;
pub const WM_SETCURSOR: u32 = 0x20;
pub const WM_NCCREATE: u32 = 0x81;
pub const WM_NCACTIVATE: u32 = 0x86;
pub const WM_NCDESTROY: u32 = 0x82;
pub const WM_KEYDOWN: u32 = 0x100;
pub const WM_KEYUP: u32 = 0x101;
pub const WM_CHAR: u32 = 0x102;
pub const WM_SYSKEYDOWN: u32 = 0x104;
pub const WM_TIMER: u32 = 0x113;
pub const WM_MOUSEMOVE: u32 = 0x200;
pub const WM_LBUTTONDOWN: u32 = 0x201;
pub const WM_LBUTTONUP: u32 = 0x202;
pub const WM_RBUTTONDOWN: u32 = 0x204;
pub const WM_RBUTTONUP: u32 = 0x205;
pub const WM_MOUSEWHEEL: u32 = 0x20A;

#[derive(Clone, Copy, Debug, Default)]
pub struct Msg {
    pub hwnd: u32,
    pub message: u32,
    pub wparam: u32,
    pub lparam: u32,
    pub time: u32,
}

#[derive(Clone, Debug, Default)]
pub struct WndClass {
    pub name: String,
    pub wndproc: u32,
    pub style: u32,
    pub cls_extra: u32,
    pub wnd_extra: u32,
    pub hinstance: u32,
    pub cursor: u32,
    pub brush: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Window {
    pub hwnd: u32,
    pub class: String,
    pub wndproc: u32,
    pub style: u32,
    pub exstyle: u32,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub parent: u32,
    pub visible: bool,
    pub title: String,
    pub longs: HashMap<i32, u32>,
    pub tid: u32,
    pub invalid: bool,
    pub hinstance: u32,
}

#[derive(Clone, Debug)]
pub struct Timer {
    pub hwnd: u32,
    pub id: u32,
    pub interval: f64,
    pub next: f64,
    pub proc_: u32,
    pub tid: u32,
}

#[derive(Default)]
pub struct User {
    pub classes: HashMap<String, WndClass>,
    /// registered class names (lowercase); atom = 0xC000 + index
    class_atoms: Vec<String>,
    pub windows: BTreeMap<u32, Window>,
    next_hwnd: u32,
    pub timers: Vec<Timer>,
    pub focus: u32,
    pub active: u32,
    pub capture: u32,
    pub cursor: (i32, i32),
    pub cursor_handle: u32,
    /// ShowCursor's display counter: the cursor shows while it is >= 0
    pub cursor_show: i32,
    /// cursors made with CreateCursor, by handle
    pub cursor_images: HashMap<u32, CursorImage>,
    /// bumped whenever the cursor's look may have changed (the embedding polls it)
    pub cursor_gen: u32,
    /// windows hooks installed (SetWindowsHookEx; they are never called)
    pub hooks: u32,
    pub keys: Vec<bool>,
    pub reg_messages: HashMap<String, u32>,
    pub quit: Option<u32>,
    pub peek_count: u32,
    /// the application has been activated (WM_ACTIVATEAPP/WM_ACTIVATE/WM_SETFOCUS sent)
    pub activated: bool,
    /// the desktop in pixels: the player's screen, so a fullscreen game can use all of it
    pub screen: (u32, u32),
}

impl User {
    pub fn new() -> User {
        User { keys: vec![false; 256], cursor_handle: CURSOR_ARROW, screen: DEFAULT_SCREEN, ..Default::default() }
    }
    pub fn main_window(&self) -> Option<&Window> {
        self.windows.values().find(|w| w.parent == 0 && w.visible).or_else(|| self.windows.values().find(|w| w.parent == 0))
    }

    /// The atom of a class name, stable across re-registration.
    pub fn class_atom(&mut self, name: &str) -> u32 {
        let n = name.to_lowercase();
        let i = self.class_atoms.iter().position(|c| *c == n).unwrap_or_else(|| {
            self.class_atoms.push(n);
            self.class_atoms.len() - 1
        });
        0xC000 + i as u32
    }

    /// The key in "classes" for a class argument: a name, or "#atom".
    pub fn class_key(&self, name: &str) -> String {
        if let Some(atom) = name.strip_prefix('#').and_then(|n| n.parse::<u32>().ok()) {
            if let Some(c) = atom.checked_sub(0xC000).and_then(|i| self.class_atoms.get(i as usize)) {
                return c.clone();
            }
        }
        name.to_lowercase()
    }
}

/// The first visible top-level window becomes the foreground window: like
/// Windows, tell it that the application, the window and the keyboard focus
/// are now its own.  (Games keep "has focus" state from these messages and
/// ignore keyboard input or show no caret without them.)
pub fn activate_if_first(e: &mut Emu, hwnd: u32) {
    let top_visible = e.user.windows.get(&hwnd).is_some_and(|w| w.parent == 0 && w.visible);
    if e.user.activated || !top_visible {
        return;
    }
    e.user.activated = true;
    e.user.active = hwnd;
    e.user.focus = hwnd;
    let tid = e.current;
    post(e, hwnd, WM_ACTIVATEAPP, 1, tid);
    post(e, hwnd, WM_NCACTIVATE, 1, 0);
    post(e, hwnd, WM_ACTIVATE, 1, 0);
    post(e, hwnd, WM_SETFOCUS, 0, 0);
}

fn lparam_xy(x: i32, y: i32) -> u32 {
    ((y as u32 & 0xFFFF) << 16) | (x as u32 & 0xFFFF)
}

/// Queue a message for the thread owning the window.
pub fn post(e: &mut Emu, hwnd: u32, message: u32, wparam: u32, lparam: u32) -> bool {
    let tid = e.user.windows.get(&hwnd).map(|w| w.tid).unwrap_or(e.current);
    let time = e.host.now_ms() as u32;
    match e.threads.get_mut(&tid) {
        Some(t) => {
            t.messages.push_back(Msg { hwnd, message, wparam, lparam, time });
            true
        }
        None => false,
    }
}

/// Input from the embedding, in client coordinates of the main window.
pub enum Input {
    MouseMove(i32, i32),
    Button { right: bool, down: bool, x: i32, y: i32 },
    Wheel(i32, i32, i32),
    Key { vk: u32, down: bool },
    Char(u32),
}

pub fn input(e: &mut Emu, ev: Input) {
    // the embedding gives positions in the frame it was shown; a frame
    // stretched onto the display maps back to display coordinates
    let ev = match ev {
        Input::MouseMove(x, y) => {
            let (x, y) = crate::gfx::to_display(e, x, y);
            Input::MouseMove(x, y)
        }
        Input::Button { right, down, x, y } => {
            let (x, y) = crate::gfx::to_display(e, x, y);
            Input::Button { right, down, x, y }
        }
        Input::Wheel(d, x, y) => {
            let (x, y) = crate::gfx::to_display(e, x, y);
            Input::Wheel(d, x, y)
        }
        other => other,
    };
    // DirectInput devices see the input too
    let di = match ev {
        Input::MouseMove(x, y) => Some(crate::dinput::Event::Move(x, y)),
        Input::Button { right, down, .. } => Some(crate::dinput::Event::Button(right as u32, down)),
        Input::Wheel(d, ..) => Some(crate::dinput::Event::Wheel(d)),
        Input::Key { vk, down } => Some(crate::dinput::Event::Key(vk, down)),
        Input::Char(_) => None,
    };
    if let Some(di) = di {
        crate::dinput::feed(e, di);
    }
    if crate::dinput::mouse_exclusive(e) {
        match ev {
            Input::MouseMove(x, y) | Input::Button { x, y, .. } => {
                e.user.cursor = (x, y);
                if let Input::Button { right, down, .. } = ev {
                    e.user.keys[if right { 2 } else { 1 }] = down;
                }
                return;
            }
            Input::Wheel(..) => return,
            _ => {}
        }
    }
    let Some(hwnd) = e.user.main_window().map(|w| w.hwnd) else { return };
    let mk = |u: &User| -> u32 { (u.keys[1] as u32) | ((u.keys[2] as u32) << 1) | ((u.keys[0x10] as u32) << 2) | ((u.keys[0x11] as u32) << 3) };
    match ev {
        Input::MouseMove(x, y) => {
            e.user.cursor = (x, y);
            // coalesce consecutive moves
            let tid = e.user.windows[&hwnd].tid;
            if let Some(t) = e.threads.get_mut(&tid) {
                if let Some(last) = t.messages.back_mut() {
                    if last.message == WM_MOUSEMOVE {
                        last.lparam = lparam_xy(x, y);
                        return;
                    }
                }
            }
            let w = mk(&e.user);
            // as on Windows, the window first gets to choose the cursor
            post(e, hwnd, WM_SETCURSOR, hwnd, HTCLIENT | (WM_MOUSEMOVE << 16));
            post(e, hwnd, WM_MOUSEMOVE, w, lparam_xy(x, y));
        }
        Input::Button { right, down, x, y } => {
            e.user.cursor = (x, y);
            e.user.keys[if right { 2 } else { 1 }] = down;
            let msg = match (right, down) {
                (false, true) => WM_LBUTTONDOWN,
                (false, false) => WM_LBUTTONUP,
                (true, true) => WM_RBUTTONDOWN,
                (true, false) => WM_RBUTTONUP,
            };
            let w = mk(&e.user);
            post(e, hwnd, msg, w, lparam_xy(x, y));
        }
        Input::Wheel(delta, x, y) => {
            let w = mk(&e.user) | ((delta as u32 & 0xFFFF) << 16);
            post(e, hwnd, WM_MOUSEWHEEL, w, lparam_xy(x, y));
        }
        Input::Key { vk, down } => {
            e.user.keys[(vk & 0xFF) as usize] = down;
            post(e, hwnd, if down { WM_KEYDOWN } else { WM_KEYUP }, vk, if down { 1 } else { 0xC000_0001 });
        }
        Input::Char(c) => {
            post(e, hwnd, WM_CHAR, c, 1);
        }
    }
}

/// Next message for the current thread: posted/input, then WM_PAINT, then WM_TIMER.
fn next_message(e: &mut Emu, filter_hwnd: u32, min: u32, max: u32, remove: bool) -> Option<Msg> {
    let tid = e.current;
    let now = e.host.now_ms();
    let matches = |m: &Msg| (filter_hwnd == 0 || m.hwnd == filter_hwnd) && (min == 0 && max == 0 || (m.message >= min && m.message <= max));
    let t = e.threads.get_mut(&tid)?;
    if let Some(i) = t.messages.iter().position(matches) {
        return if remove { t.messages.remove(i) } else { t.messages.get(i).copied() };
    }
    if let Some(q) = e.user.quit {
        if remove {
            e.user.quit = None;
        }
        return Some(Msg { hwnd: 0, message: WM_QUIT, wparam: q, lparam: 0, time: now as u32 });
    }
    let paint = e.user.windows.values().find(|w| w.invalid && w.tid == tid).map(|w| w.hwnd);
    if let Some(h) = paint {
        let m = Msg { hwnd: h, message: WM_PAINT, wparam: 0, lparam: 0, time: now as u32 };
        if matches(&m) {
            return Some(m);
        }
    }
    for tm in e.user.timers.iter_mut() {
        if tm.tid == tid && now >= tm.next {
            let m = Msg { hwnd: tm.hwnd, message: WM_TIMER, wparam: tm.id, lparam: tm.proc_, time: now as u32 };
            if matches(&m) {
                if remove {
                    tm.next = now + tm.interval;
                }
                return Some(m);
            }
        }
    }
    None
}

fn write_msg(e: &Emu, p: u32, m: &Msg) {
    e.g.w32(p, m.hwnd);
    e.g.w32(p + 4, m.message);
    e.g.w32(p + 8, m.wparam);
    e.g.w32(p + 12, m.lparam);
    e.g.w32(p + 16, m.time);
    e.g.w32(p + 20, e.user.cursor.0 as u32);
    e.g.w32(p + 24, e.user.cursor.1 as u32);
}

/// Earliest time a timer of the current thread fires (for GetMessage sleeps).
fn next_timer(e: &Emu) -> Option<f64> {
    e.user.timers.iter().filter(|t| t.tid == e.current).map(|t| t.next).fold(None, |a, b| Some(a.map_or(b, |x: f64| x.min(b))))
}

pub async fn send_message(hwnd: u32, msg: u32, w: u32, l: u32) -> u32 {
    let proc_ = with(|e| e.user.windows.get(&hwnd).map(|w| w.wndproc).unwrap_or(0));
    if proc_ == 0 {
        return 0;
    }
    if crate::process::Emu::thunk_id(proc_).is_some() {
        // DefWindowProc installed as the window procedure
        return with(|e| def_window_proc(e, hwnd, msg, w, l));
    }
    call_guest(proc_, vec![hwnd, msg, w, l]).await
}

pub fn def_window_proc(e: &mut Emu, hwnd: u32, msg: u32, _w: u32, l: u32) -> u32 {
    match msg {
        WM_NCCREATE => 1,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            if let Some(w) = e.user.windows.get_mut(&hwnd) {
                w.invalid = false;
            }
            0
        }
        WM_CLOSE => {
            // DestroyWindow semantics are approximated: post WM_DESTROY
            post(e, hwnd, WM_DESTROY, 0, 0);
            0
        }
        // the client area shows the window class's cursor (none: unchanged)
        WM_SETCURSOR => {
            if l & 0xFFFF == HTCLIENT {
                let class = e.user.windows.get(&hwnd).map(|w| e.user.class_key(&w.class));
                if let Some(c) = class.and_then(|k| e.user.classes.get(&k)).map(|c| c.cursor).filter(|&c| c != 0) {
                    set_cursor(e, c);
                }
            }
            0
        }
        _ => 0,
    }
}

fn read_class(e: &Emu, p: u32) -> WndClass {
    let name_ptr = e.g.u32(p + 36);
    let name = if name_ptr < 0x10000 { format!("#{name_ptr}") } else { e.g.cstr(name_ptr) };
    WndClass {
        style: e.g.u32(p),
        wndproc: e.g.u32(p + 4),
        cls_extra: e.g.u32(p + 8),
        wnd_extra: e.g.u32(p + 12),
        hinstance: e.g.u32(p + 16),
        cursor: e.g.u32(p + 24),
        brush: e.g.u32(p + 28),
        name,
    }
}

async fn create_window(a: Args, wide: bool) -> Ret {
    let (hwnd, cs) = with(|e| {
        let read = |p: u32| if p < 0x10000 { format!("#{p}") } else if wide { e.g.wstr(p) } else { e.g.cstr(p) };
        let class = read(a.get(1));
        let title = if a.get(2) == 0 { String::new() } else { read(a.get(2)) };
        let Some(cls) = e.user.classes.get(&e.user.class_key(&class)).cloned() else {
            e.log(&format!("CreateWindowEx: unknown class {class}"));
            set_last_error(e, 1407);
            return (0, 0);
        };
        let style = a.get(3);
        let cw = 0x8000_0000u32;
        let (mut x, mut y, mut w, mut h) = (a.i(4), a.i(5), a.i(6), a.i(7));
        if a.get(4) == cw {
            x = 0;
            y = 0;
        }
        if a.get(6) == cw {
            w = 640;
            h = 480;
        }
        let _ = (&mut x, &mut y, &mut w, &mut h);
        if e.user.next_hwnd == 0 {
            e.user.next_hwnd = 0x0002_0000;
        }
        let hwnd = e.user.next_hwnd;
        e.user.next_hwnd += 0x10;
        let tid = e.current;
        e.user.windows.insert(
            hwnd,
            Window {
                hwnd,
                class: cls.name.clone(),
                wndproc: cls.wndproc,
                style,
                exstyle: a.get(0),
                x,
                y,
                w,
                h,
                parent: a.get(8),
                visible: style & 0x1000_0000 != 0,
                title,
                longs: HashMap::new(),
                tid,
                invalid: true,
                hinstance: a.get(10),
            },
        );
        if e.user.focus == 0 && a.get(8) == 0 && style & 0x1000_0000 != 0 {
            e.user.focus = hwnd;
            e.user.active = hwnd;
        }
        // CREATESTRUCTA
        let cs = e.alloc(48);
        let vals = [a.get(11), a.get(10), a.get(9), a.get(8), h as u32, w as u32, y as u32, x as u32, style, a.get(2), a.get(1), a.get(0)];
        for (i, v) in vals.iter().enumerate() {
            e.g.w32(cs + 4 * i as u32, *v);
        }
        e.log(&format!("CreateWindowEx({class:?}, {:?}, {x},{y} {w}x{h}, style {style:#x}) -> {hwnd:#x}", e.user.windows[&hwnd].title));
        (hwnd, cs)
    });
    if hwnd == 0 {
        return Ret::V(0);
    }
    let ok = send_message(hwnd, WM_NCCREATE, 0, cs).await;
    if ok == 0 {
        with(|e| e.user.windows.remove(&hwnd));
        return Ret::V(0);
    }
    let r = send_message(hwnd, WM_CREATE, 0, cs).await;
    if r as i32 == -1 {
        with(|e| e.user.windows.remove(&hwnd));
        return Ret::V(0);
    }
    let (w, h, vis) = with(|e| {
        let w = &e.user.windows[&hwnd];
        (w.w, w.h, w.visible)
    });
    if vis {
        send_message(hwnd, WM_SHOWWINDOW, 1, 0).await;
    }
    send_message(hwnd, WM_SIZE, 0, lparam_xy(w, h)).await;
    send_message(hwnd, WM_MOVE, 0, 0).await;
    with(|e| activate_if_first(e, hwnd));
    Ret::V(hwnd)
}

pub fn register(r: &mut Registry) {
    r.sync(U, "RegisterClassA", 1, |e, a| {
        let c = read_class(e, a.get(0));
        e.log(&format!("RegisterClass({}) wndproc={:#x}", c.name, c.wndproc));
        let atom = e.user.class_atom(&c.name);
        e.user.classes.insert(c.name.to_lowercase(), c);
        Ret::V(atom)
    });
    r.sync(U, "RegisterClassW", 1, |e, a| {
        let mut c = read_class(e, a.get(0));
        let p = e.g.u32(a.get(0) + 36);
        if p >= 0x10000 {
            c.name = e.g.wstr(p);
        }
        let atom = e.user.class_atom(&c.name);
        e.user.classes.insert(c.name.to_lowercase(), c);
        Ret::V(atom)
    });
    r.sync(U, "RegisterClassExA", 1, |e, a| {
        let c = read_class(e, a.get(0) + 4);
        let atom = e.user.class_atom(&c.name);
        e.user.classes.insert(c.name.to_lowercase(), c);
        Ret::V(atom)
    });
    r.asynch(U, "CreateWindowExA", 12, |a| boxed(create_window(a, false)));
    r.asynch(U, "CreateWindowExW", 12, |a| boxed(create_window(a, true)));
    r.asynch(U, "DestroyWindow", 1, |a| {
        boxed(async move {
            let h = a.get(0);
            send_message(h, WM_DESTROY, 0, 0).await;
            send_message(h, WM_NCDESTROY, 0, 0).await;
            with(|e| {
                e.user.windows.remove(&h);
                e.user.timers.retain(|t| t.hwnd != h);
                // the foreground window is gone: the next top-level window
                // shown becomes the foreground window (a game that restarts
                // itself in the same process creates a new main window)
                if e.user.active == h {
                    e.user.activated = false;
                    e.user.active = 0;
                }
                if e.user.focus == h {
                    e.user.focus = 0;
                }
            });
            Ret::V(1)
        })
    });
    r.sync(U, "DefWindowProcA", 4, |e, a| Ret::V(def_window_proc(e, a.get(0), a.get(1), a.get(2), a.get(3))));
    r.sync(U, "DefWindowProcW", 4, |e, a| Ret::V(def_window_proc(e, a.get(0), a.get(1), a.get(2), a.get(3))));
    r.asynch(U, "SendMessageA", 4, |a| boxed(async move { Ret::V(send_message(a.get(0), a.get(1), a.get(2), a.get(3)).await) }));
    r.asynch(U, "SendMessageW", 4, |a| boxed(async move { Ret::V(send_message(a.get(0), a.get(1), a.get(2), a.get(3)).await) }));
    r.asynch(U, "CallWindowProcA", 5, |a| {
        boxed(async move {
            let p = a.get(0);
            if crate::process::Emu::thunk_id(p).is_some() {
                return Ret::V(with(|e| def_window_proc(e, a.get(1), a.get(2), a.get(3), a.get(4))));
            }
            Ret::V(call_guest(p, vec![a.get(1), a.get(2), a.get(3), a.get(4)]).await)
        })
    });
    r.sync(U, "PostMessageA", 4, |e, a| {
        let ok = post(e, a.get(0), a.get(1), a.get(2), a.get(3));
        Ret::V(ok as u32)
    });
    r.sync(U, "PostThreadMessageA", 4, |e, a| {
        let time = e.host.now_ms() as u32;
        match e.threads.get_mut(&a.get(0)) {
            Some(t) => {
                t.messages.push_back(Msg { hwnd: 0, message: a.get(1), wparam: a.get(2), lparam: a.get(3), time });
                Ret::V(1)
            }
            None => Ret::V(0),
        }
    });
    r.sync(U, "PostQuitMessage", 1, |e, a| {
        e.user.quit = Some(a.get(0));
        Ret::V(0)
    });
    r.sync(U, "PeekMessageA", 5, |e, a| {
        if e.thread().frame_pending {
            // after presenting a frame, wait for the next display refresh
            e.thread().frame_pending = false;
            return Ret::Block(Wait::Frame);
        }
        let remove = a.get(4) & 1 != 0;
        match next_message(e, a.get(1), a.get(2), a.get(3), remove) {
            Some(m) => {
                write_msg(e, a.get(0), &m);
                e.user.peek_count = 0;
                Ret::V(1)
            }
            None => {
                // a game loop spinning on PeekMessage: let the browser breathe now and then
                e.user.peek_count += 1;
                if e.user.peek_count % 64 == 0 {
                    let t = e.thread();
                    if t.deadline.take().is_none() {
                        t.deadline = Some(0.0);
                        return Ret::Block(Wait::None);
                    }
                }
                Ret::V(0)
            }
        }
    });
    r.sync(U, "GetMessageA", 4, |e, a| match next_message(e, a.get(1), a.get(2), a.get(3), true) {
        Some(m) => {
            write_msg(e, a.get(0), &m);
            Ret::V((m.message != WM_QUIT) as u32)
        }
        None => {
            let t = next_timer(e);
            Ret::Block(Wait::Message(t))
        }
    });
    r.sync(U, "WaitMessage", 0, |e, _| {
        let tid = e.current;
        if e.threads[&tid].messages.is_empty() {
            let t = next_timer(e);
            if e.thread().deadline.take().is_none() {
                e.thread().deadline = Some(0.0);
                return Ret::Block(Wait::Message(t));
            }
        }
        Ret::V(1)
    });
    r.sync(U, "TranslateMessage", 1, |_, _| Ret::V(0));
    r.asynch(U, "DispatchMessageA", 1, |a| {
        boxed(async move {
            let m = with(|e| Msg {
                hwnd: e.g.u32(a.get(0)),
                message: e.g.u32(a.get(0) + 4),
                wparam: e.g.u32(a.get(0) + 8),
                lparam: e.g.u32(a.get(0) + 12),
                time: 0,
            });
            with(|e| {
                if e.trace_api.contains("msgs") && m.message != WM_TIMER && m.message != 0x200 {
                    e.log(&format!("dispatch hwnd {:#x} msg {:#x} wparam {:#x} lparam {:#x}", m.hwnd, m.message, m.wparam, m.lparam));
                }
            });
            if m.message == WM_TIMER && m.lparam != 0 {
                let t = with(|e| e.host.now_ms() as u32);
                return Ret::V(call_guest(m.lparam, vec![m.hwnd, WM_TIMER, m.wparam, t]).await);
            }
            Ret::V(send_message(m.hwnd, m.message, m.wparam, m.lparam).await)
        })
    });
    r.sync(U, "SetTimer", 4, |e, a| {
        let now = e.host.now_ms();
        let id = if a.get(0) == 0 { 0x100 + e.user.timers.len() as u32 } else { a.get(1) };
        e.user.timers.retain(|t| !(t.hwnd == a.get(0) && t.id == id));
        let tid = e.current;
        e.user.timers.push(Timer { hwnd: a.get(0), id, interval: a.get(2).max(10) as f64, next: now + a.get(2).max(10) as f64, proc_: a.get(3), tid });
        Ret::V(id)
    });
    r.sync(U, "KillTimer", 2, |e, a| {
        e.user.timers.retain(|t| !(t.hwnd == a.get(0) && t.id == a.get(1)));
        Ret::V(1)
    });
    // window state
    r.sync(U, "ShowWindow", 2, |e, a| {
        let prev = e.user.windows.get(&a.get(0)).is_some_and(|w| w.visible);
        if let Some(w) = e.user.windows.get_mut(&a.get(0)) {
            w.visible = a.get(1) != 0;
            w.invalid = true;
        }
        activate_if_first(e, a.get(0));
        Ret::V(prev as u32)
    });
    r.sync(U, "UpdateWindow", 1, |_, _| Ret::V(1));
    r.sync(U, "MoveWindow", 6, |e, a| {
        if let Some(w) = e.user.windows.get_mut(&a.get(0)) {
            (w.x, w.y, w.w, w.h) = (a.i(1), a.i(2), a.i(3), a.i(4));
        }
        let (h, ww, hh) = (a.get(0), a.i(3), a.i(4));
        post(e, h, WM_SIZE, 0, lparam_xy(ww, hh));
        Ret::V(1)
    });
    r.asynch(U, "SetWindowPos", 7, |a| boxed(set_window_pos(a)));
    r.sync(U, "GetWindowRect", 2, |e, a| {
        let (x, y, w, h) = window_rect(e, a.get(0));
        write_rect(e, a.get(1), x, y, x + w, y + h);
        Ret::V(1)
    });
    r.sync(U, "GetClientRect", 2, |e, a| {
        let (_, _, w, h) = window_rect(e, a.get(0));
        write_rect(e, a.get(1), 0, 0, w, h);
        Ret::V(1)
    });
    r.sync(U, "GetWindowInfo", 2, |e, a| {
        let (x, y, w, h) = window_rect(e, a.get(0));
        let p = a.get(1);
        e.g.fill(p + 4, 56, 0);
        write_rect(e, p + 4, x, y, x + w, y + h);
        write_rect(e, p + 20, x, y, x + w, y + h);
        let (st, ex) = e.user.windows.get(&a.get(0)).map_or((0, 0), |w| (w.style, w.exstyle));
        e.g.w32(p + 36, st);
        e.g.w32(p + 40, ex);
        Ret::V(1)
    });
    r.sync(U, "GetWindowPlacement", 2, |e, a| {
        let (x, y, w, h) = window_rect(e, a.get(0));
        let p = a.get(1);
        e.g.w32(p + 4, 0);
        e.g.w32(p + 8, 1);
        write_rect(e, p + 28, x, y, x + w, y + h);
        Ret::V(1)
    });
    r.sync(U, "AdjustWindowRect", 3, |_, _| Ret::V(1));
    r.sync(U, "AdjustWindowRectEx", 4, |_, _| Ret::V(1));
    r.sync(U, "ClientToScreen", 2, |e, a| {
        let (x, y, _, _) = window_rect(e, a.get(0));
        let p = a.get(1);
        e.g.w32(p, (e.g.u32(p) as i32 + x) as u32);
        e.g.w32(p + 4, (e.g.u32(p + 4) as i32 + y) as u32);
        Ret::V(1)
    });
    r.sync(U, "ScreenToClient", 2, |e, a| {
        let (x, y, _, _) = window_rect(e, a.get(0));
        let p = a.get(1);
        e.g.w32(p, (e.g.u32(p) as i32 - x) as u32);
        e.g.w32(p + 4, (e.g.u32(p + 4) as i32 - y) as u32);
        Ret::V(1)
    });
    r.sync(U, "OffsetRect", 3, |e, a| {
        let p = a.get(0);
        for (i, d) in [(0, a.i(1)), (4, a.i(2)), (8, a.i(1)), (12, a.i(2))] {
            e.g.w32(p + i, (e.g.u32(p + i) as i32 + d) as u32);
        }
        Ret::V(1)
    });
    r.sync(U, "GetWindowLongA", 2, |e, a| Ret::V(get_long(e, a.get(0), a.i(1))));
    r.sync(U, "GetWindowLongW", 2, |e, a| Ret::V(get_long(e, a.get(0), a.i(1))));
    r.sync(U, "SetWindowLongA", 3, |e, a| Ret::V(set_long(e, a.get(0), a.i(1), a.get(2))));
    r.sync(U, "SetWindowLongW", 3, |e, a| Ret::V(set_long(e, a.get(0), a.i(1), a.get(2))));
    r.sync(U, "IsWindow", 1, |e, a| Ret::V(e.user.windows.contains_key(&a.get(0)) as u32));
    r.sync(U, "IsWindowVisible", 1, |e, a| Ret::V(e.user.windows.get(&a.get(0)).is_some_and(|w| w.visible) as u32));
    r.sync(U, "IsWindowEnabled", 1, |_, _| Ret::V(1));
    r.sync(U, "IsIconic", 1, |_, _| Ret::V(0));
    r.sync(U, "IsZoomed", 1, |_, _| Ret::V(0));
    r.sync(U, "SetFocus", 1, |e, a| {
        let old = e.user.focus;
        e.user.focus = a.get(0);
        Ret::V(old)
    });
    r.sync(U, "GetFocus", 0, |e, _| Ret::V(e.user.focus));
    r.sync(U, "SetActiveWindow", 1, |e, a| {
        let old = e.user.active;
        e.user.active = a.get(0);
        Ret::V(old)
    });
    r.sync(U, "GetActiveWindow", 0, |e, _| Ret::V(e.user.active));
    r.sync(U, "GetForegroundWindow", 0, |e, _| Ret::V(e.user.active));
    r.sync(U, "SetForegroundWindow", 1, |e, a| {
        activate_if_first(e, a.get(0));
        Ret::V(1)
    });
    r.sync(U, "SetCapture", 1, |e, a| {
        let old = e.user.capture;
        e.user.capture = a.get(0);
        Ret::V(old)
    });
    r.sync(U, "GetCapture", 0, |e, _| Ret::V(e.user.capture));
    r.sync(U, "ReleaseCapture", 0, |e, _| {
        e.user.capture = 0;
        Ret::V(1)
    });
    r.sync(U, "GetDesktopWindow", 0, |_, _| Ret::V(DESKTOP));
    r.sync(U, "SetWindowTextA", 2, |e, a| {
        let t = e.g.cstr(a.get(1));
        if let Some(w) = e.user.windows.get_mut(&a.get(0)) {
            w.title = t;
        }
        Ret::V(1)
    });
    r.sync(U, "GetWindowTextA", 3, |e, a| {
        let t = e.user.windows.get(&a.get(0)).map(|w| w.title.clone()).unwrap_or_default();
        Ret::V(e.g.put_cstr(a.get(1), &t, a.get(2)))
    });
    r.asynch(U, "EnumWindows", 2, |a| {
        boxed(async move {
            let hs: Vec<u32> = with(|e| e.user.windows.keys().copied().collect());
            for h in hs {
                if call_guest(a.get(0), vec![h, a.get(1)]).await == 0 {
                    break;
                }
            }
            Ret::V(1)
        })
    });
    r.sync(U, "WindowFromPoint", 2, |e, _| Ret::V(e.user.main_window().map_or(0, |w| w.hwnd)));
    r.sync(U, "InvalidateRect", 3, |e, a| {
        let h = a.get(0);
        for w in e.user.windows.values_mut() {
            if h == 0 || w.hwnd == h {
                w.invalid = true;
            }
        }
        Ret::V(1)
    });
    r.sync(U, "ValidateRect", 2, |e, a| {
        if let Some(w) = e.user.windows.get_mut(&a.get(0)) {
            w.invalid = false;
        }
        Ret::V(1)
    });
    r.sync(U, "BeginPaint", 2, |e, a| {
        if let Some(w) = e.user.windows.get_mut(&a.get(0)) {
            w.invalid = false;
        }
        let (_, _, w, h) = window_rect(e, a.get(0));
        let dc = super::gdi32::window_dc(e, a.get(0));
        let p = a.get(1);
        e.g.fill(p, 64, 0);
        e.g.w32(p, dc);
        write_rect(e, p + 8, 0, 0, w, h);
        Ret::V(dc)
    });
    r.sync(U, "EndPaint", 2, |_, _| Ret::V(1));
    r.sync(U, "GetDC", 1, |e, a| Ret::V(super::gdi32::window_dc(e, a.get(0))));
    r.sync(U, "ReleaseDC", 2, |_, _| Ret::V(1));
    r.sync(U, "FillRect", 3, |e, a| super::gdi32::fill_rect_brush(e, a.get(0), a.get(1), a.get(2)));
    r.sync(U, "DrawTextA", 5, |_, _| Ret::V(16));
    r.sync(U, "DrawTextExA", 6, |_, _| Ret::V(16));
    r.sync(U, "GetSystemMetrics", 1, |e, a| {
        let (sw, sh) = display(e);
        Ret::V(match a.get(0) {
            0 | 16 | 78 => sw,
            1 | 17 | 79 => sh,
            4 => 19,
            5 | 6 | 7 | 8 | 32 | 33 => 3,
            11 | 12 => 32,
            13 | 14 => 32,
            43 => 3, // SM_CMOUSEBUTTONS
            75 => 1, // SM_MOUSEWHEELPRESENT
            80 => 1, // SM_CMONITORS
            _ => 0,
        })
    });
    r.sync(U, "SystemParametersInfoA", 4, |e, a| {
        if a.get(0) == 0x30 && a.get(2) != 0 {
            let (sw, sh) = display(e);
            write_rect(e, a.get(2), 0, 0, sw as i32, sh as i32 - 40);
        } else if a.get(2) != 0 && matches!(a.get(0), 0x10 | 0x2000 | 0x3A | 0x2C) {
            e.g.w32(a.get(2), 0);
        }
        Ret::V(1)
    });
    r.sync(U, "GetSysColor", 1, |_, _| Ret::V(0x00C0_C0C0));
    r.sync(U, "GetSysColorBrush", 1, |_, a| Ret::V(0x0010_0000 + a.get(0)));
    r.sync(U, "LoadIconA", 2, |_, a| Ret::V(0x0003_0000 + (a.get(1) & 0xFFFF)));
    r.sync(U, "LoadCursorA", 2, |_, a| Ret::V(0x0004_0000 + (a.get(1) & 0xFFFF)));
    r.sync(U, "LoadImageA", 6, |_, _| Ret::V(0x0005_0001));
    r.sync(U, "CreateCursor", 7, |e, a| {
        let (w, h) = (a.get(3), a.get(4));
        if w == 0 || h == 0 || w > 256 || h > 256 {
            return Ret::V(0);
        }
        let rgba = cursor_from_planes(e, w, h, a.get(5), a.get(6));
        let handle = CURSOR_CREATED + e.user.cursor_images.len() as u32;
        e.user.cursor_images.insert(handle, CursorImage { w, h, hx: a.get(1).min(w - 1), hy: a.get(2).min(h - 1), rgba });
        Ret::V(handle)
    });
    r.sync(U, "DestroyCursor", 1, |_, _| Ret::V(1));
    r.sync(U, "SetCursor", 1, |e, a| Ret::V(set_cursor(e, a.get(0))));
    r.sync(U, "GetCursor", 0, |e, _| Ret::V(e.user.cursor_handle));
    r.sync(U, "ShowCursor", 1, |e, a| {
        e.user.cursor_show += if a.get(0) != 0 { 1 } else { -1 };
        e.user.cursor_gen = e.user.cursor_gen.wrapping_add(1);
        Ret::V(e.user.cursor_show as u32)
    });
    r.sync(U, "GetCursorPos", 1, |e, a| {
        let (x, y) = e.user.cursor;
        let (wx, wy, _, _) = e.user.main_window().map_or((0, 0, 0, 0), |w| (w.x, w.y, w.w, w.h));
        e.g.w32(a.get(0), (x + wx) as u32);
        e.g.w32(a.get(0) + 4, (y + wy) as u32);
        Ret::V(1)
    });
    // warping moves the cursor and, as on Windows, produces a mouse move
    // the cursor never leaves the game window: no WM_MOUSELEAVE to schedule
    r.sync(U, "TrackMouseEvent", 1, |_, _| Ret::V(1));
    // Hooks: games install a low-level keyboard hook during play to swallow
    // the Windows keys. The browser never delivers those keys, and input goes
    // to the window's messages, so a hook is accepted and never called.
    for name in ["SetWindowsHookExA", "SetWindowsHookExW"] {
        r.sync(U, name, 4, |e, a| {
            e.user.hooks += 1;
            e.log(&format!("SetWindowsHookEx(type {}) accepted (hooks are not called)", a.i(0)));
            Ret::V(0x000A_0000 + e.user.hooks)
        });
    }
    r.sync(U, "UnhookWindowsHookEx", 1, |_, _| Ret::V(1));
    r.sync(U, "CallNextHookEx", 4, |_, _| Ret::V(0));
    r.sync(U, "SetCursorPos", 2, |e, a| {
        let Some((hwnd, wx, wy)) = e.user.main_window().map(|w| (w.hwnd, w.x, w.y)) else { return Ret::V(1) };
        let (x, y) = (a.i(0) - wx, a.i(1) - wy);
        e.user.cursor = (x, y);
        post(e, hwnd, WM_MOUSEMOVE, 0, lparam_xy(x, y));
        Ret::V(1)
    });
    r.sync(U, "ClipCursor", 1, |_, _| Ret::V(1));
    r.sync(U, "GetAsyncKeyState", 1, |e, a| Ret::V(if e.user.keys[(a.get(0) & 0xFF) as usize] { 0x8000 } else { 0 }));
    r.sync(U, "GetKeyState", 1, |e, a| Ret::V(if e.user.keys[(a.get(0) & 0xFF) as usize] { 0xFFFF_8000 } else { 0 }));
    r.sync(U, "ChangeDisplaySettingsA", 2, |_, _| Ret::V(0));
    r.sync(U, "EnumDisplaySettingsA", 3, |e, a| {
        // the desktop first, then the smaller modes, in 32 and then 16 bits
        let sizes: Vec<(u32, u32)> = display_modes(e).into_iter().rev().collect();
        let modes: Vec<(u32, u32, u32)> = [32, 16].iter().flat_map(|&bpp| sizes.iter().map(move |&(w, h)| (w, h, bpp))).collect();
        let i = a.get(1);
        let current = || {
            let (w, h) = display(e);
            (w, h, if e.dd.fullscreen && e.dd.mode.2 == 16 { 16 } else { 32 })
        };
        let m = if i == 0xFFFF_FFFF || i == 0xFFFF_FFFE { Some(current()) } else { modes.get(i as usize).copied() };
        let Some((w, h, bpp)) = m else { return Ret::V(0) };
        let p = a.get(2);
        e.g.fill(p + 32, 124, 0);
        e.g.w16(p + 36, 156);
        e.g.w32(p + 104, bpp);
        e.g.w32(p + 108, w);
        e.g.w32(p + 112, h);
        e.g.w32(p + 120, 60);
        e.g.w32(p + 40, 0x5C_0000);
        Ret::V(1)
    });
    r.sync(U, "MessageBoxA", 4, |e, a| {
        super::kernel32::dump_dll_images(e);
        let text = e.g.cstr(a.get(1));
        let cap = e.g.cstr(a.get(2));
        e.log(&format!("MessageBox [{cap}]: {text}"));
        Ret::V(if a.get(3) & 0xF == 4 { 6 } else { 1 })
    });
    r.sync(U, "MessageBoxW", 4, |e, a| {
        let text = e.g.wstr(a.get(1));
        let cap = e.g.wstr(a.get(2));
        e.log(&format!("MessageBox [{cap}]: {text}"));
        Ret::V(1)
    });
    r.sync(U, "DialogBoxIndirectParamA", 5, |e, _| {
        e.log("DialogBoxIndirectParamA: dialogs are not supported, returning IDCANCEL");
        Ret::V(2)
    });
    r.sync(U, "EndDialog", 2, |_, _| Ret::V(1));
    r.sync(U, "GetDlgItem", 2, |_, _| Ret::V(0));
    r.sync(U, "IsDialogMessageA", 2, |_, _| Ret::V(0));
    r.sync(U, "CreateCaret", 4, |_, _| Ret::V(1));
    r.sync(U, "DestroyCaret", 0, |_, _| Ret::V(1));
    r.sync(U, "SetCaretPos", 2, |_, _| Ret::V(1));
    r.sync(U, "ShowCaret", 1, |_, _| Ret::V(1));
    r.sync(U, "HideCaret", 1, |_, _| Ret::V(1));
    r.sync(U, "OpenClipboard", 1, |_, _| Ret::V(0));
    r.sync(U, "CloseClipboard", 0, |_, _| Ret::V(1));
    r.sync(U, "EmptyClipboard", 0, |_, _| Ret::V(1));
    r.sync(U, "GetClipboardData", 1, |_, _| Ret::V(0));
    r.sync(U, "SetClipboardData", 2, |_, _| Ret::V(0));
    r.sync(U, "RegisterWindowMessageA", 1, |e, a| {
        let n = e.g.cstr(a.get(0));
        let len = e.user.reg_messages.len() as u32;
        Ret::V(*e.user.reg_messages.entry(n).or_insert(0xC100 + len))
    });
    r.cdecl(U, "wsprintfA", |e, a| {
        let s = format_printf(e, a.get(1), a.addr(2), false);
        Ret::V(e.g.put_cstr(a.get(0), &s, 1025))
    });
}

/// The screen as the game sees it: the display mode a fullscreen game
/// switched to (as on Windows, the screen metrics follow it), else the desktop.
pub fn display(e: &Emu) -> (u32, u32) {
    if e.dd.fullscreen && e.dd.mode.0 != 0 {
        (e.dd.mode.0, e.dd.mode.1)
    } else {
        e.user.screen
    }
}

/// Display modes a game can switch to, smallest first: the common sizes
/// that fit on the desktop (640x480 to 1024x768 always), and the desktop.
pub fn display_modes(e: &Emu) -> Vec<(u32, u32)> {
    const COMMON: [(u32, u32); 19] = [
        (640, 480), (800, 600), (1024, 768), (1152, 864), (1280, 720), (1280, 800), (1280, 960), (1280, 1024), (1366, 768), (1440, 900),
        (1600, 900), (1600, 1200), (1680, 1050), (1920, 1080), (1920, 1200), (2560, 1440), (2560, 1600), (3840, 2160), (3840, 2400),
    ];
    let (sw, sh) = e.user.screen;
    let mut m: Vec<(u32, u32)> = COMMON.iter().copied().filter(|&(w, h)| w <= 1024 && h <= 768 || w <= sw && h <= sh).collect();
    if !m.contains(&(sw, sh)) {
        m.push((sw, sh));
    }
    m.sort_by_key(|&(w, h)| (w as u64 * h as u64, w));
    m
}

fn window_rect(e: &Emu, h: u32) -> (i32, i32, i32, i32) {
    if h == DESKTOP || h == 0 {
        let (sw, sh) = display(e);
        return (0, 0, sw as i32, sh as i32);
    }
    e.user.windows.get(&h).map_or((0, 0, 0, 0), |w| (w.x, w.y, w.w, w.h))
}

fn write_rect(e: &Emu, p: u32, l: i32, t: i32, r: i32, b: i32) {
    e.g.w32(p, l as u32);
    e.g.w32(p + 4, t as u32);
    e.g.w32(p + 8, r as u32);
    e.g.w32(p + 12, b as u32);
}

fn get_long(e: &Emu, h: u32, idx: i32) -> u32 {
    let Some(w) = e.user.windows.get(&h) else { return 0 };
    match idx {
        -4 => w.wndproc,
        -16 => w.style,
        -20 => w.exstyle,
        -6 => w.hinstance,
        -8 => w.parent,
        _ => w.longs.get(&idx).copied().unwrap_or(0),
    }
}

fn set_long(e: &mut Emu, h: u32, idx: i32, v: u32) -> u32 {
    let old = get_long(e, h, idx);
    let Some(w) = e.user.windows.get_mut(&h) else { return 0 };
    match idx {
        -4 => w.wndproc = v,
        -16 => w.style = v,
        -20 => w.exstyle = v,
        _ => {
            w.longs.insert(idx, v);
        }
    }
    old
}

/// printf-style formatting with arguments read from guest memory at "args".
pub fn format_printf(e: &Emu, fmt_ptr: u32, mut args: u32, wide: bool) -> String {
    let fmt = if wide { e.g.wstr(fmt_ptr) } else { e.g.cstr(fmt_ptr) };
    let mut out = String::new();
    let mut it = fmt.chars().peekable();
    let mut next = || {
        let v = e.g.u32(args);
        args += 4;
        v
    };
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut flags = String::new();
        while let Some(&f) = it.peek() {
            if "-+ #0".contains(f) {
                flags.push(f);
                it.next();
            } else {
                break;
            }
        }
        let mut width = String::new();
        while let Some(&d) = it.peek() {
            if d.is_ascii_digit() || d == '*' {
                width.push(d);
                it.next();
            } else {
                break;
            }
        }
        let mut prec: Option<usize> = None;
        if it.peek() == Some(&'.') {
            it.next();
            let mut p = String::new();
            while let Some(&d) = it.peek() {
                if d.is_ascii_digit() {
                    p.push(d);
                    it.next();
                } else {
                    break;
                }
            }
            prec = p.parse().ok();
        }
        while matches!(it.peek(), Some('l') | Some('h') | Some('I') | Some('6') | Some('4')) {
            it.next();
        }
        let w: usize = if width == "*" { next() as usize } else { width.parse().unwrap_or(0) };
        let left = flags.contains('-');
        let zero = flags.contains('0') && !left;
        let body = match it.next() {
            Some('d') | Some('i') => (next() as i32).to_string(),
            Some('u') => next().to_string(),
            Some('x') => format!("{:x}", next()),
            Some('X') => format!("{:X}", next()),
            Some('c') => char::from_u32(next() & 0xFF).unwrap_or('?').to_string(),
            Some('s') => {
                let p = next();
                let s = if wide { e.g.wstr(p) } else { e.g.cstr(p) };
                match prec {
                    Some(n) => s.chars().take(n).collect(),
                    None => s,
                }
            }
            Some('S') => e.g.wstr(next()),
            Some('p') => format!("{:08X}", next()),
            Some('%') => "%".into(),
            Some(other) => format!("%{other}"),
            None => String::new(),
        };
        let pad = w.saturating_sub(body.chars().count());
        if left {
            out.push_str(&body);
            out.extend(std::iter::repeat_n(' ', pad));
        } else if zero {
            let (sign, digits) = if let Some(d) = body.strip_prefix('-') { ("-", d.to_string()) } else { ("", body.clone()) };
            out.push_str(sign);
            out.extend(std::iter::repeat_n('0', pad));
            out.push_str(&digits);
        } else {
            out.extend(std::iter::repeat_n(' ', pad));
            out.push_str(&body);
        }
    }
    out
}

/// SetWindowPos: the window procedure sees WM_WINDOWPOSCHANGING with a
/// WINDOWPOS it may edit (SDL keeps its window at the video mode size this
/// way), then WM_WINDOWPOSCHANGED.
async fn set_window_pos(a: Args) -> Ret {
    const SWP_NOSIZE: u32 = 0x1;
    const SWP_NOMOVE: u32 = 0x2;
    const SWP_SHOWWINDOW: u32 = 0x40;
    const SWP_HIDEWINDOW: u32 = 0x80;
    const SWP_NOSENDCHANGING: u32 = 0x400;
    let hwnd = a.get(0);
    // WINDOWPOS { hwnd, hwndInsertAfter, x, y, cx, cy, flags }
    let wp = with(|e| {
        if e.trace_api.contains("winpos") {
            e.log(&format!("SetWindowPos({hwnd:#x}, after {:#x}, {}, {}, {}x{}, flags {:#x})", a.get(1), a.i(2), a.i(3), a.i(4), a.i(5), a.get(6)));
        }
        let p = e.alloc(28);
        for i in 0..7 {
            e.g.w32(p + 4 * i, a.get(i as usize));
        }
        p
    });
    let known = with(|e| e.user.windows.contains_key(&hwnd));
    // a resize is limited to the window's tracking sizes (DefWindowProc asks
    // for them with WM_GETMINMAXINFO while handling WM_WINDOWPOSCHANGING)
    if known && a.get(6) & SWP_NOSIZE == 0 {
        // MINMAXINFO { ptReserved, ptMaxSize, ptMaxPosition, ptMinTrackSize, ptMaxTrackSize }
        let mmi = with(|e| {
            let p = e.alloc(40);
            let (sw, sh) = display(e);
            for (i, v) in [0, 0, sw, sh, 0, 0, 0, 0, sw + 16, sh + 16].iter().enumerate() {
                e.g.w32(p + 4 * i as u32, *v);
            }
            p
        });
        send_message(hwnd, 0x24, 0, mmi).await; // WM_GETMINMAXINFO
        with(|e| {
            let r = |i: u32| e.g.u32(mmi + 4 * i) as i32;
            let (min_w, min_h, max_w, max_h) = (r(6), r(7), r(8), r(9));
            let cx = (e.g.u32(wp + 16) as i32).max(min_w).min(max_w.max(min_w));
            let cy = (e.g.u32(wp + 20) as i32).max(min_h).min(max_h.max(min_h));
            e.g.w32(wp + 16, cx as u32);
            e.g.w32(wp + 20, cy as u32);
            e.heap.free(mmi);
        });
    }
    if known && a.get(6) & SWP_NOSENDCHANGING == 0 {
        send_message(hwnd, 0x46, 0, wp).await; // WM_WINDOWPOSCHANGING
    }
    let flags = with(|e| {
        let r = |i: u32| e.g.u32(wp + 4 * i);
        let (x, y, cx, cy, flags) = (r(2) as i32, r(3) as i32, r(4) as i32, r(5) as i32, r(6));
        if let Some(w) = e.user.windows.get_mut(&hwnd) {
            if flags & SWP_NOMOVE == 0 {
                (w.x, w.y) = (x, y);
            }
            if flags & SWP_NOSIZE == 0 {
                (w.w, w.h) = (cx, cy);
            }
            if flags & SWP_SHOWWINDOW != 0 {
                w.visible = true;
            }
            if flags & SWP_HIDEWINDOW != 0 {
                w.visible = false;
            }
        }
        // SWP_SHOWWINDOW on the first top-level window activates it (SDL
        // creates its window hidden and shows it this way)
        if flags & SWP_SHOWWINDOW != 0 {
            activate_if_first(e, hwnd);
        }
        flags
    });
    if known && flags & SWP_NOSENDCHANGING == 0 {
        send_message(hwnd, 0x47, 0, wp).await; // WM_WINDOWPOSCHANGED
    }
    with(|e| e.heap.free(wp));
    Ret::V(1)
}

// ---------------------------------------------------------------- cursor ---

/// Handles of system cursors: LoadCursor(NULL, IDC_x) = CURSOR_BASE + IDC_x.
const CURSOR_BASE: u32 = 0x0004_0000;
const CURSOR_ARROW: u32 = CURSOR_BASE + 32512;
/// CreateCursor handles start here.
const CURSOR_CREATED: u32 = 0x0004_1000;
const HTCLIENT: u32 = 1;

/// A cursor made with CreateCursor: w x h RGBA pixels, hot spot (hx, hy).
#[derive(Clone, Debug)]
pub struct CursorImage {
    pub w: u32,
    pub h: u32,
    pub hx: u32,
    pub hy: u32,
    pub rgba: Vec<u8>,
}

/// What the embedding should show as the pointer: a CSS cursor keyword
/// ("none" when the game hides it or draws its own), or a created cursor's image.
pub enum CursorLook<'a> {
    Css(&'static str),
    Image(u32, &'a CursorImage),
}

/// Windows hides the cursor while a game holds the mouse exclusively through
/// DirectInput (SDL games do, then draw their own).
pub fn cursor_look(e: &Emu) -> CursorLook<'_> {
    let u = &e.user;
    if u.cursor_show < 0 || u.cursor_handle == 0 || crate::dinput::mouse_exclusive(e) {
        return CursorLook::Css("none");
    }
    if let Some(img) = u.cursor_images.get(&u.cursor_handle) {
        return CursorLook::Image(u.cursor_handle, img);
    }
    CursorLook::Css(match u.cursor_handle.wrapping_sub(CURSOR_BASE) {
        32513 => "text",               // IDC_IBEAM
        32514 => "wait",               // IDC_WAIT
        32515 => "crosshair",          // IDC_CROSS
        32516 => "n-resize",           // IDC_UPARROW
        32642 => "nwse-resize",        // IDC_SIZENWSE
        32643 => "nesw-resize",        // IDC_SIZENESW
        32644 => "ew-resize",          // IDC_SIZEWE
        32645 => "ns-resize",          // IDC_SIZENS
        32646 => "move",               // IDC_SIZEALL
        32648 => "not-allowed",        // IDC_NO
        32649 => "pointer",            // IDC_HAND
        32650 => "progress",           // IDC_APPSTARTING
        32651 => "help",               // IDC_HELP
        _ => "default",
    })
}

fn set_cursor(e: &mut Emu, h: u32) -> u32 {
    let old = e.user.cursor_handle;
    if old != h {
        e.user.cursor_handle = h;
        e.user.cursor_gen = e.user.cursor_gen.wrapping_add(1);
    }
    old
}

/// CreateCursor's monochrome planes (rows padded to 16 bits) as RGBA: AND 1 /
/// XOR 0 is transparent, XOR 1 white, AND 0 / XOR 0 black; inverting pixels
/// (AND 1 / XOR 1) have no CSS equivalent and show black.
fn cursor_from_planes(e: &Emu, w: u32, h: u32, and: u32, xor: u32) -> Vec<u8> {
    let stride = w.div_ceil(16) * 2;
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let byte = y * stride + x / 8;
            let bit = 0x80 >> (x % 8);
            let a = e.g.u8(and + byte) & bit != 0;
            let xo = e.g.u8(xor + byte) & bit != 0;
            let o = ((y * w + x) * 4) as usize;
            let (v, alpha) = match (a, xo) {
                (true, false) => (0, 0),
                (false, true) => (255, 255),
                _ => (0, 255),
            };
            rgba[o..o + 4].copy_from_slice(&[v, v, v, alpha]);
        }
    }
    rgba
}
