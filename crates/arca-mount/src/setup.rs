//! What a plain double-click needs before Arca can work: administrator rights (to
//! read a whole disk) and WinFsp (the piece of Windows plumbing that makes the
//! drive letter appear). Both are obtained here, asking the user through Windows'
//! own prompts.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[link(name = "shell32")]
extern "system" {
    fn IsUserAnAdmin() -> i32;
    fn ShellExecuteW(hwnd: *mut std::ffi::c_void, verb: *const u16, file: *const u16, args: *const u16, dir: *const u16, show: i32) -> *mut std::ffi::c_void;
}

#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, kind: u32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attributes: *const u8, initial_owner: i32, name: *const u16) -> isize;
    fn GetLastError() -> u32;
}

const ERROR_ALREADY_EXISTS: u32 = 183;
const MB_ICONINFORMATION: u32 = 0x40;
const SW_SHOWNORMAL: i32 = 1;

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// Shows a small message window.
pub fn message(text: &str) {
    // SAFETY: both strings are NUL-terminated and outlive the call.
    unsafe { MessageBoxW(0, wide(text).as_ptr(), wide("Arca").as_ptr(), MB_ICONINFORMATION) };
}

pub fn is_admin() -> bool {
    // SAFETY: takes no arguments.
    unsafe { IsUserAnAdmin() != 0 }
}

/// Starts this program again with administrator rights; Windows asks the user.
/// Returns false when the user says no.
pub fn relaunch_as_admin() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    // SAFETY: all strings are NUL-terminated and outlive the call.
    unsafe { ShellExecuteW(std::ptr::null_mut(), wide("runas").as_ptr(), wide(&exe).as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL) as usize > 32 }
}

/// True when another Arca is already watching for disks. The first one keeps the
/// claim until it exits.
pub fn already_running() -> bool {
    // SAFETY: the name is NUL-terminated; the handle is deliberately kept open for
    // the life of the process.
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, wide(r"Global\ArcaWatchingDisks").as_ptr());
        handle != 0 && GetLastError() == ERROR_ALREADY_EXISTS
    }
}

fn winfsp_library() -> PathBuf {
    let program_files = std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    Path::new(&program_files).join(r"WinFsp\bin\winfsp-x64.dll")
}

pub fn winfsp_installed() -> bool {
    winfsp_library().exists()
}

/// Installs WinFsp from the installer that travels next to this program.
pub fn install_winfsp() -> Result<(), String> {
    let folder = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).ok_or("no folder")?;
    let installer = std::fs::read_dir(&folder)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
            name.starts_with("winfsp") && name.ends_with(".msi")
        })
        .ok_or("Falta el instalador de WinFsp (winfsp-….msi) junto a Arca.\nDescárgalo de https://winfsp.dev/rel/ y ponlo en la misma carpeta.")?;
    // Only the core is needed. /passive shows progress and asks nothing.
    let status = Command::new("msiexec")
        .arg("/i")
        .arg(&installer)
        .args(["/passive", "/norestart", "ADDLOCAL=F.Core"])
        .status()
        .map_err(|e| format!("No se pudo iniciar el instalador de WinFsp: {e}"))?;
    if !status.success() || !winfsp_installed() {
        return Err(format!("El instalador de WinFsp terminó sin instalarlo ({status})."));
    }
    Ok(())
}
