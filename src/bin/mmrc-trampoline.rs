//! `mmrc-trampoline`: a build script's native trampoline on macOS and Linux, small on
//! purpose. mmrc clones it to the path of every build script it puts
//! under admission and marks the clone with its own path; cargo runs the clone, which runs
//! `<that mmrc> <real build script> <args>`, or the real one directly when that mmrc
//! is gone. std and libc only: see `src/trampoline/native.rs`. Not meant to be run by hand.

#[allow(dead_code)]
#[path = "../trampoline/native.rs"]
mod native;

fn main() {
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let rest: Vec<std::ffi::OsString> = args.collect();
    std::process::exit(native::run(&argv0, &rest));
}
