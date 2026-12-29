use crate::kreide::types::RPG_Client_GlobalVars;
use crate::ui::app::App;
use crate::{get_module_handle, logging, server, subscribers};
use ctor::ctor;
use egui_notify::Toast;
use il2cpp_runtime::api::{ApiIndexTable, il2cpp_domain_get, il2cpp_thread_attach};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::ProcessStatus::{GetModuleInformation, MODULEINFO};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::w;
use std::ffi::c_void;
use std::io::Cursor;
use std::{
    thread::{self},
    time::Duration,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use anyhow::{Context, Result, anyhow};

#[ctor]
fn entry() {
    thread::spawn(|| init());
}

/// Reads `RPG.Client.GlobalVars.s_VersionData` without the `#[il2cpp_field]`
/// wrapper. That static is assigned late during the game's start-up, so a null
/// value only means "not initialised yet"; the wrapper would log it as an ERRO
/// with a misleading `Null pointer dereference` message.
fn try_read_version_data() -> Result<Option<crate::kreide::types::RPG_GameCore_VersionData>> {
    use crate::kreide::types::RPG_GameCore_VersionData;
    use il2cpp_runtime::{Il2CppObject, System_RuntimeType};

    unsafe {
        let runtime_type =
            System_RuntimeType::from_class(RPG_Client_GlobalVars::get_class_static()?)?;
        let field = runtime_type.get_field("s_VersionData")?;
        Ok(match field.get_value(std::ptr::null()) {
            Ok(value) if !value.is_null() => Some(RPG_GameCore_VersionData(value)),
            _ => None,
        })
    }
}

/// Opt-out switch for the `edio11`/egui overlay. Hiding the UI (`hide_ui`) is not
/// enough to stop the Present/WndProc hooks, so this skips `set_overlay` entirely
/// while keeping battle hooks, logging and the local API server working. The UI
/// (including its auto-export hook) is not created in this mode.
fn overlay_disabled() -> bool {
    let env_disabled = match std::env::var("VERITAS_DISABLE_OVERLAY") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    };
    env_disabled || std::path::Path::new("veritas.no_overlay").exists()
}

fn init() {
    logging::MultiLogger::init().unwrap();
    #[cfg(debug_assertions)]
    unsafe {
        windows::Win32::System::Console::AllocConsole().unwrap();
    }

    let mut toasts = Vec::<Toast>::new();
    let plugin_name = format!("{} ({})", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    log::info!("{}", plugin_name);
    match setup_subscribers() {
        Ok(_) => {
            let msg = format!("Core initialized successfully");
            log::info!("{}", msg);
            toasts.push(Toast::success(msg));
        }
        Err(e) => {
            let err_tip = format!("Plugin is incompatible with this version of the game. Check {}/releases for updates.", env!("CARGO_PKG_REPOSITORY"));
            let mut toast = Toast::error(err_tip);
            toast.duration(None);
            toasts.push(toast);

            let err = format!("Core has been disabled: {}", e);
            log::error!("{}", err);
            let mut toast = Toast::error(err);
            toast.duration(None);
            toasts.push(toast);

        }
    };


    thread::spawn(|| server::start_server());

    if overlay_disabled() {
        log::warn!(
            "Overlay disabled by veritas.no_overlay marker or VERITAS_DISABLE_OVERLAY; \
             battle hooks, logging and the API server remain active; UI and auto-export are disabled"
        );
    } else {
        match edio11::set_overlay(
            env!("CARGO_PKG_NAME"),
            Box::new(|ctx| {
                let mut app = Box::new(App::new(ctx.clone()));
                for mut toast in toasts {
                    toast.duration(Some(Duration::from_secs(5)));
                    app.notifs.add(toast);
                }
                app
            }),
        ) {
        Ok(_) => log::info!("Overlay initialized successfully"),
        Err(e) => log::error!("Overlay failed to initialize: {}", e),
        }
    }

    thread::spawn(|| unsafe {
        let domain = il2cpp_domain_get();
        il2cpp_thread_attach(domain);

        // Game version is diagnostics only. `s_VersionData` can be null while the
        // game is still starting, so poll quietly instead of failing/erroring.
        for attempt in 1..=10 {
            thread::sleep(Duration::from_secs(3));

            match try_read_version_data() {
                Ok(Some(version_data)) => {
                    match (
                        version_data.get_MajorVersion(),
                        version_data.get_MinorVersion(),
                        version_data.get_PatchVersion(),
                    ) {
                        (Ok(major), Ok(minor), Ok(patch)) => {
                            log::info!("Game Version: {major}.{minor}.{patch}");
                        }
                        (major, minor, patch) => {
                            log::warn!(
                                "Game VersionData found but version getters failed: major={major:?}, minor={minor:?}, patch={patch:?}"
                            );
                        }
                    }
                    return;
                }
                Ok(None) => {
                    log::debug!("Game VersionData not initialised yet (attempt {attempt}/10)");
                }
                Err(e) => {
                    log::debug!("Game VersionData probe failed (attempt {attempt}/10): {e}");
                }
            }
        }

        log::warn!("Game VersionData unavailable after 30s; continuing without game version");
    });
}


fn get_il2cpp_table_offset() -> Result<usize> {
    unsafe {
        let unityplayer_offset = get_module_handle(w!("UnityPlayer"))
            .map_err(|e| anyhow!(e.to_string()))
            .context("Failed to resolve UnityPlayer module")?;
        let module = windows::Win32::Foundation::HMODULE(unityplayer_offset as *mut c_void);

        let process_handle = GetCurrentProcess();
        let mut lp_mod_info = MODULEINFO::default();

        GetModuleInformation(
            process_handle,
            module,
            &mut lp_mod_info,
            size_of::<MODULEINFO>() as u32,
        )
        .context("Failed to read module information")?;

        let buffer = vec![0u8; lp_mod_info.SizeOfImage as usize];
        let mut bytes_read = 0usize;

        ReadProcessMemory(
            process_handle,
            module.0,
            buffer.as_ptr() as _,
            lp_mod_info.SizeOfImage as usize,
            Some(&mut bytes_read),
        )
        .context("Failed to read module memory")?;

        static PATTERN: &str = "48 8B 05 ? ? ? ? 48 8D 0D ? ? ? ? FF D0";
        let locs = patternscan::scan(Cursor::new(buffer), &PATTERN)
            .context("Failed to scan for il2cpp pattern")?;
        let addr = locs
            .get(0)
            .context("Pattern not found in UnityPlayer module")?
            + module.0 as usize;

        let qword_addr = addr + 7 + std::ptr::read_unaligned((addr + 3) as *const i32) as usize;
        Ok(qword_addr)
    }
}

fn setup_subscribers() -> anyhow::Result<()> {
    unsafe {
        log::info!("Setting up...");

        while GetModuleHandleW(windows::core::w!("GameAssembly")).is_err()
            || GetModuleHandleW(windows::core::w!("UnityPlayer")).is_err()
        {
            thread::sleep(Duration::from_secs(3));
        }

        // IL2CPP API table layout for the current game build (208 callable
        // slots; the method block starts at 127 instead of 116).
        let table = ApiIndexTable {
            il2cpp_assembly_get_image: 22,
            il2cpp_class_get_fields: 31,
            il2cpp_class_get_methods: 35,
            il2cpp_class_get_name: 37,
            il2cpp_class_get_namespace: 39,
            il2cpp_class_get_parent: 40,
            il2cpp_class_from_type: 49,
            il2cpp_class_get_type: 51,
            il2cpp_domain_get: 63,
            il2cpp_domain_get_assemblies: 65,
            il2cpp_field_get_name: 73,
            il2cpp_field_get_offset: 75,
            il2cpp_field_get_type: 76,
            il2cpp_field_get_value_object: 77,
            il2cpp_method_get_return_type: 127,
            il2cpp_method_get_name: 128,
            il2cpp_method_get_param_count: 134,
            il2cpp_method_get_param: 135,
            il2cpp_object_new: 141,
            il2cpp_thread_attach: 165,
            il2cpp_type_get_name: 172,
            il2cpp_image_get_class_count: 180,
            il2cpp_image_get_class: 181,
        };
        il2cpp_runtime::init(get_il2cpp_table_offset()?, table)?;
        subscribers::battle::subscribe()?;
        subscribers::enable_subscribers!()?;
        Ok(())
    }
}
