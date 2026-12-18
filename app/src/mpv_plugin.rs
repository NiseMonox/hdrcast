//! macOS: the player's full screen without the menu bar and the Dock (docs/design.md §3.1).
//!
//! mpv's own full screen auto-hides both, so they slide in whenever the pointer touches the top or the bottom edge
//! of the screen, and under remote control those edges are the host's title bars and taskbar. A small mpv plugin
//! (`macos/mpv_hide_menu_bar.m`, compiled by build.rs) hides them instead while the player is the active app.
//! It travels inside HdrCast's own binary, so nothing is added to the app bundle and a dev build has it too, and is
//! written to the temp folder for mpv, which loads plugins from a file (`--script`). A file HdrCast writes carries no
//! quarantine flag: Gatekeeper never stands between mpv and the plugin, as it can for a library in a downloaded app.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The compiled plugin: a Mach-O library for the architecture HdrCast is built for.
static PLUGIN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mpv_hide_menu_bar.so"));

/// Its file name; mpv names the plugin after it in its log. The extension is the one mpv loads C plugins by.
const FILE_NAME: &str = "hdrcast-hide-menu-bar.so";

/// The plugin as a file for `--script`, in the temp folder, written when it is missing or differs.
pub fn file() -> io::Result<PathBuf> {
    write_in(&std::env::temp_dir())
}

fn write_in(dir: &Path) -> io::Result<PathBuf> {
    let path = dir.join(FILE_NAME);
    if fs::read(&path).is_ok_and(|on_disk| on_disk == PLUGIN) {
        return Ok(path);
    }
    // Replaced, never rewritten in place: a player still running keeps the library it loaded, while one whose loaded
    // code changed under it would be ended by the system.
    let part = dir.join(format!("{FILE_NAME}.{}.part", std::process::id()));
    fs::write(&part, PLUGIN)?;
    fs::rename(&part, &path).inspect_err(|_| {
        let _ = fs::remove_file(&part);
    })?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    use hdrcast_core::common::tool_locator;

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hdrcast-mpv-plugin-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn written_once_and_replaced_when_it_differs() {
        let dir = scratch("write");
        let path = write_in(&dir).unwrap();
        assert_eq!(path, dir.join(FILE_NAME));
        assert_eq!(fs::read(&path).unwrap(), PLUGIN);

        let inode = fs::metadata(&path).unwrap().ino();
        assert_eq!(write_in(&dir).unwrap(), path);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode, "the same plugin is left as it is");

        // another build's plugin (or a damaged one): a new file takes its place
        fs::write(&path, b"another build").unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        assert_eq!(write_in(&dir).unwrap(), path);
        assert_eq!(fs::read(&path).unwrap(), PLUGIN);
        assert_ne!(fs::metadata(&path).unwrap().ino(), inode);

        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no partial file left behind");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The library loads in a process of this architecture and has the function mpv calls.
    #[test]
    fn loads_and_has_the_entry_point() {
        let dir = scratch("load");
        let path = CString::new(write_in(&dir).unwrap().into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: plain C calls with valid strings; nothing in the library runs before mpv_open_cplugin is called,
        // and it is not called here.
        unsafe {
            let lib = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            assert!(!lib.is_null(), "the plugin does not load");
            assert!(!libc::dlsym(lib, c"mpv_open_cplugin".as_ptr()).is_null(), "no mpv_open_cplugin");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// mpv itself loads it (it says so at debug level, and names any error of a C plugin at the default level).
    #[test]
    fn mpv_loads_it() {
        let Some(mpv) = tool_locator::resolve(None, &tool_locator::exe_name(tool_locator::MPV)) else {
            eprintln!("SKIPPED mpv_loads_it: mpv was not found");
            return;
        };
        let dir = scratch("mpv");
        let plugin = write_in(&dir).unwrap();
        let output = Command::new(&mpv)
            .args(["--config=no", "--vo=null", "--ao=null", "--frames=1", "--msg-level=all=debug"])
            .arg(format!("--script={}", plugin.display()))
            .arg("av://lavfi:testsrc")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
        assert!(log.contains("Loading cplugin script"), "mpv did not take it for a C plugin:\n{log}");
        assert!(!log.contains("C plugin error") && !log.contains("Could not load cplugin"), "mpv could not load it:\n{log}");
        assert!(output.status.success(), "mpv failed:\n{log}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
