//! The Glide Windows service (LocalSystem): relay listener, sessions,
//! control pipe for the tray, and automatic updates.

use super::agent::AgentBackend;
use crate::config::ConfigStore;
use crate::server::Host;
use anyhow::Result;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::{define_windows_service, service_dispatcher};

pub const SERVICE_NAME: &str = "Glide";

define_windows_service!(ffi_service_main, service_main);

pub fn run_dispatcher() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)?;
    Ok(())
}

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = run_service() {
        tracing::error!("service failed: {e:#}");
    }
}

fn status(state: ServiceState, accept: ServiceControlAccept, code: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(code),
        checkpoint: 0,
        wait_hint: Duration::from_secs(5),
        process_id: None,
    }
}

fn run_service() -> Result<()> {
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let handler = move |control| -> ServiceControlHandlerResult {
        match control {
            ServiceControl::Stop | ServiceControl::Shutdown | ServiceControl::Preshutdown => {
                let _ = stop_tx.send(());
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };
    let handle = service_control_handler::register(SERVICE_NAME, handler)?;
    handle.set_service_status(status(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, 0))?;

    glide_core::install_crypto_provider();
    // 1 ms timer resolution so tokio/QUIC timers in the service process never
    // quantize to Windows' 15.6 ms default tick.
    unsafe {
        windows::Win32::Media::timeBeginPeriod(1);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let store = ConfigStore::open(&super::data_dir().join("config.json"))?;
    tracing::info!("Glide {} service started, ID {}", glide_core::VERSION, store.snapshot().host_id);
    let host = Host::new(store, Arc::new(AgentBackend::new()));
    rt.spawn(host.clone().run());
    super::control::spawn_server(host.clone());
    super::update::spawn_checker(host.clone());
    super::selfcheck::spawn(host.clone());
    std::thread::Builder::new().name("setup".into()).spawn(|| {
        // Reachable with the lid closed or idle, as chosen for Glide.
        super::power::keep_on_with_lid_closed();
        super::power::stay_awake();
        // The virtual display a session shows the desktop on (installed off).
        match super::vdisplay::install() {
            Ok(()) => tracing::info!("virtual display ready"),
            Err(e) => tracing::warn!("virtual display unavailable: {e:#}"),
        }
        // Built-in virtual microphone cable (Microsoft-attestation-signed).
        match super::vaudio::install() {
            Ok(true) => tracing::info!("virtual audio ready"),
            Ok(false) => tracing::info!("virtual audio skipped on this OS/architecture"),
            Err(e) => tracing::warn!("virtual audio unavailable: {e:#}"),
        }
        // Pre-register Glide Camera so Teams sees it before the first session.
        super::devices::prewarm_camera();
    })?;

    let _ = stop_rx.recv();
    host.disconnect("The PC is shutting down");
    std::thread::sleep(Duration::from_millis(400));
    unsafe {
        windows::Win32::Media::timeEndPeriod(1);
    }
    handle.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty(), 0))?;
    Ok(())
}

/// Used by the updater: exit so the service control manager restarts us
/// from the new executable (failure actions are configured by the installer).
pub fn restart_for_update() -> ! {
    std::process::exit(3)
}

#[allow(dead_code)]
pub fn open_store() -> Result<Arc<ConfigStore>> {
    ConfigStore::open(&super::data_dir().join("config.json"))
}
