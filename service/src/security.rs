//! ACLs for the data directory and the named pipe, and the admin check on pipe clients.

use std::path::Path;

use anyhow::{Context, Result};
use std::path::PathBuf;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::NetworkManagement::NetManagement::{
    LOCALGROUP_MEMBERS_INFO_0, NetApiBufferFree, NetLocalGroupGetMembers,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    ProgressInvokeNever, SDDL_REVISION_1, SE_FILE_OBJECT, TreeResetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, CheckTokenMembership, CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorDacl,
    GetLengthSid, GetSecurityDescriptorOwner, GetTokenInformation, IsWellKnownSid, LookupAccountSidW, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf, SECURITY_ATTRIBUTES,
    SECURITY_MAX_SID_SIZE, SID_NAME_USE, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, READ_CONTROL,
};
use windows::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
use windows::core::{HSTRING, PCWSTR};

/// Data directory: owned by Administrators, SYSTEM and Administrators only
/// (the config holds the token secret).
const DATA_DIR_SDDL: &str = "O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// NT SERVICE\TrustedInstaller.
const TRUSTED_INSTALLER_SID: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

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

/// What [`prepare_data_dir`] did.
#[derive(Debug)]
pub enum Prepared {
    /// The folder is ours and locked down. `reset_error`: resetting the
    /// permissions inside failed (logged; the agent still starts).
    Ready { reset_error: Option<String> },
    /// The folder existed but was made by someone else (a non-administrator
    /// can create folders in ProgramData before the service first starts). It
    /// was moved here, unread, and a fresh one created.
    MovedAside(PathBuf),
}

/// Make sure the data directory belongs to SYSTEM and Administrators before
/// anything is read from or written to it. Call before logging starts (it
/// writes there) and only when elevated.
///
/// A folder whose owner isn't SYSTEM, Administrators, TrustedInstaller or a
/// member of Administrators can't be trusted: whoever made it could have
/// planted a config.toml (their server, their folders), or kept the right to
/// change its permissions and read the token secret. It is moved aside. An
/// existing trusted folder gets its owner and permissions reset all the way
/// down, and any link inside is removed.
pub fn prepare_data_dir(dir: &Path) -> Result<Prepared> {
    backup_core::win::enable_restore_privilege();
    backup_core::win::enable_backup_privilege();
    backup_core::win::enable_take_ownership_privilege();
    let mut moved = None;
    match std::fs::symlink_metadata(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("unable to check {}", dir.display())),
        Ok(md) => {
            use std::os::windows::fs::MetadataExt;
            let plain_dir = md.is_dir() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
            if !plain_dir || !owner_is_trusted(dir)? {
                let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
                let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let aside = dir.with_file_name(format!("{name}.untrusted-{stamp}"));
                std::fs::rename(dir, &aside).with_context(|| {
                    format!("{} was not created by an administrator and could not be moved aside", dir.display())
                })?;
                moved = Some(aside);
            }
        }
    }
    if moved.is_some() || !dir.exists() {
        create_secure_dir(dir)?;
        return Ok(match moved {
            Some(aside) => Prepared::MovedAside(aside),
            None => Prepared::Ready { reset_error: None },
        });
    }
    let reset_error = reset_tree(dir).err().map(|e| format!("{e:#}"));
    Ok(Prepared::Ready { reset_error })
}

/// Create `dir` with the data directory's owner and DACL from the start, so
/// nobody can put anything in it before it is locked down.
fn create_secure_dir(dir: &Path) -> Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let sd = SecurityDescriptor::from_sddl(DATA_DIR_SDDL)?;
    let attrs = sd.attributes();
    let path = HSTRING::from(dir.as_os_str());
    unsafe { CreateDirectoryW(PCWSTR(path.as_ptr()), Some(&attrs)) }
        .with_context(|| format!("unable to create {}", dir.display()))
}

/// Remove links inside `dir`, then give everything in it the Administrators
/// owner and only the permissions inherited from `dir`.
fn reset_tree(dir: &Path) -> Result<()> {
    remove_links(dir)?;
    let sd = SecurityDescriptor::from_sddl(DATA_DIR_SDDL)?;
    unsafe {
        let (mut present, mut defaulted) = (false.into(), false.into());
        let mut dacl: *mut ACL = std::ptr::null_mut();
        GetSecurityDescriptorDacl(sd.as_ptr(), &mut present, &mut dacl, &mut defaulted)?;
        let mut owner = PSID::default();
        GetSecurityDescriptorOwner(sd.as_ptr(), &mut owner, &mut defaulted)?;
        let path = HSTRING::from(dir.as_os_str());
        let err = TreeResetNamedSecurityInfoW(
            PCWSTR(path.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            Some(owner),
            None,
            Some(dacl),
            None,
            false,
            None,
            ProgressInvokeNever,
            None,
        );
        if err.is_err() {
            anyhow::bail!("resetting permissions in {} failed: {:?}", dir.display(), err);
        }
    }
    Ok(())
}

/// Delete every symlink or junction below `dir` (the link, not its target).
fn remove_links(dir: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let md = std::fs::symlink_metadata(&path)?;
        if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            if md.file_attributes() & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                std::fs::remove_dir(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
            tracing::warn!("removed the link {} from the data directory", path.display());
        } else if md.is_dir() {
            remove_links(&path)?;
        }
    }
    Ok(())
}

/// Whether `path` (not followed if it is a link) is owned by SYSTEM,
/// Administrators, TrustedInstaller or a member of Administrators.
fn owner_is_trusted(path: &Path) -> Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    let file = std::fs::OpenOptions::new()
        .access_mode(READ_CONTROL.0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
        .with_context(|| format!("unable to check the owner of {}", path.display()))?;
    unsafe {
        let mut owner = PSID::default();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let err = GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        );
        if err.is_err() {
            anyhow::bail!("unable to read the owner of {}: {:?}", path.display(), err);
        }
        let trusted = IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
            || IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool()
            || sid_string(owner).is_some_and(|s| s == TRUSTED_INSTALLER_SID)
            || is_local_admin(owner);
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        Ok(trusted)
    }
}

fn sid_string(sid: PSID) -> Option<String> {
    unsafe {
        let mut s = windows::core::PWSTR::null();
        ConvertSidToStringSidW(sid, &mut s).ok()?;
        let out = s.to_string().ok();
        let _ = LocalFree(Some(HLOCAL(s.0 as *mut _)));
        out
    }
}

/// Whether `sid` is a direct member of the local Administrators group.
fn is_local_admin(sid: PSID) -> bool {
    unsafe {
        // The group's name is localized: look it up from its SID.
        let mut admins = [0u8; SECURITY_MAX_SID_SIZE as usize];
        let mut len = admins.len() as u32;
        let admins_sid = PSID(admins.as_mut_ptr() as *mut _);
        if CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(admins_sid), &mut len).is_err() {
            return false;
        }
        let (mut name, mut domain) = ([0u16; 256], [0u16; 256]);
        let (mut name_len, mut domain_len) = (name.len() as u32, domain.len() as u32);
        let mut use_ = SID_NAME_USE::default();
        if LookupAccountSidW(
            PCWSTR::null(),
            admins_sid,
            Some(windows::core::PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(windows::core::PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut use_,
        )
        .is_err()
        {
            return false;
        }
        let mut buf: *mut u8 = std::ptr::null_mut();
        let (mut read, mut total) = (0u32, 0u32);
        let status = NetLocalGroupGetMembers(
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
            0,
            &mut buf,
            u32::MAX,
            &mut read,
            &mut total,
            None,
        );
        if status != 0 || buf.is_null() {
            return false;
        }
        let members = std::slice::from_raw_parts(buf as *const LOCALGROUP_MEMBERS_INFO_0, read as usize);
        let found = members.iter().any(|m| EqualSid(m.lgrmi0_sid, sid).is_ok());
        NetApiBufferFree(Some(buf as *const _));
        found
    }
}

/// The user SID (binary) of a token opened with TOKEN_QUERY.
pub fn token_user(token: HANDLE) -> Option<Vec<u8>> {
    unsafe {
        let mut buf = vec![0u64; 64]; // 512 bytes, 8-byte aligned for TOKEN_USER
        let mut len = 0u32;
        GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), (buf.len() * 8) as u32, &mut len).ok()?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let sid = user.User.Sid;
        let n = GetLengthSid(sid) as usize;
        Some(std::slice::from_raw_parts(sid.0 as *const u8, n).to_vec())
    }
}

/// The user SID of the client on the other end of `pipe`. Like
/// [`pipe_client_is_admin`], call it after the client has written.
pub fn pipe_client_user(pipe: HANDLE) -> Option<Vec<u8>> {
    unsafe {
        ImpersonateNamedPipeClient(pipe).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token).is_ok();
        let _ = RevertToSelf();
        if !opened {
            return None;
        }
        let user = token_user(token);
        let _ = CloseHandle(token);
        user
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_folders_are_trusted() {
        // Owned by TrustedInstaller.
        assert!(owner_is_trusted(Path::new(r"C:\Windows")).unwrap());
    }

    #[test]
    fn links_inside_are_removed_not_followed() {
        let root = std::env::temp_dir().join(format!("pbs-agent-links-{}", std::process::id()));
        let victim = std::env::temp_dir().join(format!("pbs-agent-links-victim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&victim);
        std::fs::create_dir_all(root.join("logs")).unwrap();
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), b"keep").unwrap();
        std::fs::write(root.join("config.toml"), b"x").unwrap();
        let ok = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(root.join("logs").join("evil"))
            .arg(&victim)
            .output()
            .unwrap();
        assert!(ok.status.success());
        remove_links(&root).unwrap();
        assert!(!root.join("logs").join("evil").exists());
        assert!(root.join("config.toml").exists());
        assert_eq!(std::fs::read(victim.join("keep.txt")).unwrap(), b"keep", "the link's target is untouched");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&victim);
    }
}
