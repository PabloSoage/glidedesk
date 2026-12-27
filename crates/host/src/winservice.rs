//! The host as a Windows service (ADR-0006, phase 2), so that the lock screen, the sign-in
//! screen and UAC prompts are seen and used too.
//!
//! The service runs as SYSTEM in session 0, which has no desktop. It starts the host itself
//! (`service helper`) in the console session with a copy of its own token moved to that
//! session, on `winsta0\default`: as SYSTEM the helper can open the secure desktop and
//! follows it for capture and input (`winsession::follow_input_desktop`). When the console
//! session changes (signing out, switching users, a Remote Desktop connection taking the
//! console) the helper is stopped and started again in the new one; if it exits, it is
//! started again, waiting longer each time it fails quickly. A job object ends the helper
//! with the service. Ctrl+Alt+Del needs `SendSAS` (SendInput does not make the secure
//! attention sequence), which works from session 0 only and with the policy that lets services do
//! it (`service install --ctrl-alt-del` sets it): the helper asks the service with an event.
//!
//! The `serve` arguments are kept in `%ProgramData%\glidedesk\service.args`, one per line
//! (they hold the password), and both processes log to `%ProgramData%\glidedesk\host.log`;
//! both files are readable only by SYSTEM and administrators.
//!
//! Adapted from Sunshine `tools/sunshinesvc.cpp` (commit 224c6be): the token duplicated into
//! the console session, the desktop, the inherited log handle, the job object and the restart
//! on console session changes.

use std::ffi::c_void;
use std::fs::File;
use std::io::Write as _;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT, ERROR_NOT_ALL_ASSIGNED,
    ERROR_SERVICE_EXISTS, ERROR_SERVICE_NOT_ACTIVE, GetLastError, HANDLE, HLOCAL, LUID,
    LocalFree, NO_ERROR, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, DuplicateTokenEx, LUID_AND_ATTRIBUTES,
    LookupPrivilegeValueW, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SE_INC_BASE_PRIORITY_NAME, SE_PRIVILEGE_ENABLED, SECURITY_ATTRIBUTES,
    SecurityImpersonation, SetFileSecurityW, SetTokenInformation, TOKEN_ADJUST_PRIVILEGES, TOKEN_ALL_ACCESS,
    TOKEN_DUPLICATE, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenPrimary, TokenSessionId,
};
use windows::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_GENERIC_WRITE,
    FILE_SHARE_READ,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_DWORD, RRF_RT_REG_DWORD, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, ControlService, CreateServiceW, DeleteService,
    ENUM_SERVICE_TYPE,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
    SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SERVICE_ACCEPT_PRESHUTDOWN, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_STOP,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_PRESHUTDOWN,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateEventW, CreateProcessAsUserW, GetCurrentProcess,
    GetExitCodeProcess, HIGH_PRIORITY_CLASS, INFINITE, OpenProcessToken, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, SetEvent, TerminateProcess,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath,
};
use windows::Win32::UI::WindowsAndMessaging::{
    WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_SESSION_LOGOFF, WTS_SESSION_LOGON,
};
use windows::core::{Owned, PCWSTR, PWSTR, s, w};

const NAME: PCWSTR = w!("glidedesk");
const DISPLAY_NAME: PCWSTR = w!("glidedesk host");
const DESCRIPTION: &str = "Remote desktop server: serves the console session, including the \
                           lock screen, the sign-in screen and UAC prompts.";

/// Only SYSTEM and administrators; nothing inherited from the folder.
const PRIVATE: PCWSTR = w!("D:P(A;;FA;;;SY)(A;;FA;;;BA)");
/// The same for the folder and whatever is made in it, owned by the administrators.
const PRIVATE_DIR: PCWSTR = w!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");

/// A helper that ran this long had started fine; one that exits sooner is restarted later
/// each time, up to the last.
const STABLE: Duration = Duration::from_secs(30);
const RESTART_FIRST: Duration = Duration::from_secs(3);
const RESTART_LAST: Duration = Duration::from_secs(60);

/// Set in the helper (`service helper`).
static HELPER: AtomicBool = AtomicBool::new(false);
/// In the helper, the service's event to ask for Ctrl+Alt+Del, inherited.
static ASK_SAS: AtomicIsize = AtomicIsize::new(0);

/// `ask_sas`: the event given in the command line.
pub fn set_helper(ask_sas: isize) {
    ASK_SAS.store(ask_sas, Ordering::Relaxed);
    HELPER.store(true, Ordering::Relaxed);
}

/// Whether this process is the service's helper, running as SYSTEM.
pub fn is_helper() -> bool {
    HELPER.load(Ordering::Relaxed)
}

fn data_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("glidedesk")
}

fn args_path() -> PathBuf {
    data_dir().join("service.args")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// The arguments for `serve` from the settings file, one per line.
pub fn helper_args() -> Result<Vec<String>> {
    let path = args_path();
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading the service's arguments from {}", path.display()))?;
    Ok(text.lines().map(str::to_string).collect())
}

/// The arguments, one per line (none may hold a line break).
fn args_file(args: &[String]) -> Result<String> {
    if let Some(a) = args.iter().find(|a| a.contains(['\n', '\r'])) {
        bail!("an argument has a line break: {a:?}");
    }
    let mut text = args.join("\n");
    text.push('\n');
    Ok(text)
}

/// A security descriptor from SDDL, freed on drop.
pub struct Descriptor(pub PSECURITY_DESCRIPTOR);

impl Descriptor {
    pub fn from_text(sddl: &str) -> Result<Self> {
        Self::new(PCWSTR(wide(sddl).as_ptr()))
    }

    fn new(sddl: PCWSTR) -> Result<Self> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a NUL-terminated SDDL string; `sd` receives a LocalAlloc'd descriptor.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl,
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .context("building the security descriptor")?;
        Ok(Self(sd))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

/// Creates the service's folder, or takes over the one there: any user may create folders in
/// ProgramData, and whoever owns this one could put other arguments in place of the service's,
/// which runs as SYSTEM.
fn private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let meta = std::fs::symlink_metadata(dir)?;
    // Not a link or a junction to somewhere else.
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        bail!("{} is not a folder", dir.display());
    }
    let sd = Descriptor::new(PRIVATE_DIR)?;
    let name = wide_path(dir);
    // SAFETY: `name` is NUL-terminated and the descriptor outlives the call.
    unsafe {
        SetFileSecurityW(
            PCWSTR(name.as_ptr()),
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            sd.0,
        )
    }
    .ok()
    .with_context(|| format!("making {} private", dir.display()))
}

/// Creates `path` anew, readable only by SYSTEM and administrators (an existing file would
/// keep its own permissions, so it is removed first). `inherit`: child processes get the
/// handle.
fn create_private(path: &Path, access: u32, inherit: bool) -> Result<File> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("replacing {}", path.display())),
    }
    let sd = Descriptor::new(PRIVATE)?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0.0,
        bInheritHandle: inherit.into(),
    };
    let name = wide_path(path);
    // SAFETY: `name` is NUL-terminated; `sa` and the descriptor outlive the call.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            access,
            FILE_SHARE_READ,
            Some(&sa),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .with_context(|| format!("creating {}", path.display()))?;
    // SAFETY: a file handle just opened and owned by nobody else.
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// The service manager, or a service, closed on drop.
fn open_scm(access: u32) -> Result<Owned<SC_HANDLE>> {
    // SAFETY: the local machine's default database.
    let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }
        .context("opening the service manager (run this as administrator)")?;
    // SAFETY: just opened.
    Ok(unsafe { Owned::new(scm) })
}

fn open_service(scm: &Owned<SC_HANDLE>) -> windows::core::Result<Owned<SC_HANDLE>> {
    // SAFETY: a live handle to the service manager.
    let s = unsafe { OpenServiceW(**scm, NAME, SERVICE_ALL_ACCESS) }?;
    // SAFETY: just opened.
    Ok(unsafe { Owned::new(s) })
}

/// Where the service's program lives: only administrators can write there. Run from the
/// folder it was downloaded to, any program of the user could replace it and be SYSTEM.
fn program_path() -> Result<PathBuf> {
    // Not from the environment, which the user can change.
    // SAFETY: a known folder's id; the returned string is freed below.
    let folder = unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KNOWN_FOLDER_FLAG(0), None)
            .context("finding the Program Files folder")?;
        let folder = p.to_string();
        CoTaskMemFree(Some(p.0.cast_const().cast()));
        folder.context("the Program Files folder's name")?
    };
    Ok(Path::new(&folder)
        .join("glidedesk")
        .join("glidedesk-host.exe"))
}

/// Copies this program to [`program_path`] (unless it is the one running).
fn install_program() -> Result<PathBuf> {
    let from = std::env::current_exe().context("finding this program")?;
    let to = program_path()?;
    if to.canonicalize().ok() == from.canonicalize().ok() {
        return Ok(to);
    }
    if let Some(folder) = to.parent() {
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
    }
    // The host the service started may take a moment to go.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match std::fs::copy(&from, &to) {
            Ok(_) => return Ok(to),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(e).with_context(|| format!("writing {}", to.display())),
        }
    }
}

/// Where Windows keeps who may send Ctrl+Alt+Del: nobody (0, or none), services (1),
/// accessibility programs (2) or both (3).
const POLICIES: PCWSTR = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
const SAS_POLICY: PCWSTR = w!("SoftwareSASGeneration");

fn sas_policy() -> u32 {
    let (mut value, mut len) = (0u32, 4u32);
    // SAFETY: a buffer for a DWORD, with its size.
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            POLICIES,
            SAS_POLICY,
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut len),
        )
    };
    if r.is_ok() { value } else { 0 }
}

fn set_sas_policy(value: u32) -> Result<()> {
    // SAFETY: the value is a DWORD, alive for the call.
    unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            POLICIES,
            SAS_POLICY,
            REG_DWORD.0,
            Some((&raw const value).cast()),
            4,
        )
    }
    .ok()
    .context("changing the policy for Ctrl+Alt+Del")
}

/// Holds the policy there was before [`install`] changed it.
fn sas_before() -> PathBuf {
    data_dir().join("sas.before")
}

/// Has the service send Ctrl+Alt+Del: from the helper, which is not in its session, nothing
/// would happen.
pub fn secure_attention() -> Result<()> {
    if !is_helper() {
        bail!("only the service can send Ctrl+Alt+Del");
    }
    if sas_policy() & 1 == 0 {
        bail!("Windows does not let services send Ctrl+Alt+Del: `service install --ctrl-alt-del`");
    }
    let event = HANDLE(ASK_SAS.load(Ordering::Relaxed) as *mut c_void);
    // SAFETY: the service's event, inherited for this and never closed.
    unsafe { SetEvent(event) }.context("asking the service for Ctrl+Alt+Del")
}

/// Sends Ctrl+Alt+Del to the console session; in the service.
fn send_sas() -> Result<()> {
    // SAFETY: a library of the system's folder and the signature its header gives.
    unsafe {
        let dll = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .context("loading sas.dll")?;
        let send = GetProcAddress(dll, s!("SendSAS")).context("no SendSAS in sas.dll")?;
        let send: unsafe extern "system" fn(as_user: i32) = std::mem::transmute(send);
        // It returns nothing.
        send(0);
    }
    info!("Ctrl+Alt+Del sent");
    Ok(())
}

/// Registers the service (or updates it), saves the arguments and starts it.
/// `ctrl_alt_del`: allows services to send it.
pub fn install(args: &[String], ctrl_alt_del: bool) -> Result<()> {
    let text = args_file(args)?;
    private_dir(&data_dir())?;
    let policy = sas_policy();
    if ctrl_alt_del && policy & 1 == 0 {
        create_private(&sas_before(), FILE_GENERIC_WRITE.0, false)?
            .write_all(policy.to_string().as_bytes())?;
        set_sas_policy(policy | 1)?;
    }
    let path = args_path();
    create_private(&path, FILE_GENERIC_WRITE.0, false)?
        .write_all(text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;

    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    // An installed one stops first: its program is about to be replaced.
    if let Ok(s) = open_service(&scm) {
        stop(&s)?;
    }
    let exe = install_program()?;
    let command = wide(&format!("\"{}\" service run", exe.display()));
    // SAFETY: live handle; the strings are NUL-terminated and outlive the call. No account
    // name: LocalSystem.
    let created = unsafe {
        CreateServiceW(
            *scm,
            NAME,
            DISPLAY_NAME,
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(command.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    };
    let service = match created {
        // SAFETY: just created.
        Ok(s) => unsafe { Owned::new(s) },
        Err(e) if e.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
            let s = open_service(&scm).context("opening the installed service")?;
            // The program may have moved (before 0.7 it ran from wherever it was).
            // SAFETY: live handle; strings as above.
            unsafe {
                ChangeServiceConfigW(
                    *s,
                    ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                    SERVICE_AUTO_START,
                    SERVICE_ERROR(SERVICE_NO_CHANGE),
                    PCWSTR(command.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                )
            }
            .context("updating the service")?;
            s
        }
        Err(e) => return Err(e).context("creating the service"),
    };
    configure(&service);
    // SAFETY: live handle; no arguments.
    unsafe { StartServiceW(*service, None) }.context("starting the service")?;
    println!(
        "Service installed as {} and started; it logs to {}.",
        exe.display(),
        data_dir().join("host.log").display()
    );
    Ok(())
}

/// Description and restart on failure (not essential: failures are only logged).
fn configure(service: &Owned<SC_HANDLE>) {
    let mut description = wide(DESCRIPTION);
    let info = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(description.as_mut_ptr()),
    };
    // SAFETY: live handle; `info` and its string outlive the call.
    if let Err(e) = unsafe {
        ChangeServiceConfig2W(
            **service,
            SERVICE_CONFIG_DESCRIPTION,
            Some(&info as *const _ as *const c_void),
        )
    } {
        warn!(%e, "Setting the service's description");
    }
    let mut actions = [SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: 5_000,
    }; 3];
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 3600,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: as above.
    if let Err(e) = unsafe {
        ChangeServiceConfig2W(
            **service,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some(&failure as *const _ as *const c_void),
        )
    } {
        warn!(%e, "Setting the service's restart on failure");
    }
}

/// Stops the service and waits until it has stopped.
fn stop(service: &Owned<SC_HANDLE>) -> Result<()> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: live handle; `status` is an out parameter.
    match unsafe { ControlService(**service, SERVICE_CONTROL_STOP, &mut status) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => return Ok(()),
        Err(e) => return Err(e).context("stopping the service"),
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // SAFETY: as above.
        unsafe { QueryServiceStatus(**service, &mut status) }.context("querying the service")?;
        if status.dwCurrentState == SERVICE_STOPPED {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("the service did not stop within 30 s");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Stops and removes the service, and deletes its arguments (they hold the password).
pub fn uninstall() -> Result<()> {
    let scm = open_scm(SC_MANAGER_CONNECT)?;
    let service = open_service(&scm).context("opening the service (is it installed?)")?;
    stop(&service)?;
    // SAFETY: live handle.
    unsafe { DeleteService(*service) }.context("removing the service")?;
    match std::fs::remove_file(args_path()) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!(%e, "Removing the service's arguments"),
    }
    if let Ok(before) = std::fs::read_to_string(sas_before()) {
        set_sas_policy(before.trim().parse().unwrap_or(0))?;
        let _ = std::fs::remove_file(sas_before());
    }
    // Its program too, unless that is what is running now.
    let program = program_path()?;
    if program.exists() && std::fs::remove_file(&program).is_err() {
        println!("Delete {} by hand.", program.display());
    } else if let Some(folder) = program.parent() {
        // Only if nothing else is in it.
        let _ = std::fs::remove_dir(folder);
    }
    println!("Service removed.");
    Ok(())
}

/// The service's entry point (`service run`): hands this thread to the service manager until
/// the service stops.
pub fn run() -> Result<()> {
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(NAME.0 as *mut u16),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry and outlives the dispatcher, which returns
    // when the service has stopped. The name is only read.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.map_err(|e| {
        if e.code() == ERROR_FAILED_SERVICE_CONTROLLER_CONNECT.to_hresult() {
            anyhow!("`service run` is for the service manager: use `service install`")
        } else {
            anyhow!(e).context("starting the service dispatcher")
        }
    })
}

/// What the control handler signals to the service's thread.
struct Events {
    /// Manual reset: stay set once stopping.
    stop: HANDLE,
    /// Auto reset: a console session came or went.
    session: HANDLE,
    /// Auto reset, inherited by the helper: it wants Ctrl+Alt+Del sent.
    sas: HANDLE,
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    if let Err(e) = serve() {
        error!(error = format!("{e:#}"), "The service failed");
    }
}

unsafe extern "system" fn handler(
    control: u32,
    event: u32,
    _data: *mut c_void,
    context: *mut c_void,
) -> u32 {
    // SAFETY: the context is the `Events` registered with this handler, never freed.
    let events = unsafe { &*(context as *const Events) };
    match control {
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN => {
            // SAFETY: a live event handle.
            unsafe {
                let _ = SetEvent(events.stop);
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            // Locking needs no restart: the helper follows the desktop within its session.
            if matches!(
                event,
                WTS_CONSOLE_CONNECT
                    | WTS_CONSOLE_DISCONNECT
                    | WTS_SESSION_LOGON
                    | WTS_SESSION_LOGOFF
            ) {
                // SAFETY: as above.
                unsafe {
                    let _ = SetEvent(events.session);
                }
            }
            NO_ERROR.0
        }
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// Tells the service manager how the service is doing.
struct Status(SERVICE_STATUS_HANDLE);

impl Status {
    fn set(&self, state: SERVICE_STATUS_CURRENT_STATE, accepted: u32, exit_code: u32) {
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: if state == SERVICE_STOP_PENDING {
                10_000
            } else {
                0
            },
        };
        // SAFETY: the handle from RegisterServiceCtrlHandlerExW, valid for the process.
        if let Err(e) = unsafe { SetServiceStatus(self.0, &status) } {
            warn!(%e, "SetServiceStatus failed");
        }
    }
}

fn serve() -> Result<()> {
    let inherited = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: true.into(),
        ..Default::default()
    };
    // SAFETY: unnamed events with default security.
    let events: &'static Events = unsafe {
        Box::leak(Box::new(Events {
            stop: CreateEventW(None, true, false, PCWSTR::null())?,
            session: CreateEventW(None, false, false, PCWSTR::null())?,
            sas: CreateEventW(Some(&inherited), false, false, PCWSTR::null())?,
        }))
    };
    // SAFETY: the handler and its context live as long as the process.
    let status = Status(unsafe {
        RegisterServiceCtrlHandlerExW(
            NAME,
            Some(handler),
            Some(events as *const Events as *const c_void),
        )
    }?);
    status.set(SERVICE_START_PENDING, 0, 0);
    let log = match open_log() {
        Ok(log) => log,
        Err(e) => {
            status.set(SERVICE_STOPPED, 0, 1);
            return Err(e);
        }
    };
    info!(version = env!("CARGO_PKG_VERSION"), "Service started");
    status.set(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE,
        0,
    );
    supervise(events, &log, || status.set(SERVICE_STOP_PENDING, 0, 0));
    info!("Service stopped");
    status.set(SERVICE_STOPPED, 0, 0);
    Ok(())
}

/// The log, shared by the service and the helper: the previous one is kept as
/// `host.old.log`. This process's standard output and error go there too.
fn open_log() -> Result<File> {
    let dir = data_dir();
    // Again on each start: an installation from before 0.7 left it open to every user.
    private_dir(&dir)?;
    let path = dir.join("host.log");
    let _ = std::fs::rename(&path, dir.join("host.old.log"));
    // Appends only: the writes of both processes go to the end.
    let log = create_private(&path, FILE_APPEND_DATA.0, true)?;
    let handle = HANDLE(log.as_raw_handle());
    // SAFETY: a live file handle, kept open for the life of the service. Rust's standard
    // output looks the handle up on every write, so the log subscriber writes there now.
    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, handle)?;
        SetStdHandle(STD_ERROR_HANDLE, handle)?;
    }
    Ok(log)
}

/// Keeps a helper running in the console session until the service is stopped.
fn supervise(events: &Events, log: &File, stopping: impl Fn()) {
    let mut delay = Duration::ZERO;
    loop {
        // SAFETY: a live event handle.
        if unsafe { WaitForSingleObject(events.stop, delay.as_millis() as u32) } == WAIT_OBJECT_0 {
            stopping();
            return;
        }
        // SAFETY: no preconditions.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if session == u32::MAX {
            // Between sessions: no console session for a moment.
            delay = Duration::from_secs(1);
            continue;
        }
        let helper = match Helper::start(session, log, events.sas) {
            Ok(h) => h,
            Err(e) => {
                warn!(
                    error = format!("{e:#}"),
                    session, "Cannot start the host in the console session"
                );
                delay = later(delay);
                continue;
            }
        };
        info!(session, pid = helper.pid, "Host started in the console session");
        let started = Instant::now();
        match helper.wait(events, session) {
            Outcome::Stop => {
                stopping();
                helper.end();
                return;
            }
            Outcome::SessionChanged => {
                info!("The console session changed: starting the host there");
                helper.end();
                delay = Duration::from_millis(500);
            }
            Outcome::Exited(code) => {
                delay = if started.elapsed() >= STABLE {
                    RESTART_FIRST
                } else {
                    later(delay)
                };
                warn!(
                    code,
                    again_in_s = delay.as_secs(),
                    "The host exited; starting it again"
                );
            }
        }
    }
}

/// The next wait after a quick failure: doubled, between the first and the last.
fn later(delay: Duration) -> Duration {
    (delay * 2).clamp(RESTART_FIRST, RESTART_LAST)
}

enum Outcome {
    Stop,
    SessionChanged,
    Exited(u32),
}

/// The host started in a console session.
struct Helper {
    process: Owned<HANDLE>,
    pid: u32,
    /// Ends the helper when the service ends, even if it is killed.
    _job: Option<Owned<HANDLE>>,
}

impl Helper {
    fn start(session: u32, log: &File, sas: HANDLE) -> Result<Self> {
        let token = session_token(session)?;
        let job = kill_on_close_job()
            .map_err(|e| warn!(error = format!("{e:#}"), "No job object for the host"))
            .ok();
        let exe = std::env::current_exe().context("finding this program")?;
        let mut command = wide(&format!(
            "\"{}\" service helper --ask-sas {}",
            exe.display(),
            sas.0 as isize
        ));
        // Its own folder rather than System32, where services start.
        let dir = exe.parent().map(wide_path);
        let mut desktop = wide(r"winsta0\default");
        let out = HANDLE(log.as_raw_handle());
        let startup = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdOutput: out,
            hStdError: out,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: the buffers outlive the call; the token is a primary token for the
        // session. Handles are inherited: the log and the event are the only inheritable
        // ones this process opens. Suspended until it is in the job.
        unsafe {
            CreateProcessAsUserW(
                Some(*token),
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NO_WINDOW | CREATE_SUSPENDED | HIGH_PRIORITY_CLASS,
                None,
                dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
                &startup,
                &mut info,
            )
        }
        .context("CreateProcessAsUserW")?;
        // SAFETY: the handles were just created for us.
        let (process, thread) = unsafe { (Owned::new(info.hProcess), Owned::new(info.hThread)) };
        if let Some(job) = &job
            // SAFETY: live handles.
            && let Err(e) = unsafe { AssignProcessToJobObject(**job, *process) }
        {
            warn!(%e, "The host is not in the service's job");
        }
        // SAFETY: the suspended main thread of the new process.
        unsafe { ResumeThread(*thread) };
        Ok(Self {
            process,
            pid: info.dwProcessId,
            _job: job,
        })
    }

    fn wait(&self, events: &Events, session: u32) -> Outcome {
        loop {
            let handles = [events.stop, *self.process, events.session, events.sas];
            // SAFETY: live handles.
            let r = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
            match r.0.wrapping_sub(WAIT_OBJECT_0.0) {
                0 => return Outcome::Stop,
                1 => {
                    let mut code = 0u32;
                    // SAFETY: a live process handle.
                    let _ = unsafe { GetExitCodeProcess(*self.process, &mut code) };
                    return Outcome::Exited(code);
                }
                // SAFETY: no preconditions.
                2 if unsafe { WTSGetActiveConsoleSessionId() } != session => {
                    return Outcome::SessionChanged;
                }
                3 => {
                    if let Err(e) = send_sas() {
                        warn!(error = format!("{e:#}"), "No Ctrl+Alt+Del");
                    }
                }
                2 => debug!("Session event; the console session is the same"),
                _ => {
                    error!("Waiting for the host failed; stopping");
                    return Outcome::Stop;
                }
            }
        }
    }

    /// Ends the helper (its virtual display goes with the driver's watchdog).
    fn end(self) {
        // SAFETY: a live process handle.
        unsafe {
            if let Err(e) = TerminateProcess(*self.process, 1) {
                debug!(%e, "TerminateProcess");
            }
            WaitForSingleObject(*self.process, 5_000);
        }
    }
}

/// A copy of this process's SYSTEM token, moved to `session` (Sunshine's
/// `DuplicateTokenForSession`), with the privilege for realtime GPU priority enabled.
fn session_token(session: u32) -> Result<Owned<HANDLE>> {
    let mut own = HANDLE::default();
    // SAFETY: this process's pseudo handle; `own` receives a new handle.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE, &mut own) }
        .context("opening the service's token")?;
    // SAFETY: just opened.
    let own = unsafe { Owned::new(own) };
    let mut token = HANDLE::default();
    // SAFETY: live handle; `token` receives a new handle.
    unsafe {
        DuplicateTokenEx(
            *own,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )
    }
    .context("duplicating the service's token")?;
    // SAFETY: just created.
    let token = unsafe { Owned::new(token) };
    // SAFETY: live handle; the value is a u32 session id. Needs SeTcbPrivilege (SYSTEM).
    unsafe {
        SetTokenInformation(
            *token,
            TokenSessionId,
            &session as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        )
    }
    .context("moving the token to the console session")?;
    if let Err(e) = enable_privilege(*token, SE_INC_BASE_PRIORITY_NAME) {
        debug!(error = format!("{e:#}"), "SeIncreaseBasePriorityPrivilege");
    }
    Ok(token)
}

/// A job that kills its processes when its last handle closes.
fn kill_on_close_job() -> Result<Owned<HANDLE>> {
    // SAFETY: an unnamed job with default security.
    let job = unsafe { Owned::new(CreateJobObjectW(None, PCWSTR::null())?) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // Breakaway allowed: what the host starts may outlive it.
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    // SAFETY: live handle; the structure matches the class and outlives the call.
    unsafe {
        SetInformationJobObject(
            *job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const c_void,
            std::mem::size_of_val(&limits) as u32,
        )
    }?;
    Ok(job)
}

/// Enables a privilege the token holds (administrators and SYSTEM hold some disabled).
pub fn enable_privilege(token: HANDLE, name: PCWSTR) -> Result<()> {
    let mut luid = LUID::default();
    // SAFETY: `name` is a constant privilege name; `luid` is an out parameter.
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid) }?;
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: live token opened with TOKEN_ADJUST_PRIVILEGES; no previous state asked for.
    unsafe { AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None) }?;
    // It succeeds without enabling a privilege the account does not hold.
    // SAFETY: no preconditions.
    if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
        bail!("the account does not hold it");
    }
    Ok(())
}

/// [`enable_privilege`] on this process's token.
pub fn enable_own_privilege(name: PCWSTR) -> Result<()> {
    let mut token = HANDLE::default();
    // SAFETY: this process's pseudo handle; `token` receives a new handle.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
    }?;
    // SAFETY: just opened.
    let token = unsafe { Owned::new(token) };
    enable_privilege(*token, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_round_trip() {
        let args: Vec<String> = ["serve", "--user", "me", "--password", "a b \"c\""]
            .map(String::from)
            .into();
        let text = args_file(&args).unwrap();
        assert_eq!(text.lines().map(str::to_string).collect::<Vec<_>>(), args);
        assert!(args_file(&["serve".to_string(), "two\nlines".to_string()]).is_err());
    }

    #[test]
    fn restart_waits() {
        assert_eq!(later(Duration::ZERO), RESTART_FIRST);
        assert_eq!(later(RESTART_FIRST), RESTART_FIRST * 2);
        assert_eq!(later(RESTART_LAST), RESTART_LAST);
    }
}
