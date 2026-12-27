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
pub use windows_user::{as_user, session, sid};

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
    use std::io;
    use std::path::PathBuf;

    use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
    };
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    use windows::core::{GUID, Owned, PWSTR};

    fn err(e: windows::core::Error) -> io::Error {
        io::Error::other(e.message())
    }

    pub fn session() -> io::Result<u32> {
        let mut id = 0;
        // SAFETY: `id` is an out parameter.
        unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) }.map_err(err)?;
        Ok(id)
    }

    /// The token of the user signed in to this session; needs SYSTEM.
    fn user_token() -> io::Result<Owned<HANDLE>> {
        let mut token = HANDLE::default();
        // SAFETY: `token` receives a new handle.
        unsafe { WTSQueryUserToken(session()?, &mut token) }
            .map_err(|_| io::Error::other("nobody is signed in"))?;
        // SAFETY: just created.
        Ok(unsafe { Owned::new(token) })
    }

    /// Runs `f` as the user of the session.
    pub fn as_user<R>(f: impl FnOnce() -> io::Result<R>) -> io::Result<R> {
        if !crate::winservice::is_helper() {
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
