//! Disable echo on the same terminal that supplies the wizard's input.
use std::sync::atomic::{AtomicBool, Ordering};

// A Ctrl-C handler can exit the process before the guard is dropped. Only
// restore echo if we changed it, including when the caller is a Python script.
static RESTORE_ECHO: AtomicBool = AtomicBool::new(false);

pub(crate) struct HiddenInput;

impl HiddenInput {
    pub(crate) fn begin() -> Result<Self, crate::Failure> {
        if set_echo(false) {
            Ok(Self)
        } else {
            restore_echo();
            Err(crate::usage("无法关闭终端回显，请使用口令文件"))
        }
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        restore_echo();
    }
}

pub(crate) fn restore_echo() {
    if RESTORE_ECHO.load(Ordering::SeqCst) && set_echo(true) {
        RESTORE_ECHO.store(false, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn set_echo(enabled: bool) -> bool {
    // tcgetattr and tcsetattr are async-signal-safe. Keep this path allocation-free.
    let mut mode = std::mem::MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, mode.as_mut_ptr()) } != 0 {
        return false;
    }
    let mut mode = unsafe { mode.assume_init() };
    if enabled {
        mode.c_lflag |= libc::ECHO;
    } else if mode.c_lflag & libc::ECHO == 0 {
        return true;
    } else {
        RESTORE_ECHO.store(true, Ordering::SeqCst);
        mode.c_lflag &= !libc::ECHO;
    }
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &mode) == 0 }
}

#[cfg(windows)]
fn set_echo(enabled: bool) -> bool {
    use std::ffi::c_void;
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleMode(handle: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(handle: *mut c_void, mode: u32) -> i32;
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }

    extern "system" fn interrupt(_: u32) -> i32 {
        restore_echo();
        0 // Let the caller's handler process the control event.
    }

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    let mut mode = 0;
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return false;
    }
    if enabled {
        mode |= ENABLE_ECHO_INPUT;
        unsafe { SetConsoleCtrlHandler(interrupt, 0) };
    } else if mode & ENABLE_ECHO_INPUT == 0 {
        return true;
    } else {
        if unsafe { SetConsoleCtrlHandler(interrupt, 1) } == 0 {
            return false;
        }
        RESTORE_ECHO.store(true, Ordering::SeqCst);
        mode &= !ENABLE_ECHO_INPUT;
    }
    unsafe { SetConsoleMode(handle, mode) != 0 }
}

#[cfg(not(any(unix, windows)))]
fn set_echo(_: bool) -> bool {
    false
}
