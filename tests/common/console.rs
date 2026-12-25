//! Ctrl-C and Ctrl-Break on a console of a program's own: what a user's terminal sends every
//! process on it.

use std::process::Command;

/// Give `c`, and what it starts, a console of its own (with no window) and the default
/// handling of Ctrl-C.
pub fn own(c: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    // A process started with Ctrl-C ignored passes that on to its children.
    // SAFETY: clears this process's own flag.
    unsafe { SetConsoleCtrlHandler(None, 0) };
    c.creation_flags(CREATE_NO_WINDOW);
}

#[derive(Clone, Copy)]
pub enum Key {
    CtrlC = 0,
    CtrlBreak = 1,
}

/// Press `key` on the console of process `pid` (see [`own`]). A process is on one console at a
/// time, so a program of its own does it.
pub fn press(pid: u32, key: Key) {
    const PRESS: &str = r#"#[link(name = "kernel32")]
extern "system" {
    fn FreeConsole() -> i32;
    fn AttachConsole(pid: u32) -> i32;
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
}
unsafe extern "system" fn ignore(_: u32) -> i32 {
    1
}
fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<u32>().unwrap());
    let (pid, key) = (args.next().unwrap(), args.next().unwrap());
    unsafe {
        FreeConsole();
        let code = |ok: i32, n: i32| {
            if ok == 0 {
                std::process::exit(n);
            }
        };
        code(AttachConsole(pid), 2);
        code(SetConsoleCtrlHandler(Some(ignore), 1), 3);
        code(GenerateConsoleCtrlEvent(key, 0), 4);
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
}
"#;
    let st = Command::new(super::program::compiled(PRESS))
        .args([pid.to_string(), (key as u32).to_string()])
        .status()
        .unwrap();
    assert!(st.success(), "pressing a key on the console of {pid}: {st}");
}
