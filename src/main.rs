use std::ffi::OsString;

fn main() {
    mmrc::sys::init();
    mmrc::set_build(mmrc::build_info!());
    // Integration tests only: refuse to run with state paths outside the test's temp roots.
    #[cfg(feature = "test-hooks")]
    mmrc::daemon::hooks::guard_test_roots();
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let argv: Vec<OsString> = args.collect();
    // A build script's native trampoline, run by cargo under the script's name.
    if let Some(code) = mmrc::trampoline::by_name(&argv0, &argv) {
        std::process::exit(code);
    }
    // cargo's `build.rustc`: the link `~/.mmrc/libexec/rustc`.
    if mmrc::rustc_entry::by_name(&argv0) {
        std::process::exit(mmrc::rustc_entry::main(&argv));
    }
    // Run under another name: `mmrc-rustdoc`, the `cargo` shim.
    if let Some(code) = mmrc::cli::by_name(&argv0, &argv) {
        std::process::exit(code);
    }
    let code = match argv.first().and_then(|a| a.to_str()) {
        // `mmrc` alone.
        _ if argv.is_empty() => mmrc::cli::main(vec!["help".into()]),
        Some(a) if mmrc::cli::is_subcommand(a) => {
            load_frameworks(a);
            mmrc::cli::main(argv)
        }
        _ => mmrc::wrapper::main(argv),
    };
    std::process::exit(code);
}

/// Load the framework whose classes `subcommand` uses. The build leaves loading a framework to
/// the first call of a function of its (`delay_frameworks` in `build.rs`), and until then its
/// classes, which are looked up by name, are not found.
fn load_frameworks(subcommand: &str) {
    #[cfg(target_os = "macos")]
    {
        let framework = match subcommand {
            // `NSProcessInfo` (low power mode).
            "daemon" => c"/System/Library/Frameworks/Foundation.framework/Foundation",
            "menubar" => c"/System/Library/Frameworks/AppKit.framework/AppKit",
            _ => return,
        };
        // SAFETY: a system framework, by a NUL-terminated path; it is never closed.
        unsafe { libc::dlopen(framework.as_ptr(), libc::RTLD_LAZY) };
    }
    #[cfg(not(target_os = "macos"))]
    let _ = subcommand;
}
