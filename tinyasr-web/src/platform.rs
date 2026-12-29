//! Small Windows things: starting programs without black windows, priorities, sleep, system dialogs.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use crate::lang::tr;

/// The program window (HWND) owns the system dialogs. Zero if there is no window.
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);

pub fn set_main_window(hwnd: isize) {
    MAIN_WINDOW.store(hwnd, Ordering::Relaxed);
}

/// A command that does not flash a console window.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// A command for long heavy work: gives way to everything else on the computer.
pub fn background_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = command(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    cmd
}

/// Windows will stop this program together with ours, even if ours crashes.
pub fn stop_with_us(child: &Child) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::sync::OnceLock;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
        };
        // The handle is never closed by us: Windows closes it when the program ends, and that stops the children.
        static JOB: OnceLock<isize> = OnceLock::new();
        // SAFETY: null pointers are allowed here, the structure is zeroed and its size is correct.
        let job = *JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            job as isize
        });
        // SAFETY: the process handle is valid while `child` is alive.
        unsafe { AssignProcessToJobObject(job as _, child.as_raw_handle() as _) };
    }
    #[cfg(not(windows))]
    let _ = child;
}

/// Transcription gives way to the interface and the player.
pub fn lower_thread_priority() {
    #[cfg(windows)]
    // SAFETY: the pseudo handle of the current thread is always valid.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

/// Asks Windows not to throttle the minimised program with efficiency mode.
pub fn disable_power_throttling() {
    #[cfg(windows)]
    // SAFETY: the structure is filled in completely, the size is correct, the call only reads it.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
            ProcessPowerThrottling, SetProcessInformation,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// While it is alive the computer does not go to sleep (the screen may turn off).
pub struct KeepAwake(());

impl KeepAwake {
    pub fn new() -> Self {
        #[cfg(windows)]
        // SAFETY: the function takes no pointers.
        unsafe {
            use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
            SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED);
        }
        Self(())
    }
}

impl Default for KeepAwake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        #[cfg(windows)]
        // SAFETY: the function takes no pointers.
        unsafe {
            use windows_sys::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

pub fn open_url(url: &str) {
    let _ = command("cmd").args(["/C", "start", "", url]).spawn();
}

/// Lets the running copy bring its window to the front.
pub fn allow_foreground_handover() {
    #[cfg(windows)]
    // SAFETY: the function takes no pointers.
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
        AllowSetForegroundWindow(ASFW_ANY);
    }
}

/// Paints the title bar in the colours of the interface. Colours are `0xRRGGBB`.
pub fn paint_title_bar(hwnd: isize, dark: bool, caption: u32, text: u32) {
    #[cfg(windows)]
    // SAFETY: pointers to local variables of the right size; Windows 10 simply rejects unknown attributes.
    unsafe {
        use windows_sys::Win32::Graphics::Dwm::{
            DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
        };
        let colorref = |rgb: u32| (rgb & 0xFF) << 16 | rgb & 0xFF00 | rgb >> 16 & 0xFF;
        for (attr, value) in [
            (DWMWA_USE_IMMERSIVE_DARK_MODE, u32::from(dark)),
            (DWMWA_CAPTION_COLOR, colorref(caption)),
            (DWMWA_TEXT_COLOR, colorref(text)),
        ] {
            DwmSetWindowAttribute(hwnd as _, attr as _, (&raw const value).cast(), size_of::<u32>() as u32);
        }
    }
}

pub fn show_error(title: &str, text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(title)
        .set_description(text)
        .show();
}

/// Shows a file in Explorer.
pub fn reveal_in_explorer(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer parses its arguments itself: only the path must be in quotes.
        let mut arg = std::ffi::OsString::from("/select,\"");
        arg.push(path);
        arg.push("\"");
        Command::new("explorer.exe").raw_arg(arg).spawn().is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

// --- System dialogs ---

static DIALOG_OPEN: AtomicBool = AtomicBool::new(false);

/// A dialog is already open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogBusy;

struct DialogGuard;

impl DialogGuard {
    fn acquire() -> Result<Self, DialogBusy> {
        if DIALOG_OPEN.swap(true, Ordering::SeqCst) {
            return Err(DialogBusy);
        }
        Ok(Self)
    }
}

impl Drop for DialogGuard {
    fn drop(&mut self) {
        DIALOG_OPEN.store(false, Ordering::SeqCst);
    }
}

struct Owner(isize);

impl wry::raw_window_handle::HasWindowHandle for Owner {
    fn window_handle(
        &self,
    ) -> Result<wry::raw_window_handle::WindowHandle<'_>, wry::raw_window_handle::HandleError> {
        use wry::raw_window_handle::{HandleError, RawWindowHandle, Win32WindowHandle, WindowHandle};
        let hwnd = std::num::NonZeroIsize::new(self.0).ok_or(HandleError::Unavailable)?;
        // SAFETY: the handle outlives the dialog: the window closes only together with the process.
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd))) })
    }
}

impl wry::raw_window_handle::HasDisplayHandle for Owner {
    fn display_handle(
        &self,
    ) -> Result<wry::raw_window_handle::DisplayHandle<'_>, wry::raw_window_handle::HandleError> {
        Ok(wry::raw_window_handle::DisplayHandle::windows())
    }
}

fn owned_dialog(title: &str) -> rfd::FileDialog {
    let dialog = rfd::FileDialog::new().set_title(title);
    let mut owner = MAIN_WINDOW.load(Ordering::Relaxed);
    #[cfg(windows)]
    if owner == 0 {
        // Without our own window take the active one: the browser where the button was just pressed.
        // SAFETY: the function has no arguments.
        owner = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } as isize;
    }
    if owner == 0 { dialog } else { dialog.set_parent(&Owner(owner)) }
}

pub const MEDIA_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "avi", "wmv", "m4v", "ts", "flv", "3gp", "mpg", "mpeg", "mp3", "ogg", "oga",
    "opus", "m4a", "wav", "flac", "aac", "wma", "amr", "aiff",
];

pub fn pick_media_files() -> Result<Vec<PathBuf>, DialogBusy> {
    let _guard = DialogGuard::acquire()?;
    Ok(owned_dialog(tr("Choose audio or video", "Выберите аудио или видео"))
        .add_filter(tr("Audio and video", "Аудио и видео"), MEDIA_EXTENSIONS)
        .add_filter(tr("All files", "Все файлы"), &["*"])
        .pick_files()
        .unwrap_or_default())
}

pub fn pick_save_path(file_name: &str, kind: &str, ext: &str) -> Result<Option<PathBuf>, DialogBusy> {
    let _guard = DialogGuard::acquire()?;
    Ok(owned_dialog(tr("Save the transcript", "Сохранить расшифровку"))
        .set_file_name(file_name)
        .add_filter(kind, &[ext])
        .save_file())
}
