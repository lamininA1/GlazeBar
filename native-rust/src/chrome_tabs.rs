//! Close Chrome tabs on double-click via UI Automation in a background worker.
use std::{
    mem::size_of,
    sync::mpsc::{self, SyncSender},
    thread,
};
use windows::Win32::{
    Foundation::POINT as WinPoint,
    System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize},
    UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, UIA_ButtonControlTypeId,
        UIA_DocumentControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
        UIA_ToolBarControlTypeId, UIA_WindowControlTypeId,
    },
};
use windows_sys::Win32::{
    Foundation::*,
    System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
    UI::{
        Input::KeyboardAndMouse::{
            INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEINPUT,
            SendInput,
        },
        WindowsAndMessaging::{
            GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, GetWindowThreadProcessId,
            WindowFromPoint,
        },
    },
};

#[derive(Clone, Copy)]
struct Click {
    pt: POINT,
    time: u32,
}

#[derive(Default)]
pub struct DoubleClickTracker {
    first_down: Option<Click>,
    pending_up: Option<Click>,
}

impl DoubleClickTracker {
    pub fn reset(&mut self) {
        self.first_down = None;
        self.pending_up = None;
    }

    pub fn on_left_down(
        &mut self,
        pt: POINT,
        time: u32,
        max_ms: u32,
        max_dx: i32,
        max_dy: i32,
        modifiers_held: bool,
    ) {
        if modifiers_held {
            self.reset();
            return;
        }
        self.pending_up = None;
        if let Some(prev) = self.first_down {
            let elapsed = time.wrapping_sub(prev.time);
            if elapsed <= max_ms && within(pt, prev.pt, max_dx.max(4), max_dy.max(4)) {
                self.first_down = None;
                self.pending_up = Some(Click { pt, time });
                return;
            }
        }
        self.first_down = Some(Click { pt, time });
    }

    pub fn on_left_up(
        &mut self,
        pt: POINT,
        time: u32,
        max_ms: u32,
        max_dx: i32,
        max_dy: i32,
        modifiers_held: bool,
    ) -> Option<POINT> {
        let pending = self.pending_up.take()?;
        if modifiers_held {
            return None;
        }
        let elapsed = time.wrapping_sub(pending.time);
        if elapsed <= max_ms && within(pt, pending.pt, max_dx.max(8), max_dy.max(8)) {
            Some(pt)
        } else {
            None
        }
    }
}

fn within(a: POINT, b: POINT, dx: i32, dy: i32) -> bool {
    (a.x - b.x).abs() <= dx && (a.y - b.y).abs() <= dy
}

fn is_chrome_exe(path: &str) -> bool {
    path.rsplit(['\\', '/'])
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("chrome.exe"))
}

fn chrome_window_pid(pt: POINT) -> Option<u32> {
    unsafe {
        let hwnd = WindowFromPoint(pt);
        if hwnd.is_null() {
            return None;
        }
        let root = GetAncestor(hwnd, GA_ROOT);
        let target = if root.is_null() { hwnd } else { root };
        let mut class = [0u16; 128];
        let clen = GetClassNameW(target, class.as_mut_ptr(), class.len() as i32);
        if clen <= 0 {
            return None;
        }
        let class_name = String::from_utf16_lossy(&class[..clen as usize]);
        if class_name != "Chrome_WidgetWin_1" {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(target, &mut pid);
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 32768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        if ok == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        is_chrome_exe(&path).then_some(pid)
    }
}

fn is_chrome_tab(uia: &IUIAutomation, pt: POINT, chrome_pid: u32) -> bool {
    unsafe {
        let Ok(elem) = uia.ElementFromPoint(WinPoint { x: pt.x, y: pt.y }) else {
            return false;
        };
        if elem.CurrentProcessId().ok() != Some(chrome_pid as i32) {
            return false;
        }
        let Ok(walker) = uia.ControlViewWalker() else {
            return false;
        };
        let Some(tab_item) = find_tab_item(&walker, elem) else {
            return false;
        };
        has_tab_strip_without_document(&walker, tab_item)
    }
}

unsafe fn find_tab_item(
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    start: IUIAutomationElement,
) -> Option<IUIAutomationElement> {
    let mut current = start;
    for _ in 0..=3 {
        let ct = unsafe { current.CurrentControlType().ok()? };
        if ct == UIA_ButtonControlTypeId {
            // Exclude tab close ("x"), mute, new-tab ("+"), and caption buttons.
            return None;
        }
        if ct == UIA_TabItemControlTypeId {
            return Some(current);
        }
        if ct == UIA_DocumentControlTypeId
            || ct == UIA_WindowControlTypeId
            || ct == UIA_ToolBarControlTypeId
        {
            return None;
        }
        current = unsafe { walker.GetParentElement(&current).ok()? };
    }
    None
}

unsafe fn has_tab_strip_without_document(
    walker: &windows::Win32::UI::Accessibility::IUIAutomationTreeWalker,
    tab_item: IUIAutomationElement,
) -> bool {
    let mut saw_tab_strip = false;
    let mut current = tab_item;
    for _ in 0..12 {
        let Ok(parent) = (unsafe { walker.GetParentElement(&current) }) else {
            break;
        };
        let Ok(ct) = (unsafe { parent.CurrentControlType() }) else {
            break;
        };
        if ct == UIA_DocumentControlTypeId {
            // ARIA role="tab" inside a web page, not a browser tab.
            return false;
        }
        if ct == UIA_TabControlTypeId {
            saw_tab_strip = true;
        }
        current = parent;
    }
    saw_tab_strip
}

fn send_middle_click(expected_pt: POINT) {
    unsafe {
        let mut now = POINT { x: 0, y: 0 };
        if GetCursorPos(&mut now) == 0 || !within(now, expected_pt, 12, 12) {
            return;
        }
        let make = |flags| INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let inputs = [make(MOUSEEVENTF_MIDDLEDOWN), make(MOUSEEVENTF_MIDDLEUP)];
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
    }
}

pub struct Worker {
    tx: SyncSender<POINT>,
}

impl Worker {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::sync_channel::<POINT>(4);
        let _ = thread::Builder::new()
            .name("chrome-tab-closer".into())
            .spawn(move || unsafe {
                let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                let uia: Option<IUIAutomation> =
                    CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
                while let Ok(pt) = rx.recv() {
                    let Some(pid) = chrome_window_pid(pt) else {
                        continue;
                    };
                    let Some(uia) = uia.as_ref() else {
                        continue;
                    };
                    if is_chrome_tab(uia, pt, pid) {
                        send_middle_click(pt);
                    }
                }
                if com_ok {
                    CoUninitialize();
                }
            });
        Self { tx }
    }

    pub fn handle(&self, pt: POINT) {
        let _ = self.tx.try_send(pt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(x: i32, y: i32) -> POINT {
        POINT { x, y }
    }

    #[test]
    fn double_click_fires_once_on_release_and_ignores_triple_click() {
        let mut t = DoubleClickTracker::default();
        t.on_left_down(pt(100, 20), 1000, 500, 4, 4, false);
        assert!(t.on_left_up(pt(100, 20), 1050, 500, 4, 4, false).is_none());
        t.on_left_down(pt(102, 21), 1200, 500, 4, 4, false);
        assert!(t.on_left_up(pt(102, 21), 1250, 500, 4, 4, false).is_some());
        // Third click must start a fresh pair, not fire immediately.
        t.on_left_down(pt(102, 21), 1350, 500, 4, 4, false);
        assert!(t.on_left_up(pt(102, 21), 1400, 500, 4, 4, false).is_none());
    }

    #[test]
    fn double_click_ignores_modifiers_drags_and_slow_clicks() {
        let mut t = DoubleClickTracker::default();
        // Modifier held cancels
        t.on_left_down(pt(100, 20), 1000, 500, 4, 4, false);
        t.on_left_down(pt(100, 20), 1100, 500, 4, 4, true);
        assert!(t.on_left_up(pt(100, 20), 1150, 500, 4, 4, false).is_none());
        // Drag on second click cancels
        t.on_left_down(pt(100, 20), 2000, 500, 4, 4, false);
        t.on_left_down(pt(100, 20), 2150, 500, 4, 4, false);
        assert!(t.on_left_up(pt(140, 20), 2200, 500, 4, 4, false).is_none());
        // Too slow
        t.on_left_down(pt(100, 20), 3000, 500, 4, 4, false);
        t.on_left_down(pt(100, 20), 3600, 500, 4, 4, false);
        assert!(t.on_left_up(pt(100, 20), 3650, 500, 4, 4, false).is_none());
    }

    #[test]
    fn chrome_exe_matching_is_exact_and_case_insensitive() {
        assert!(is_chrome_exe(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        assert!(is_chrome_exe(r"C:\Test\CHROME.EXE"));
        assert!(!is_chrome_exe(
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
        ));
        assert!(!is_chrome_exe(r"C:\Apps\mychrome.exe"));
    }
}
