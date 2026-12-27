//! Where the files that clients send go, and as whom they are read and written.
//!
//! The host normally runs as the user of the session, and nothing special is needed. The
//! Windows service's helper runs as SYSTEM: there every file of a client is read and written
//! as the user signed in to the console, in that user's folders. As SYSTEM, a client could
//! read files its user cannot, and what it pastes would be out of the user's reach.

use std::io;
use std::path::PathBuf;

#[cfg(windows)]
use windows_user::folder;
#[cfg(windows)]
pub use windows_user::{as_user, output_of, session, sid};

/// Runs `f` as the user of the session.
#[cfg(not(windows))]
pub fn as_user<R>(f: impl FnOnce() -> io::Result<R>) -> io::Result<R> {
    f()
}

/// Where shared folders are mounted, and as whom they are used.
pub const PLACE: glidedesk_tunnel::folder::Place = glidedesk_tunnel::folder::Place {
    as_user: |f| {
        // Not run: whoever asked sees that nothing was done.
        let _ = as_user(|| {
            f();
            Ok(())
        });
    },
    home: || {
        #[cfg(windows)]
        return folder(&windows::Win32::UI::Shell::FOLDERID_Profile);
        #[cfg(not(windows))]
        return std::env::home_dir().ok_or_else(|| io::Error::other("no home folder"));
    },
    #[cfg(windows)]
    user: sid,
    #[cfg(not(windows))]
    user: || Ok(String::new()),
};

/// For what is copied until it is pasted.
pub fn cache() -> io::Result<PathBuf> {
    #[cfg(windows)]
    let base = folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData)?;
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|h| h.join(".cache")))
        .ok_or_else(|| io::Error::other("no home folder"))?;
    Ok(base.join("glidedesk").join("clipboard"))
}

/// For what clients send.
pub fn downloads() -> io::Result<PathBuf> {
    #[cfg(windows)]
    return folder(&windows::Win32::UI::Shell::FOLDERID_Downloads);
    #[cfg(not(windows))]
    return glidedesk_proto::files::downloads().ok_or_else(|| io::Error::other("no home folder"));
}

#[cfg(windows)]
mod windows_user {
    use std::io::{self, Read as _};
    use std::os::windows::io::FromRawHandle as _;
    use std::path::PathBuf;
    use std::time::Duration;

    use windows::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, HLOCAL, LocalFree, SetHandleInformation,
    };
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf, SECURITY_ATTRIBUTES,
        TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
    use windows::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
        GetCurrentProcessId, GetCurrentThread, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken, OpenThreadToken,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute,
    };
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    use windows::core::{GUID, Owned, PCWSTR, PWSTR};

    /// How long a process of the user is waited for.
    const ANSWER: Duration = Duration::from_secs(5);

    fn err(e: windows::core::Error) -> io::Error {
        io::Error::other(e.message())
    }

    pub fn session() -> io::Result<u32> {
        let mut id = 0;
        // SAFETY: `id` is an out parameter.
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) }.map_err(err)?;
        Ok(id)
    }

    /// The user this thread acts as, inside [`as_user`].
    fn acting() -> Option<Owned<HANDLE>> {
        let mut token = HANDLE::default();
        let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE;
        // SAFETY: this thread's pseudo handle; `token` receives a new handle, opened as SYSTEM.
        unsafe { OpenThreadToken(GetCurrentThread(), access, true, &mut token) }.ok()?;
        // SAFETY: just opened.
        Some(unsafe { Owned::new(token) })
    }

    /// The token of the user signed in to this session. Only SYSTEM is told: a thread that
    /// already acts as that user has it.
    fn user_token() -> io::Result<Owned<HANDLE>> {
        if let Some(token) = acting() {
            return Ok(token);
        }
        let mut token = HANDLE::default();
        // SAFETY: `token` receives a new handle.
        unsafe { WTSQueryUserToken(session()?, &mut token) }.map_err(|e| {
            tracing::debug!(%e, "No user in this session");
            io::Error::other("nobody is signed in")
        })?;
        // SAFETY: just created.
        Ok(unsafe { Owned::new(token) })
    }

    /// Runs `f` as the user of the session.
    pub fn as_user<R>(f: impl FnOnce() -> io::Result<R>) -> io::Result<R> {
        // Within another one it goes on as it is: ending here would leave the rest as SYSTEM.
        if !crate::winservice::is_helper() || acting().is_some() {
            return f();
        }
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                // SAFETY: undoes the impersonation below. A thread left as another user must
                // not go on.
                if unsafe { RevertToSelf() }.is_err() {
                    std::process::abort();
                }
            }
        }
        let token = user_token()?;
        // SAFETY: a live token.
        unsafe { ImpersonateLoggedOnUser(*token) }.map_err(err)?;
        let _back = Back;
        f()
    }

    /// What this program writes when it is run by the user of the session with these arguments:
    /// for what Windows does by process and [`as_user`] does not change. Only for the helper.
    pub fn output_of(args: &str, max: usize) -> io::Result<Vec<u8>> {
        let token = user_token()?;
        let exe = std::env::current_exe()?;
        let mut command: Vec<u16> = format!("\"{}\" {args}", exe.display())
            .encode_utf16()
            .chain([0])
            .collect();
        let mut desktop: Vec<u16> = r"winsta0\default".encode_utf16().chain([0]).collect();
        let inherit = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            bInheritHandle: true.into(),
            ..Default::default()
        };
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        // SAFETY: out parameters; both ends are owned from here on, and only the writing one is
        // to be inherited.
        let (mut read, write) = unsafe {
            CreatePipe(&mut read, &mut write, Some(&inherit), 0).map_err(err)?;
            let ends = (std::fs::File::from_raw_handle(read.0), Owned::new(write));
            SetHandleInformation(read, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)).map_err(err)?;
            ends
        };

        // Of this process's handles it gets that one: the user must not get the others (the log,
        // the service's event).
        let given = [*write];
        let mut size = 0;
        // SAFETY: asks for the size of a list of one attribute.
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut size) };
        let mut room = vec![0u64; size.div_ceil(8)];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(room.as_mut_ptr().cast());
        let mut environment = std::ptr::null_mut();
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: the list has the room that was asked for and, like the handles in it and the
        // strings, outlives the call. The environment is freed after it.
        let created = unsafe {
            InitializeProcThreadAttributeList(Some(list), 1, None, &mut size).map_err(err)?;
            let r = UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(given.as_ptr().cast()),
                size_of_val(&given),
                None,
                None,
            )
            .and_then(|()| CreateEnvironmentBlock(&mut environment, Some(*token), false))
            .and_then(|()| {
                let startup = STARTUPINFOEXW {
                    StartupInfo: STARTUPINFOW {
                        cb: size_of::<STARTUPINFOEXW>() as u32,
                        lpDesktop: PWSTR(desktop.as_mut_ptr()),
                        dwFlags: STARTF_USESTDHANDLES,
                        hStdOutput: *write,
                        ..Default::default()
                    },
                    lpAttributeList: list,
                };
                CreateProcessAsUserW(
                    Some(*token),
                    PCWSTR::null(),
                    Some(PWSTR(command.as_mut_ptr())),
                    None,
                    None,
                    true,
                    CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                    Some(environment),
                    PCWSTR::null(),
                    &startup.StartupInfo,
                    &mut info,
                )
            });
            if !environment.is_null() {
                let _ = DestroyEnvironmentBlock(environment);
            }
            DeleteProcThreadAttributeList(list);
            r
        };
        created.map_err(err)?;
        // SAFETY: handles just created for us.
        let (process, _thread) = unsafe { (Owned::new(info.hProcess), Owned::new(info.hThread)) };
        // The end of the pipe is seen when nobody else has it open.
        drop(write);

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let r = read.by_ref().take(max as u64 + 1).read_to_end(&mut out);
            let _ = tx.send(r.map(|_| out));
        });
        let out = rx.recv_timeout(ANSWER);
        // SAFETY: a live process, most likely ended by now.
        let _ = unsafe { TerminateProcess(*process, 1) };
        let out = out.map_err(|_| io::Error::other("no answer in time"))??;
        if out.len() > max {
            return Err(io::Error::other("the answer is too long"));
        }
        Ok(out)
    }

    /// A folder of the session's user.
    pub fn folder(id: &GUID) -> io::Result<PathBuf> {
        let token = match crate::winservice::is_helper() {
            true => Some(user_token()?),
            false => None,
        };
        // SAFETY: a known folder's id, and a live token or none; the string is freed below.
        unsafe {
            let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, token.as_deref().copied())
                .map_err(err)?;
            let path = p.to_string().map(PathBuf::from).map_err(io::Error::other);
            CoTaskMemFree(Some(p.0.cast()));
            path
        }
    }

    /// The user of the session, as SDDL names it.
    pub fn sid() -> io::Result<String> {
        let token = if crate::winservice::is_helper() {
            user_token()?
        } else {
            let mut t = HANDLE::default();
            // SAFETY: this process's pseudo handle; `t` receives a new handle.
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t) }.map_err(err)?;
            // SAFETY: just opened.
            unsafe { Owned::new(t) }
        };
        // TOKEN_USER and the longest SID after it.
        let mut buf = [0u64; 32];
        let mut len = 0;
        let mut text = PWSTR::null();
        // SAFETY: the buffer is aligned and its size given; the SID in it is read while it
        // lives; the string is freed after it is copied.
        unsafe {
            GetTokenInformation(
                *token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                size_of_val(&buf) as u32,
                &mut len,
            )
            .map_err(err)?;
            let user = &*buf.as_ptr().cast::<TOKEN_USER>();
            ConvertSidToStringSidW(user.User.Sid, &mut text).map_err(err)?;
            let s = text.to_string().map_err(io::Error::other);
            LocalFree(Some(HLOCAL(text.0.cast())));
            s
        }
    }
}
