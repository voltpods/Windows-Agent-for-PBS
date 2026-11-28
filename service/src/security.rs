//! ACLs for the data directory and the named pipe, and the admin check on pipe clients.

use std::path::Path;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, CheckTokenMembership, CreateWellKnownSid, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf, SECURITY_ATTRIBUTES,
    SECURITY_MAX_SID_SIZE, TOKEN_QUERY, WinBuiltinAdministratorsSid,
};
use windows::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
use windows::core::{HSTRING, PCWSTR};

/// Data directory: SYSTEM and Administrators only (the config holds the token secret).
const DATA_DIR_SDDL: &str = "D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Pipe: SYSTEM/Administrators full access, interactive users read/write.
/// The IU mask is `ipc::PIPE_CLIENT_ACCESS`, not GRGW: GENERIC_WRITE on a pipe
/// includes FILE_CREATE_PIPE_INSTANCE, which would let any user add their own
/// server instances and receive the tray's requests.
/// OW (owner rights) lets whoever created the pipe add instances: SYSTEM for
/// the service, the developer for an unelevated `run`.
pub const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12018b;;;IU)";

/// An owned security descriptor parsed from SDDL.
pub struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    pub fn from_sddl(sddl: &str) -> Result<Self> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let s = HSTRING::from(sddl);
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(s.as_ptr()), SDDL_REVISION_1, &mut sd, None)
                .context("invalid SDDL")?;
        }
        Ok(Self(sd))
    }

    pub fn as_ptr(&self) -> PSECURITY_DESCRIPTOR {
        self.0
    }

    /// SECURITY_ATTRIBUTES pointing at this descriptor (must not outlive it).
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

unsafe impl Send for SecurityDescriptor {}
unsafe impl Sync for SecurityDescriptor {}

/// Restrict `dir` (and everything inside, via inheritance) to SYSTEM and Administrators.
pub fn secure_data_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let sd = SecurityDescriptor::from_sddl(DATA_DIR_SDDL)?;
    unsafe {
        let mut present = false.into();
        let mut defaulted = false.into();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        GetSecurityDescriptorDacl(sd.as_ptr(), &mut present, &mut dacl, &mut defaulted)?;
        let path = HSTRING::from(dir.as_os_str());
        let err = SetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl),
            None,
        );
        if err.is_err() {
            anyhow::bail!("SetNamedSecurityInfo failed: {:?}", err);
        }
    }
    Ok(())
}

/// Whether the client on the other end of `pipe` is an (elevated) administrator or SYSTEM.
/// Must be called after the client has written data to the pipe.
pub fn pipe_client_is_admin(pipe: HANDLE) -> bool {
    unsafe {
        if ImpersonateNamedPipeClient(pipe).is_err() {
            return false;
        }
        let mut token = HANDLE::default();
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token).is_ok();
        let _ = RevertToSelf();
        if !opened {
            return false;
        }

        let mut sid_buf = [0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut sid_len = sid_buf.len() as u32;
        let sid = PSID(sid_buf.as_mut_ptr() as *mut _);
        let mut is_member = false.into();
        let ok = CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(sid), &mut sid_len).is_ok()
            && CheckTokenMembership(Some(token), sid, &mut is_member).is_ok();
        let _ = CloseHandle(token);
        ok && is_member.as_bool()
    }
}
