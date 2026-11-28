//! Windows service plumbing (SCM dispatcher, control handler) and install/uninstall.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::watch;
use tracing::{error, info};
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl,
    ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState,
    ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use agent_common::{APP_NAME, SERVICE_NAME, paths};

use crate::agent::Agent;

define_windows_service!(ffi_service_main, service_main);

/// Hand control to the service control manager. Only returns when the service stops.
pub fn run_dispatcher() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).context("not started by the service control manager")?;
    Ok(())
}

fn service_main(_args: Vec<OsString>) {
    let _guard = crate::logging::init(false);
    if let Err(err) = run_service() {
        error!("service error: {err:#}");
    }
}

fn run_service() -> Result<()> {
    let (stop_tx, stop_rx) = watch::channel(false);
    let handler = move |event| -> ServiceControlHandlerResult {
        match event {
            ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
                let _ = stop_tx.send(true);
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };
    let status = service_control_handler::register(SERVICE_NAME, handler)?;
    let set = |state: ServiceState, accept: ServiceControlAccept, wait: Duration| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: wait,
            process_id: None,
        });
    };

    set(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, Duration::default());
    ensure_delayed_auto_start();
    let result = run_agent(stop_rx);
    set(ServiceState::StopPending, ServiceControlAccept::empty(), Duration::from_secs(30));
    set(ServiceState::Stopped, ServiceControlAccept::empty(), Duration::default());
    result
}

/// Switch our own registration to "Automatic (Delayed Start)" so the agent
/// starts after boot-critical services. The MSI's ServiceConfig table is
/// unreliable, so the service does this itself (LocalSystem may reconfigure it).
fn ensure_delayed_auto_start() {
    let result = (|| -> Result<()> {
        let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
        let service = manager.open_service(SERVICE_NAME, ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_CONFIG)?;
        if service.query_config()?.start_type == ServiceStartType::AutoStart {
            service.set_delayed_auto_start(true)?;
        }
        Ok(())
    })();
    if let Err(err) = result {
        tracing::debug!("could not enable delayed auto-start: {err:#}");
    }
}

/// Run the agent until `stop` fires. Shared by the service and console mode.
pub fn run_agent(mut stop: watch::Receiver<bool>) -> Result<()> {
    info!("{APP_NAME} {} starting (data: {})", agent_common::VERSION, paths::data_dir().display());
    let custom_dir = agent_common::ipc::dev_mode();
    if custom_dir {
        info!("custom PBS_AGENT_DATA_DIR: using the development pipe {}", agent_common::ipc::DEV_PIPE_NAME);
    }
    if !backup_core::win::is_elevated() {
        tracing::warn!("not elevated: data directory ACL not enforced, VSS unavailable");
    } else if custom_dir {
        // Developer override: don't lock the developer out of their own scratch folder.
        tracing::warn!("custom PBS_AGENT_DATA_DIR: data directory ACL not enforced (development only)");
    } else if let Err(err) = crate::security::secure_data_dir(&paths::data_dir()) {
        error!("unable to secure data directory: {err:#}");
    }
    let agent: Arc<Agent> = Agent::load();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    rt.block_on(async {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let sched = tokio::spawn(agent.clone().scheduler(shutdown_rx.clone()));
        let ipc = tokio::spawn({
            let agent = agent.clone();
            async move {
                // Log right away: the service keeps running without IPC, and the
                // tray then reports it as not running.
                if let Err(err) = crate::ipc_server::serve(agent, shutdown_rx).await {
                    error!("IPC server stopped: {err:#}");
                }
            }
        });
        let _ = stop.wait_for(|s| *s).await;
        info!("stopping");
        let _ = shutdown_tx.send(true);
        let _ = sched.await;
        let _ = ipc.await;
    });
    agent.shutdown();
    info!("stopped");
    Ok(())
}

pub fn install() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .context("opening the service manager failed - run this from an elevated (administrator) prompt")?;
    let exe = std::env::current_exe()?;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: APP_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.clone(),
        launch_arguments: vec!["service".into()],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let service = manager.create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS)?;
    service.set_description("Backs up this computer to a Proxmox Backup Server on a schedule.")?;
    let _ = service.set_delayed_auto_start(true);
    let _ = service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(60) },
            ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(300) },
            ServiceAction { action_type: ServiceActionType::None, delay: Duration::default() },
        ]),
    });
    crate::security::secure_data_dir(&paths::data_dir())?;

    // Start the tray app for every user at logon (if it sits next to us).
    let tray = exe.with_file_name("pbs-agent-tray.exe");
    if tray.exists() {
        let hklm = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE);
        let (run, _) = hklm.create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")?;
        run.set_value("PBSAgentTray", &format!("\"{}\" --background", tray.display()))?;
    }

    service.start::<&str>(&[])?;
    println!("Service '{SERVICE_NAME}' installed and started.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("opening the service manager failed - run this from an elevated (administrator) prompt")?;
    let service = manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)?;
    if service.query_status()?.current_state != ServiceState::Stopped {
        let _ = service.stop();
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(500));
            if service.query_status()?.current_state == ServiceState::Stopped {
                break;
            }
        }
    }
    service.delete()?;
    let hklm = winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE);
    if let Ok(run) = hklm.open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", winreg::enums::KEY_SET_VALUE) {
        let _ = run.delete_value("PBSAgentTray");
    }
    println!("Service '{SERVICE_NAME}' removed. Configuration and logs remain in {}", paths::data_dir().display());
    Ok(())
}
