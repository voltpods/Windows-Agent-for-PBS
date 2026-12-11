//! Approval for an unelevated tray window.
//!
//! Changing settings and restoring are admin-only. Rather than a UAC prompt for
//! every save, or a second elevated window, the tray asks for approval once:
//! its elevated helper (after the UAC prompt) sends `Approve { pid }`, and from
//! then on that one tray process may make admin requests. A grant is tied to
//! the process (its id and creation time, so a reused id doesn't inherit it)
//! and ends when the process exits, when it sends `EndApproval` (its window was
//! closed), after `IDLE` without an admin request, or when the service restarts.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::Security::TOKEN_QUERY;
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};

/// A grant lapses after this long without an admin request.
pub const IDLE: Duration = Duration::from_secs(30 * 60);
/// Grants kept at once; the oldest goes first.
const MAX_GRANTS: usize = 8;

/// A process: its id and creation time (100 ns ticks), which together never repeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    pub created: u64,
}

impl Process {
    /// The process with this id, if it is running.
    pub fn open(pid: u32) -> Option<Process> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let (mut created, mut exited, mut kernel, mut user) =
                (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            let ok = GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user).is_ok();
            let _ = CloseHandle(h);
            ok.then_some(Process { pid, created: (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64 })
        }
    }

    /// The process at the other end of a pipe connection.
    pub fn pipe_client(pipe: HANDLE) -> Option<Process> {
        let mut pid = 0u32;
        unsafe { GetNamedPipeClientProcessId(pipe, &mut pid).ok()? };
        Process::open(pid)
    }
}

/// A process as the approval check sees it.
#[derive(Debug, Clone)]
pub struct Identity {
    pub process: Process,
    /// Its program file.
    pub image: PathBuf,
    /// Its user's SID (binary).
    pub user: Vec<u8>,
}

impl Identity {
    /// Read from a single handle, so the answers belong to one process even
    /// if its id is reused meanwhile.
    pub fn of(pid: u32) -> Option<Identity> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let res = (|| {
                let (mut created, mut exited, mut kernel, mut user) =
                    (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
                GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user).ok()?;
                let mut buf = vec![0u16; 1024];
                let mut len = buf.len() as u32;
                QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).ok()?;
                let image = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
                let mut token = HANDLE::default();
                OpenProcessToken(h, TOKEN_QUERY, &mut token).ok()?;
                let user = crate::security::token_user(token);
                let _ = CloseHandle(token);
                Some(Identity {
                    process: Process { pid, created: (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64 },
                    image,
                    user: user?,
                })
            })();
            let _ = CloseHandle(h);
            res
        }
    }
}

/// The tray program that may be approved: the one installed next to this service.
pub fn tray_program() -> Option<PathBuf> {
    std::env::current_exe().ok().map(|exe| exe.with_file_name("pbs-agent-tray.exe"))
}

fn same_file(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Whether the administrator `approver` (SID) may approve `target`: it must be
/// the PBS Agent tray program running as that same administrator. Approving
/// another user's window would hand that user the administrator's rights
/// (for instance a standard user's window, when an administrator typed their
/// password into its UAC prompt).
pub fn check_approvable(target: &Identity, approver: &[u8], tray: &Path) -> Result<(), String> {
    if !same_file(&target.image, tray) {
        return Err(format!("Only the PBS Agent window can be approved, not {}.", target.image.display()));
    }
    if target.user != approver {
        return Err("An administrator can only approve their own PBS Agent window. To change settings or \
                    restore, sign in to Windows as an administrator."
            .into());
    }
    Ok(())
}

struct Grant {
    process: Process,
    last_used: Instant,
}

#[derive(Default)]
pub struct Grants(Vec<Grant>);

impl Grants {
    pub fn allow(&mut self, process: Process, now: Instant) {
        self.0.retain(|g| g.process != process && now - g.last_used < IDLE);
        if self.0.len() >= MAX_GRANTS {
            self.0.remove(0);
        }
        self.0.push(Grant { process, last_used: now });
    }

    /// Whether `process` holds a live grant; using it restarts the idle time.
    pub fn check(&mut self, process: Process, now: Instant) -> bool {
        self.0.retain(|g| now - g.last_used < IDLE);
        match self.0.iter_mut().find(|g| g.process == process) {
            Some(g) => {
                g.last_used = now;
                true
            }
            None => false,
        }
    }

    pub fn end(&mut self, process: Process) {
        self.0.retain(|g| g.process != process);
    }
}

pub static GRANTS: Mutex<Grants> = Mutex::new(Grants(Vec::new()));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_is_tied_to_the_process() {
        let mut g = Grants::default();
        let t = Instant::now();
        let tray = Process { pid: 40, created: 1000 };
        assert!(!g.check(tray, t));
        g.allow(tray, t);
        assert!(g.check(tray, t));
        // Same id, later process: the id was reused.
        assert!(!g.check(Process { pid: 40, created: 2000 }, t));
        assert!(!g.check(Process { pid: 41, created: 1000 }, t));
        g.end(tray);
        assert!(!g.check(tray, t));
    }

    #[test]
    fn grant_lapses_when_idle() {
        let mut g = Grants::default();
        let t = Instant::now();
        let tray = Process { pid: 7, created: 1 };
        g.allow(tray, t);
        // Each use restarts the idle time.
        assert!(g.check(tray, t + IDLE - Duration::from_secs(1)));
        assert!(g.check(tray, t + IDLE + IDLE / 2));
        assert!(!g.check(tray, t + IDLE * 3));
    }

    #[test]
    fn grants_are_bounded() {
        let mut g = Grants::default();
        let t = Instant::now();
        for pid in 0..20 {
            g.allow(Process { pid, created: 0 }, t);
        }
        assert_eq!(g.0.len(), MAX_GRANTS);
        assert!(g.check(Process { pid: 19, created: 0 }, t));
        assert!(!g.check(Process { pid: 0, created: 0 }, t));
    }

    #[test]
    fn approval_needs_the_tray_and_the_same_user() {
        let me = Identity::of(std::process::id()).expect("own process");
        assert_eq!(me.image, std::env::current_exe().unwrap());
        let tray = me.image.clone();
        assert!(check_approvable(&me, &me.user, &tray).is_ok());
        let upper = PathBuf::from(tray.to_string_lossy().to_uppercase());
        assert!(check_approvable(&me, &me.user, &upper).is_ok(), "paths compare case-insensitively");
        assert!(check_approvable(&me, &me.user, Path::new(r"C:\other\pbs-agent-tray.exe")).is_err());
        let mut other_user = me.user.clone();
        *other_user.last_mut().unwrap() ^= 1;
        assert!(check_approvable(&me, &other_user, &tray).is_err(), "another user's window");
    }

    #[test]
    fn finds_this_process() {
        let me = Process::open(std::process::id()).expect("own process");
        assert_eq!(Process::open(std::process::id()), Some(me));
    }

    #[test]
    fn finds_the_pipe_client() {
        use std::os::windows::io::AsRawHandle;
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let name = format!(r"\\.\pipe\pbs-agent-grants-test-{}", std::process::id());
            let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
            let mut client = ClientOptions::new().open(&name).unwrap();
            server.connect().await.unwrap();
            let client_process = Process::pipe_client(HANDLE(server.as_raw_handle() as *mut _));
            assert_eq!(client_process, Process::open(std::process::id()));
            // Impersonation works once the client has written and we've read it.
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            client.write_all(b"x").await.unwrap();
            let mut server = server;
            let mut b = [0u8; 1];
            server.read_exact(&mut b).await.unwrap();
            let user = crate::security::pipe_client_user(HANDLE(server.as_raw_handle() as *mut _));
            assert_eq!(user, Identity::of(std::process::id()).map(|i| i.user), "the approver is identified");
        });
    }
}
