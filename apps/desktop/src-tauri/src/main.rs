#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn check_single_instance() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::{
        GetLastError, SetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let global_name: Vec<u16> = "Global\\MultiNetCyberShieldAI_SingleInstance_Mutex\0"
        .encode_utf16()
        .collect();
    let mut handle = unsafe { CreateMutexW(std::ptr::null(), 1, global_name.as_ptr()) };
    if handle.is_null() && unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
        unsafe { SetLastError(0) };
        let local_name: Vec<u16> = "Local\\MultiNetCyberShieldAI_SingleInstance_Mutex\0"
            .encode_utf16()
            .collect();
        handle = unsafe { CreateMutexW(std::ptr::null(), 1, local_name.as_ptr()) };
    }

    if handle.is_null() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        None
    } else {
        Some(handle)
    }
}

fn main() {
    #[cfg(windows)]
    let _instance_lock = match check_single_instance() {
        Some(handle) => handle,
        None => {
            eprintln!("MultiNet CyberShield AI is already running. Preventing duplicate instance.");
            return;
        }
    };

    multinet_cybershield_ai_desktop::run();
}
