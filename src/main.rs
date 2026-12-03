#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::error::Error;

#[cfg(target_os = "windows")]
use windows::Win32::System::Console::{STD_ERROR_HANDLE, STD_HANDLE, STD_OUTPUT_HANDLE};
use winit::event_loop::EventLoop;

fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    configure_packaged_media()?;
    let mut args = std::env::args_os().skip(1);
    if let Some(arg) = args.next() {
        if arg == "--version" && args.next().is_none() {
            #[cfg(target_os = "windows")]
            attach_parent_console(STD_OUTPUT_HANDLE);
            let version = option_env!("SOFTSCREEN_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
            println!("softscreen {version}");
            return Ok(());
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        if arg == "--check-media" && args.next().is_none() {
            #[cfg(target_os = "windows")]
            attach_parent_console(STD_OUTPUT_HANDLE);
            return softscreen::check_media().map_err(|error| error as Box<dyn Error>);
        }
        #[cfg(target_os = "windows")]
        attach_parent_console(STD_ERROR_HANDLE);
        return Err("expected no arguments or --version".into());
    }

    softscreen::run(EventLoop::with_user_event().build()?)
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn configure_packaged_media() -> std::io::Result<()> {
    use std::env;

    let exe = env::current_exe()?;
    #[cfg(target_os = "macos")]
    let exe = exe.canonicalize()?;
    let root = exe.parent().unwrap();
    #[cfg(target_os = "windows")]
    let (plugins, scanner, cache) = {
        if !root.join("gstreamer-1.0-0.dll").is_file() {
            return Ok(());
        }
        let cache = env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        (
            root.join("plugins"),
            root.join("gst-plugin-scanner.exe"),
            cache,
        )
    };
    #[cfg(target_os = "macos")]
    let (plugins, scanner, cache) = {
        if !root.ends_with("Contents/MacOS") {
            return Ok(());
        }
        let contents = root.parent().unwrap();
        let plugins = env::join_paths([contents.join("PlugIns")]).map_err(|_| {
            std::io::Error::other("GStreamer cannot use an app path containing a colon")
        })?;
        (
            plugins,
            contents.join("Helpers/gst-plugin-scanner"),
            dirs::cache_dir().unwrap_or_else(env::temp_dir),
        )
    };
    // main calls this before GStreamer initialization or starting any threads.
    unsafe {
        env::remove_var("GST_PLUGIN_PATH");
        env::remove_var("GST_PLUGIN_PATH_1_0");
        env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", plugins);
        env::set_var("GST_PLUGIN_SCANNER_1_0", scanner);
        #[cfg(target_os = "macos")]
        env::set_var("GST_REGISTRY_FORK", "yes");
        env::set_var(
            "GST_REGISTRY_1_0",
            cache.join("Softscreen/gstreamer-registry.bin"),
        );
        env::set_var("GST_REGISTRY_UPDATE", "yes");
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn attach_parent_console(output: STD_HANDLE) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{FILE_TYPE_UNKNOWN, GetFileType};
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, CONSOLE_MODE, GetConsoleMode, GetStdHandle,
        STD_INPUT_HANDLE, SetStdHandle,
    };

    let handles = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|standard| {
        let handle = unsafe { GetStdHandle(standard) }
            .ok()
            .filter(|&handle| unsafe {
                GetFileType(handle) != FILE_TYPE_UNKNOWN
                    && GetConsoleMode(handle, &mut CONSOLE_MODE::default()).is_err()
            });
        (standard, handle)
    });
    if handles
        .iter()
        .any(|(standard, handle)| *standard == output && handle.is_some())
    {
        return;
    }

    // A null slot lets AttachConsole supply a handle even with inherited redirection.
    let _ = unsafe { SetStdHandle(output, HANDLE::default()) };
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    for (standard, handle) in handles {
        if let Some(handle) = handle {
            let _ = unsafe { SetStdHandle(standard, handle) };
        }
    }
}
