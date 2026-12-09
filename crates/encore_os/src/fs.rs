//! Directories for what the user's own processes keep, whatever rights each
//! runs with.

use std::io;
use std::path::Path;

/// Creates `dir`, with its parents, as a directory the user's processes can
/// use, and everything made in it after: on Windows, it is given a protected
/// DACL granting the user and the system full control, inherited by all it
/// comes to hold. One that exists already is made so too. On Unix it is
/// created as `create_dir_all` creates it.
///
/// On Windows, what a directory holds inherits its ACL, and a process gives
/// what it makes its own default only when there is nothing to inherit. A
/// directory under one that passes nothing on, such as
/// [`create_private_dir`](crate::ipc::create_private_dir)'s, is then made
/// with the default of whichever process makes it, which one that drops its
/// administrative rights can't always use: Postgres, whose restricted
/// `initdb` makes directories it can't then enter.
pub fn create_user_dir(dir: impl AsRef<Path>) -> io::Result<()> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    #[cfg(windows)]
    windows::grant_user_inheritably(dir)?;
    Ok(())
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetTokenInformation, PROTECTED_DACL_SECURITY_INFORMATION,
        SetFileSecurityW, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Gives `dir` a protected DACL granting the current user (SY being the
    /// system) full control, inherited by the files and directories it holds.
    pub(super) fn grant_user_inheritably(dir: &Path) -> io::Result<()> {
        let sid = current_user_sid()?;
        let sddl = format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)");
        let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: SDDL is terminated, and descriptor receives the allocated result.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: path is terminated and descriptor is valid until LocalFree below.
        let result = unsafe {
            SetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor,
            )
        };
        let error = (result == 0).then(io::Error::last_os_error);
        // SAFETY: the conversion allocates using LocalAlloc; free exactly once.
        unsafe { LocalFree(descriptor) };
        error.map_or(Ok(()), Err)
    }

    /// The SID of the user this process runs as, as a string (`S-1-5-…`).
    fn current_user_sid() -> io::Result<String> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the pseudo handle needs no closing; token receives a handle
        // that is closed below.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let sid = token_user_sid(token);
        // SAFETY: token is the handle opened above, closed exactly once.
        unsafe { CloseHandle(token) };
        sid
    }

    fn token_user_sid(token: HANDLE) -> io::Result<String> {
        let mut len = 0u32;
        // SAFETY: a null buffer of length 0 only asks for the length needed.
        unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
        // u64s, so that the TOKEN_USER at its start is aligned.
        let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: buffer is writable for len bytes.
        if unsafe {
            GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: GetTokenInformation filled the buffer with a TOKEN_USER,
        // whose SID points into the same buffer.
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let mut string = std::ptr::null_mut();
        // SAFETY: the SID is valid while buffer lives; string receives a
        // LocalAlloc'd, terminated string, freed below.
        if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut string) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: string is terminated, so its length is found before its end.
        let len = (0..)
            .take_while(|&i| unsafe { *string.add(i) } != 0)
            .count();
        // SAFETY: string is valid for len u16s.
        let sid = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(string, len) });
        // SAFETY: allocated by ConvertSidToStringSidW; freed exactly once.
        unsafe { LocalFree(string.cast()) };
        Ok(sid)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_user_dir_is_made_with_its_parents_and_holds_what_is_made_in_it() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("a").join("b");
        super::create_user_dir(&dir).unwrap();
        // Made again, it stays as it is.
        super::create_user_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("c")).unwrap();
        std::fs::write(dir.join("c").join("d"), "d").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("c").join("d")).unwrap(),
            "d"
        );
    }
}
