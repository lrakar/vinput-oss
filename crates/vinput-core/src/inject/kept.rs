//! Typing into the window a dictation started in, after the user has gone
//! to another one.
//!
//! Windows lets only the window in front take typing from `SendInput`. A
//! window behind it can still be handed characters as messages, which most
//! programs read as they read the keyboard: everything built on the classic
//! controls of Windows (Notepad, `WordPad`, the boxes of most dialogs) and
//! most programs that draw their own (browsers, Electron apps, Office).
//! Programs of the newer frameworks of Windows (the Store apps, Windows
//! Terminal) take characters only from the keyboard. What is meant for one
//! of them waits, and is typed the moment the user is back in its window.
#![allow(unsafe_code)]

use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GUITHREADINFO, GetAncestor, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
    GetWindowThreadProcessId, IsWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_CHAR, WM_KEYDOWN,
    WM_KEYUP,
};

use super::keys::Key;

/// What `EM_REPLACESEL` is: the message that puts text in place of the
/// selection of an edit control, as one step that Undo takes back.
const EM_REPLACESEL: u32 = 0x00C2;

/// How long text that waits for its window is kept once the dictation is
/// over: after that it is not typed anywhere.
const WAITS_FOR: Duration = Duration::from_secs(30 * 60);

/// How often a wait looks whether the user is back.
const LOOKS_EVERY: Duration = Duration::from_millis(50);

/// The window classes of the frameworks whose programs take no characters
/// as messages, by the name the window with the focus has.
const KEYBOARD_ONLY: [&str; 4] = [
    "Windows.UI.Core.CoreWindow",
    "Windows.UI.Input.InputSite.WindowClass",
    "ApplicationFrameInputSinkWindow",
    "CASCADIA_HOSTING_WINDOW_CLASS",
];

/// The window classes of the edit controls of Windows, which take text as
/// one piece with [`EM_REPLACESEL`].
const EDIT_CONTROLS: [&str; 5] = [
    "Edit",
    "RichEdit20W",
    "RICHEDIT50W",
    "RichEditD2DPT",
    "RichEdit60W",
];

/// Whether a window of `class` takes characters only from the keyboard.
pub(super) fn keyboard_only(class: &str) -> bool {
    KEYBOARD_ONLY.contains(&class)
}

/// Whether a window of `class` is an edit control of Windows.
pub(super) fn edit_control(class: &str) -> bool {
    EDIT_CONTROLS
        .iter()
        .any(|known| class.eq_ignore_ascii_case(known))
}

/// How the text of a window behind the one in front reaches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reach {
    /// As messages, which it reads as it reads the keyboard.
    Messages,
    /// Not until the user is back in it.
    OnReturn,
}

/// The window a dictation is typed into, and the control in it that had the
/// focus, as they were when the dictation started.
#[derive(Debug, Clone, Copy)]
pub(super) struct Field {
    /// The top-level window, which is the one in front while the user is
    /// in it.
    top: HWND,
    /// The control in it that the typing goes to.
    focus: HWND,
    /// The thread both belong to.
    thread: u32,
    /// How text reaches it while another window is in front.
    reach: Reach,
    /// Whether the control is an edit control of Windows.
    edit: bool,
}

// SAFETY: the handles are numbers Windows hands out, used only as arguments
// to calls that check them; a window that is gone makes those calls fail.
unsafe impl Send for Field {}

impl Field {
    /// The window in front and the control in it that has the focus;
    /// `None` when no window is in front.
    pub(super) fn in_front() -> Option<Self> {
        // SAFETY: a plain call that reads which window is in the foreground.
        let top = unsafe { GetForegroundWindow() };
        if top.is_null() {
            return None;
        }
        Some(Self::of(top))
    }

    /// The window `top` and the control in it that has the focus.
    fn of(top: HWND) -> Self {
        // SAFETY: a plain call on a handle; no out parameter is asked for.
        let thread = unsafe { GetWindowThreadProcessId(top, std::ptr::null_mut()) };
        let focus = focus_of(thread).unwrap_or(top);
        let class = class_of(focus);
        let reach = if keyboard_only(&class) || keyboard_only(&class_of(top)) {
            Reach::OnReturn
        } else {
            Reach::Messages
        };
        Self {
            top,
            focus,
            thread,
            reach,
            edit: edit_control(&class),
        }
    }

    /// Whether the user is in this window.
    pub(super) fn in_front_now(&self) -> bool {
        // SAFETY: a plain call that reads which window is in the foreground.
        let front = unsafe { GetForegroundWindow() };
        // A dialog or menu of the window's own counts as the window.
        // SAFETY: plain calls on a handle that may be null or gone, which
        // they answer with null.
        front == self.top || unsafe { GetAncestor(front, GA_ROOT) } == self.top
    }

    /// Whether the window is still open.
    pub(super) fn open(&self) -> bool {
        // SAFETY: a plain call that checks a handle.
        unsafe { IsWindow(self.focus) != 0 && IsWindow(self.top) != 0 }
    }

    /// How text reaches the window while another is in front.
    pub(super) fn reach(&self) -> Reach {
        self.reach
    }

    /// Whether the focus in the window has gone to another control since
    /// the dictation started. A window that is not in front often names no
    /// control: that is taken to be the one it had.
    pub(super) fn focus_moved(&self) -> bool {
        focus_of(self.thread).is_some_and(|focus| focus != self.focus)
    }

    /// Types `keys` into the control with messages, after pressing
    /// Backspace `erase` times. Says whether the window took them all.
    pub(super) fn post(&self, erase: usize, keys: &[Key]) -> bool {
        let mut taken = true;
        for _ in 0..erase {
            taken &= self.press(VK_BACK, BACK_SCAN);
        }
        for &key in keys {
            if !taken {
                break;
            }
            taken &= match key {
                // A program that reacts to the press itself (a chat that
                // sends on Enter) sees it.
                Key::Enter => self.press(VK_RETURN, ENTER_SCAN),
                Key::Tab => self.press(VK_TAB, TAB_SCAN),
                Key::Unicode(unit) => self.send(WM_CHAR, WPARAM::from(unit), 1),
            };
        }
        taken
    }

    /// Hands the control one message and waits until it has been handled,
    /// so that the messages come through in the order they were sent. A
    /// key press posted instead would have its character made by the
    /// program's message loop and put behind everything posted after it.
    fn send(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        let mut result = 0;
        // SAFETY: plain value arguments to a handle that may be gone, which
        // the call answers with failure; `result` is a live `usize`.
        unsafe {
            SendMessageTimeoutW(
                self.focus,
                message,
                wparam,
                lparam,
                SMTO_ABORTIFHUNG,
                2000,
                &raw mut result,
            ) != 0
        }
    }

    /// Puts `text` in place of the selection of an edit control in one step,
    /// line breaks included; says whether it could. Only an edit control
    /// of Windows is asked, which never sends anything on Enter.
    pub(super) fn replace_selection(&self, text: &str) -> bool {
        if !self.edit {
            return false;
        }
        let wide: Vec<u16> = text
            .replace("\r\n", "\n")
            .replace('\n', "\r\n")
            .encode_utf16()
            .chain([0])
            .collect();
        let mut result = 0;
        // SAFETY: `wide` is a live, null-terminated buffer for the length
        // of the call, which copies it before it returns or times out, and
        // `result` a live `usize` it writes to.
        let sent = unsafe {
            SendMessageTimeoutW(
                self.focus,
                EM_REPLACESEL,
                1,
                wide.as_ptr() as LPARAM,
                SMTO_ABORTIFHUNG,
                2000,
                &raw mut result,
            )
        };
        sent != 0
    }

    /// Presses a key, down, its character and up, with the scan code a
    /// keyboard sends along. The control characters of these keys are the
    /// codes of the keys themselves.
    fn press(&self, vk: u16, scan: u16) -> bool {
        let down: LPARAM = 1 | (LPARAM::from(i16::try_from(scan).unwrap_or(0)) << 16);
        let up = down | (1 << 30) | (1 << 31);
        self.send(WM_KEYDOWN, WPARAM::from(vk), down)
            && self.send(WM_CHAR, WPARAM::from(vk), down)
            && self.send(WM_KEYUP, WPARAM::from(vk), up)
    }

    /// Waits, on a thread of its own, for the user to come back to this
    /// window, and then calls `type_it`. Gives up when the window closes or
    /// after [`WAITS_FOR`].
    pub(super) fn when_back(self, type_it: impl FnOnce() + Send + 'static) {
        let waiting = thread::Builder::new()
            .name("vinput-waits-for-window".into())
            .spawn(move || {
                let since = Instant::now();
                while self.open() && since.elapsed() < WAITS_FOR {
                    if self.in_front_now() {
                        type_it();
                        return;
                    }
                    thread::sleep(LOOKS_EVERY);
                }
            });
        if waiting.is_err() {
            crate::log::write("the text that waits for its window could not be kept");
        }
    }
}

const VK_BACK: u16 = 0x08;
const VK_TAB: u16 = 0x09;
const VK_RETURN: u16 = 0x0D;
const BACK_SCAN: u16 = 0x0E;
const TAB_SCAN: u16 = 0x0F;
const ENTER_SCAN: u16 = 0x1C;

/// The control that has the focus on `thread`, if it names one.
fn focus_of(thread: u32) -> Option<HWND> {
    let mut info = GUITHREADINFO {
        cbSize: u32::try_from(size_of::<GUITHREADINFO>()).unwrap_or(0),
        // SAFETY: GUITHREADINFO is plain data, valid all zeros.
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: `info` is a live GUITHREADINFO whose size is set, as asked.
    let ok = unsafe { GetGUIThreadInfo(thread, &raw mut info) } != 0;
    (ok && !info.hwndFocus.is_null()).then_some(info.hwndFocus)
}

/// The class name of `window`; empty for a window that is gone.
fn class_of(window: HWND) -> String {
    let mut name = [0u16; 128];
    // SAFETY: `name` is a live buffer of the length given.
    let len = unsafe { GetClassNameW(window, name.as_mut_ptr(), 128) };
    let len = usize::try_from(len).unwrap_or(0).min(name.len());
    String::from_utf16_lossy(&name[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_apps_and_terminal_are_typed_into_once_the_user_is_back() {
        assert!(keyboard_only("Windows.UI.Core.CoreWindow"));
        assert!(keyboard_only("CASCADIA_HOSTING_WINDOW_CLASS"));
        assert!(!keyboard_only("Edit"));
        assert!(!keyboard_only("Chrome_WidgetWin_1"));
        assert!(!keyboard_only("Notepad"));
    }

    #[test]
    fn the_edit_controls_of_windows_are_known_by_their_class() {
        assert!(edit_control("Edit") && edit_control("RichEditD2DPT"));
        assert!(edit_control("RICHEDIT50W") && edit_control("richedit50w"));
        assert!(!edit_control("Chrome_RenderWidgetHostHWND"));
    }

    /// A window of this test's own that is never in front, as the one a
    /// dictation started in is once the user has moved on. It lives on a
    /// thread of its own that reads its messages as a program does, so
    /// that what is handed to it goes through a message queue that is not
    /// the test's.
    struct Behind {
        window: HWND,
        thread: u32,
        reads: Option<thread::JoinHandle<()>>,
    }

    impl Behind {
        fn edit() -> Self {
            use std::sync::mpsc;
            use windows_sys::Win32::System::Threading::GetCurrentThreadId;
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DispatchMessageW, ES_MULTILINE, GetMessageW, MSG,
                TranslateMessage, WS_OVERLAPPEDWINDOW,
            };
            let (made, take) = mpsc::channel();
            let reads = thread::spawn(move || {
                let class: Vec<u16> = "EDIT".encode_utf16().chain([0]).collect();
                // SAFETY: `class` is a live, null-terminated name of a class
                // Windows has; the window is hidden and closed on drop.
                let window = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        std::ptr::null(),
                        WS_OVERLAPPEDWINDOW | ES_MULTILINE.cast_unsigned(),
                        0,
                        0,
                        300,
                        200,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    )
                };
                // SAFETY: a plain call that reads the id of this thread.
                let thread = unsafe { GetCurrentThreadId() };
                made.send((window as isize, thread)).ok();
                // SAFETY: `msg` is a live MSG the calls write to and read.
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&raw mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        TranslateMessage(&raw const msg);
                        DispatchMessageW(&raw const msg);
                    }
                }
            });
            let answer = take.recv();
            assert!(answer.is_ok(), "the window's thread answers");
            let (window, thread) = answer.unwrap_or_default();
            assert!(window != 0);
            Self {
                window: window as HWND,
                thread,
                reads: Some(reads),
            }
        }

        fn text(&self) -> String {
            use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowTextW;
            let mut text = [0u16; 256];
            // SAFETY: `text` is a live buffer of the length given.
            let len = unsafe { GetWindowTextW(self.window, text.as_mut_ptr(), 256) };
            String::from_utf16_lossy(&text[..usize::try_from(len).unwrap_or(0)])
        }
    }

    impl Drop for Behind {
        fn drop(&mut self) {
            use windows_sys::Win32::UI::WindowsAndMessaging::{
                PostMessageW, PostThreadMessageW, WM_CLOSE, WM_QUIT,
            };
            // SAFETY: plain calls with value arguments; the window closes
            // itself on its own thread, which then ends.
            unsafe {
                PostMessageW(self.window, WM_CLOSE, 0, 0);
                PostThreadMessageW(self.thread, WM_QUIT, 0, 0);
            }
            if let Some(reads) = self.reads.take() {
                reads.join().ok();
            }
        }
    }

    #[test]
    fn a_window_behind_is_typed_into_with_messages() {
        let window = Behind::edit();
        let field = Field::of(window.window);
        assert_eq!(field.reach(), Reach::Messages);
        assert!(field.edit && field.open() && !field.in_front_now());
        let keys = super::super::keys::encode("Hellp x");
        assert!(field.post(0, &keys));
        assert_eq!(window.text(), "Hellp x");
        // Taken back with Backspace and typed over, and a line break.
        let keys = super::super::keys::encode("o 🎙\nNext");
        assert!(field.post(3, &keys));
        assert_eq!(window.text(), "Hello 🎙\r\nNext");
        // An edit control takes text of several lines in one piece.
        assert!(field.replace_selection("\nA\nB"));
        assert_eq!(window.text(), "Hello 🎙\r\nNext\r\nA\r\nB");
    }

    #[test]
    fn a_closed_window_is_known_to_be_closed() {
        let window = Behind::edit();
        let field = Field::of(window.window);
        drop(window);
        assert!(!field.open());
        assert!(!field.post(0, &[Key::Unicode(u16::from(b'a'))]));
    }
}
