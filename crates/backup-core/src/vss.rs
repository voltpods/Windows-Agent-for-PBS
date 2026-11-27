//! Volume Shadow Copy (VSS) snapshots.
//!
//! `IVssBackupComponents` is not part of the Win32 metadata used by
//! windows-rs, so its vtable is declared here by hand, in the exact method
//! order of `vsbackup.h` (Windows SDK 10.0.26100). Only the methods we call
//! are typed; the others are placeholders that keep the offsets right.
//!
//! The snapshots are created in the non-persistent `VSS_CTX_BACKUP` context:
//! Windows deletes them automatically when the components object is
//! released, including when the process crashes.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use tracing::{debug, info, warn};
use windows::Win32::Storage::FileSystem::GetVolumePathNameW;
use windows::Win32::Storage::Vss::{IVssAsync, VSS_SNAPSHOT_PROP};
use windows::Win32::System::Com::{
    CoInitializeEx, CoInitializeSecurity, COINIT_MULTITHREADED, EOAC_DYNAMIC_CLOAKING,
    RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_IMP_LEVEL_IDENTIFY,
};
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR};

type Fp = usize; // unused vtable slot

#[repr(C)]
#[allow(non_snake_case)]
struct IVssBackupComponentsVtbl {
    QueryInterface: Fp,
    AddRef: Fp,
    Release: unsafe extern "system" fn(*mut c_void) -> u32,
    GetWriterComponentsCount: Fp,
    GetWriterComponents: Fp,
    InitializeForBackup: unsafe extern "system" fn(*mut c_void, *const u16) -> HRESULT,
    SetBackupState: unsafe extern "system" fn(*mut c_void, bool, bool, i32, bool) -> HRESULT,
    InitializeForRestore: Fp,
    SetRestoreState: Fp,
    GatherWriterMetadata: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    GetWriterMetadataCount: Fp,
    GetWriterMetadata: Fp,
    FreeWriterMetadata: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    AddComponent: Fp,
    PrepareForBackup: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    AbortBackup: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    GatherWriterStatus: Fp,
    GetWriterStatusCount: Fp,
    FreeWriterStatus: Fp,
    GetWriterStatus: Fp,
    SetBackupSucceeded: Fp,
    SetBackupOptions: Fp,
    SetSelectedForRestore: Fp,
    SetRestoreOptions: Fp,
    SetAdditionalRestores: Fp,
    SetPreviousBackupStamp: Fp,
    SaveAsXML: Fp,
    BackupComplete: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    AddAlternativeLocationMapping: Fp,
    AddRestoreSubcomponent: Fp,
    SetFileRestoreStatus: Fp,
    AddNewTarget: Fp,
    SetRangesFilePath: Fp,
    PreRestore: Fp,
    PostRestore: Fp,
    SetContext: unsafe extern "system" fn(*mut c_void, i32) -> HRESULT,
    StartSnapshotSet: unsafe extern "system" fn(*mut c_void, *mut GUID) -> HRESULT,
    AddToSnapshotSet: unsafe extern "system" fn(*mut c_void, *const u16, GUID, *mut GUID) -> HRESULT,
    DoSnapshotSet: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    DeleteSnapshots: Fp,
    ImportSnapshots: Fp,
    BreakSnapshotSet: Fp,
    GetSnapshotProperties: unsafe extern "system" fn(*mut c_void, GUID, *mut VSS_SNAPSHOT_PROP) -> HRESULT,
}

#[link(name = "vssapi")]
unsafe extern "system" {
    fn CreateVssBackupComponentsInternal(pp: *mut *mut c_void) -> HRESULT;
    fn VssFreeSnapshotPropertiesInternal(prop: *mut VSS_SNAPSHOT_PROP);
}

const VSS_CTX_BACKUP: i32 = 0;
const VSS_BT_COPY: i32 = 5;
const VSS_S_ASYNC_FINISHED: HRESULT = HRESULT(0x0004_230A);
const VSS_E_UNEXPECTED_PROVIDER_ERROR: i32 = 0x8004_230Fu32 as i32;

struct Components(*mut c_void);

impl Components {
    fn vtbl(&self) -> &IVssBackupComponentsVtbl {
        unsafe { &**(self.0 as *mut *const IVssBackupComponentsVtbl) }
    }
}

impl Drop for Components {
    fn drop(&mut self) {
        unsafe { (self.vtbl().Release)(self.0) };
    }
}

fn check(hr: HRESULT, what: &str) -> Result<()> {
    if hr.is_ok() {
        Ok(())
    } else {
        Err(anyhow!("{what} failed: {}", describe_hresult(hr)))
    }
}

fn describe_hresult(hr: HRESULT) -> String {
    let code = hr.0 as u32;
    let name = match code {
        0x8000_4005 => Some("E_FAIL"),
        0x8007_0005 => Some("access denied - run as administrator or as the service"),
        0x8004_2301 => Some("VSS_E_BAD_STATE"),
        0x8004_230C => Some("VSS_E_VOLUME_NOT_SUPPORTED"),
        0x8004_2312 => Some("VSS_E_MAXIMUM_NUMBER_OF_VOLUMES_REACHED"),
        0x8004_2316 => Some("VSS_E_SNAPSHOT_SET_IN_PROGRESS (another backup is running)"),
        0x8004_2317 => Some("VSS_E_MAXIMUM_NUMBER_OF_SNAPSHOTS_REACHED"),
        0x8004_230F => Some("VSS_E_UNEXPECTED_PROVIDER_ERROR"),
        0x8004_2318 => Some("VSS_E_WRITER_INFRASTRUCTURE"),
        0x8004_2319 => Some("VSS_E_WRITER_NOT_RESPONDING"),
        0x8004_231F => Some("VSS_E_INSUFFICIENT_STORAGE (not enough shadow storage)"),
        _ => None,
    };
    match name {
        Some(n) => format!("0x{code:08X} ({n})"),
        None => format!("0x{code:08X} ({})", windows::core::Error::from_hresult(hr).message()),
    }
}

fn wait_async(ptr: *mut c_void, what: &str) -> Result<()> {
    if ptr.is_null() {
        bail!("{what}: no async object returned");
    }
    let async_op = unsafe { IVssAsync::from_raw(ptr) };
    unsafe { async_op.Wait(u32::MAX) }.with_context(|| format!("{what}: wait failed"))?;
    let mut hr = HRESULT(0);
    unsafe { async_op.QueryStatus(&mut hr, std::ptr::null_mut()) }
        .with_context(|| format!("{what}: query status failed"))?;
    if hr != VSS_S_ASYNC_FINISHED && hr.is_err() {
        bail!("{what} failed: {}", describe_hresult(hr));
    }
    Ok(())
}

/// Initialise COM (multi-threaded) on the current thread and set process-wide
/// COM security as VSS requires. Safe to call more than once.
pub fn init_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // RPC_E_TOO_LATE if already initialised - ignored.
        let _ = CoInitializeSecurity(
            None,
            -1,
            None,
            None,
            RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
            RPC_C_IMP_LEVEL_IDENTIFY,
            None,
            EOAC_DYNAMIC_CLOAKING,
            None,
        );
    }
}

/// Volume mount point (e.g. `C:\`) that contains `path`.
pub fn volume_of(path: &Path) -> Result<String> {
    let wide = HSTRING::from(path.as_os_str());
    let mut buf = [0u16; 1024];
    unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut buf) }
        .with_context(|| format!("unable to determine volume of {path:?}"))?;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let mut s = String::from_utf16_lossy(&buf[..len]);
    if !s.ends_with('\\') {
        s.push('\\');
    }
    Ok(s)
}

/// A set of shadow copies, one per volume. Dropping it releases (deletes) them.
pub struct VssSnapshot {
    comps: Option<Components>,
    /// volume (`C:\`) -> shadow device (`\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy7`)
    devices: BTreeMap<String, String>,
    completed: bool,
}

// The components object lives in the MTA; all calls happen on MTA threads.
unsafe impl Send for VssSnapshot {}

impl VssSnapshot {
    /// Create shadow copies for all given volumes (`C:\`, `D:\`, ...).
    /// The current thread must have called [`init_com`].
    pub fn create(volumes: &[String]) -> Result<VssSnapshot> {
        let mut raw = std::ptr::null_mut();
        check(unsafe { CreateVssBackupComponentsInternal(&mut raw) }, "CreateVssBackupComponents")?;
        let comps = Components(raw);
        let v = comps.vtbl();
        let this = comps.0;

        unsafe {
            check((v.InitializeForBackup)(this, std::ptr::null()), "InitializeForBackup")?;
            check((v.SetContext)(this, VSS_CTX_BACKUP), "SetContext")?;
            check((v.SetBackupState)(this, false, false, VSS_BT_COPY, false), "SetBackupState")?;

            let mut op = std::ptr::null_mut();
            check((v.GatherWriterMetadata)(this, &mut op), "GatherWriterMetadata")?;
            wait_async(op, "GatherWriterMetadata")?;
            let _ = (v.FreeWriterMetadata)(this);

            let mut set_id = GUID::zeroed();
            check((v.StartSnapshotSet)(this, &mut set_id), "StartSnapshotSet")?;

            let mut ids = Vec::new();
            for vol in volumes {
                let wide: Vec<u16> = vol.encode_utf16().chain(std::iter::once(0)).collect();
                let mut snap_id = GUID::zeroed();
                let hr = (v.AddToSnapshotSet)(this, wide.as_ptr(), GUID::zeroed(), &mut snap_id);
                if hr.0 == VSS_E_UNEXPECTED_PROVIDER_ERROR {
                    warn!("VSS provider error adding {vol}");
                }
                check(hr, &format!("AddToSnapshotSet({vol})"))?;
                ids.push((vol.clone(), snap_id));
            }

            let mut op = std::ptr::null_mut();
            check((v.PrepareForBackup)(this, &mut op), "PrepareForBackup")?;
            if let Err(err) = wait_async(op, "PrepareForBackup") {
                let _ = (v.AbortBackup)(this);
                return Err(err);
            }

            info!("creating VSS snapshot of {}", volumes.join(", "));
            let mut op = std::ptr::null_mut();
            check((v.DoSnapshotSet)(this, &mut op), "DoSnapshotSet")?;
            if let Err(err) = wait_async(op, "DoSnapshotSet") {
                let _ = (v.AbortBackup)(this);
                return Err(err);
            }

            let mut devices = BTreeMap::new();
            for (vol, id) in ids {
                let mut prop: VSS_SNAPSHOT_PROP = std::mem::zeroed();
                check((v.GetSnapshotProperties)(this, id, &mut prop), "GetSnapshotProperties")?;
                let dev = windows::core::PWSTR(prop.m_pwszSnapshotDeviceObject).to_string().unwrap_or_default();
                VssFreeSnapshotPropertiesInternal(&mut prop);
                if dev.is_empty() {
                    bail!("VSS returned no device for {vol}");
                }
                debug!("shadow copy of {vol} is {dev}");
                devices.insert(vol, dev);
            }

            Ok(VssSnapshot { comps: Some(comps), devices, completed: false })
        }
    }

    /// Map a live path (`C:\Users\x`) to its location inside the snapshot.
    pub fn map_path(&self, path: &Path) -> Result<PathBuf> {
        let vol = volume_of(path)?;
        let dev = self
            .devices
            .get(&vol)
            .ok_or_else(|| anyhow!("volume {vol} is not part of the snapshot"))?;
        let full = path.to_string_lossy();
        let rest = full
            .get(vol.len()..)
            .filter(|_| full.to_lowercase().starts_with(&vol.to_lowercase()))
            .ok_or_else(|| anyhow!("{full} is not on {vol}"))?;
        Ok(PathBuf::from(format!("{dev}\\{rest}")))
    }

    /// Tell VSS the backup finished (lets writers update their state), then release.
    pub fn complete(mut self) -> Result<()> {
        if let Some(comps) = &self.comps {
            let v = comps.vtbl();
            let mut op = std::ptr::null_mut();
            unsafe {
                check((v.BackupComplete)(comps.0, &mut op), "BackupComplete")?;
                wait_async(op, "BackupComplete")?;
            }
        }
        self.completed = true;
        self.comps = None;
        Ok(())
    }
}

impl Drop for VssSnapshot {
    fn drop(&mut self) {
        if let Some(comps) = self.comps.take() {
            if !self.completed {
                unsafe {
                    let _ = (comps.vtbl().AbortBackup)(comps.0);
                }
            }
            drop(comps);
            debug!("VSS snapshot released");
        }
    }
}

/// Collect the distinct volumes of the given source paths.
pub fn volumes_for(paths: &[PathBuf]) -> Result<Vec<String>> {
    let mut vols: Vec<String> = Vec::new();
    for p in paths {
        let v = volume_of(p)?;
        if !vols.iter().any(|x| x.eq_ignore_ascii_case(&v)) {
            vols.push(v);
        }
    }
    Ok(vols)
}
