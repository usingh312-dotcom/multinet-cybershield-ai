//! Wintun Virtual Adapter Driver Lifecycle Management.
//!
//! Provides dynamic loading and safe abstraction over WireGuard's authentic `wintun.dll`
//! kernel driver for Windows userspace network tunneling.
//!
//! Enforces:
//! - Static Requested GUID `{e2a7b8c1-5d3e-4f16-8a90-3b4c5d6e7f80}` to preserve a single Windows network profile.
//! - Elevation privilege detection.
//! - Safe ring buffer read/write semantics.
//! - Automatic RAII teardown on Drop.
//! - Seamless fallback to `MockTunDevice` for un-elevated unit and integration testing.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TunError {
    #[error("Wintun driver DLL not found in search paths")]
    DllNotFound,
    #[error("Failed to load Wintun library: {0}")]
    LoadLibraryFailed(String),
    #[error("Missing export symbol {0} in wintun.dll")]
    MissingSymbol(&'static str),
    #[error("Administrative privileges required to create virtual network adapter")]
    NotElevated,
    #[error("Failed to create Wintun adapter: error code {0}")]
    AdapterCreateFailed(u32),
    #[error("Failed to start Wintun session: error code {0}")]
    SessionStartFailed(u32),
    #[error("Packet size {0} exceeds maximum MTU (65535) or invalid")]
    InvalidPacketSize(usize),
    #[error("TUN read timeout or buffer empty")]
    ReadTimeout,
    #[error("TUN device closed")]
    DeviceClosed,
    #[error("Failed to allocate send buffer in Wintun ring")]
    RingBufferFull,
    #[error("Windows IP Helper error: {0}")]
    IpHelperError(String),
}

/// Fixed static GUID for MultiNet CyberShield Wintun adapter:
/// {e2a7b8c1-5d3e-4f16-8a90-3b4c5d6e7f80}
pub const MULTINET_TUN_GUID: windows_sys::core::GUID = windows_sys::core::GUID {
    data1: 0xe2a7b8c1,
    data2: 0x5d3e,
    data3: 0x4f16,
    data4: [0x8a, 0x90, 0x3b, 0x4c, 0x5d, 0x6e, 0x7f, 0x80],
};

pub const DEFAULT_TUN_NAME: &str = "MultiNet CyberShield";
pub const DEFAULT_TUN_TYPE: &str = "MultiNet Tunnel";
pub const DEFAULT_RING_CAPACITY: u32 = 0x800000; // 8 Megabytes

/// Trait abstracting virtual TUN device operations for both real Wintun and mock implementations.
pub trait VirtualTunDevice: Send + Sync {
    /// Reads a single raw IP packet from the virtual interface.
    fn read_packet(&self) -> Result<Vec<u8>, TunError>;
    /// Writes a single raw IP packet into the virtual interface to be consumed by the OS stack.
    fn write_packet(&self, packet: &[u8]) -> Result<(), TunError>;
    /// Returns the interface index assigned by the operating system.
    fn get_interface_index(&self) -> u32;
    /// Returns the adapter friendly name.
    fn get_adapter_name(&self) -> String;
    /// Whether this is a real kernel Wintun adapter.
    fn is_live_wintun(&self) -> bool;
    /// Closes the TUN device.
    fn close(&self);
}

// ---------------------------------------------------------------------------
// Native Wintun C ABI Bindings
// ---------------------------------------------------------------------------

#[cfg(windows)]
extern "system" {
    fn FreeLibrary(hLibModule: windows_sys::Win32::Foundation::HMODULE) -> i32;
}

type WintunAdapterHandle = *mut std::ffi::c_void;
type WintunSessionHandle = *mut std::ffi::c_void;

type FnWintunCreateAdapter = unsafe extern "system" fn(
    name: *const u16,
    tunnel_type: *const u16,
    requested_guid: *const windows_sys::core::GUID,
) -> WintunAdapterHandle;

type FnWintunOpenAdapter = unsafe extern "system" fn(name: *const u16) -> WintunAdapterHandle;

type FnWintunCloseAdapter = unsafe extern "system" fn(adapter: WintunAdapterHandle);

type FnWintunDeleteDriver = unsafe extern "system" fn() -> u32;

type FnWintunGetAdapterLUID =
    unsafe extern "system" fn(adapter: WintunAdapterHandle, luid: *mut u64);

type FnWintunGetRunningDriverVersion = unsafe extern "system" fn() -> u32;

type FnWintunStartSession =
    unsafe extern "system" fn(adapter: WintunAdapterHandle, capacity: u32) -> WintunSessionHandle;

type FnWintunEndSession = unsafe extern "system" fn(session: WintunSessionHandle);

type FnWintunGetReadWaitEvent =
    unsafe extern "system" fn(session: WintunSessionHandle) -> *mut std::ffi::c_void;

type FnWintunReceivePacket =
    unsafe extern "system" fn(session: WintunSessionHandle, packet_size: *mut u32) -> *const u8;

type FnWintunReleaseReceivePacket =
    unsafe extern "system" fn(session: WintunSessionHandle, packet: *const u8);

type FnWintunAllocateSendPacket =
    unsafe extern "system" fn(session: WintunSessionHandle, packet_size: u32) -> *mut u8;

type FnWintunSendPacket =
    unsafe extern "system" fn(session: WintunSessionHandle, packet: *const u8);

#[allow(dead_code)]
struct WintunVTable {
    create_adapter: FnWintunCreateAdapter,
    open_adapter: FnWintunOpenAdapter,
    close_adapter: FnWintunCloseAdapter,
    delete_driver: FnWintunDeleteDriver,
    get_adapter_luid: FnWintunGetAdapterLUID,
    get_running_driver_version: FnWintunGetRunningDriverVersion,
    start_session: FnWintunStartSession,
    end_session: FnWintunEndSession,
    get_read_wait_event: FnWintunGetReadWaitEvent,
    receive_packet: FnWintunReceivePacket,
    release_receive_packet: FnWintunReleaseReceivePacket,
    allocate_send_packet: FnWintunAllocateSendPacket,
    send_packet: FnWintunSendPacket,
}

impl WintunVTable {
    unsafe fn load_from_module(module: *mut std::ffi::c_void) -> Result<Self, TunError> {
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

        unsafe fn get_sym<T>(
            module: *mut std::ffi::c_void,
            name: &'static str,
        ) -> Result<T, TunError> {
            let c_str = std::ffi::CString::new(name).unwrap();
            let proc = GetProcAddress(module as _, c_str.as_ptr() as _);
            if proc.is_none() {
                return Err(TunError::MissingSymbol(name));
            }
            Ok(std::mem::transmute_copy(&proc))
        }

        Ok(Self {
            create_adapter: get_sym(module, "WintunCreateAdapter")?,
            open_adapter: get_sym(module, "WintunOpenAdapter")?,
            close_adapter: get_sym(module, "WintunCloseAdapter")?,
            delete_driver: get_sym(module, "WintunDeleteDriver")?,
            get_adapter_luid: get_sym(module, "WintunGetAdapterLUID")?,
            get_running_driver_version: get_sym(module, "WintunGetRunningDriverVersion")?,
            start_session: get_sym(module, "WintunStartSession")?,
            end_session: get_sym(module, "WintunEndSession")?,
            get_read_wait_event: get_sym(module, "WintunGetReadWaitEvent")?,
            receive_packet: get_sym(module, "WintunReceivePacket")?,
            release_receive_packet: get_sym(module, "WintunReleaseReceivePacket")?,
            allocate_send_packet: get_sym(module, "WintunAllocateSendPacket")?,
            send_packet: get_sym(module, "WintunSendPacket")?,
        })
    }
}

/// Locates `wintun.dll` across standard repository, staging, and installation directories.
pub fn find_wintun_dll() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("wintun.dll"),
        PathBuf::from("drivers/wintun.dll"),
        PathBuf::from("platform/windows/wintun/wintun.dll"),
        PathBuf::from("packaging/staging/wintun.dll"),
        PathBuf::from("C:\\Program Files\\MultiNet CyberShield AI\\wintun.dll"),
        PathBuf::from("C:\\Program Files\\MultiNet CyberShield AI\\drivers\\wintun.dll"),
    ];

    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        let manifest_path = PathBuf::from(manifest_dir);
        candidates.push(manifest_path.join("../../platform/windows/wintun/wintun.dll"));
        candidates.push(manifest_path.join("../../packaging/staging/wintun.dll"));
        candidates.push(manifest_path.join("platform/windows/wintun/wintun.dll"));
        candidates.push(manifest_path.join("packaging/staging/wintun.dll"));
    }

    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("platform/windows/wintun/wintun.dll"));
        candidates.push(cwd.join("packaging/staging/wintun.dll"));
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join("platform/windows/wintun/wintun.dll"));
            candidates.push(parent.join("packaging/staging/wintun.dll"));
            if let Some(grandparent) = parent.parent() {
                candidates.push(grandparent.join("platform/windows/wintun/wintun.dll"));
                candidates.push(grandparent.join("packaging/staging/wintun.dll"));
            }
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("wintun.dll"));
            candidates.push(dir.join("drivers").join("wintun.dll"));
        }
    }

    for path in candidates {
        if path.exists() && path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Checks whether the current process possesses elevated administrative privileges.
pub fn is_elevated_admin() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }

            let mut elevation: TOKEN_ELEVATION = std::mem::zeroed();
            let mut ret_len: u32 = 0;
            let success = GetTokenInformation(
                token,
                TokenElevation,
                &mut elevation as *mut _ as *mut _,
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            );

            CloseHandle(token);
            success != 0 && elevation.TokenIsElevated != 0
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn to_u16_vec(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Real Windows Wintun virtual adapter session.
pub struct WintunDevice {
    name: String,
    _module: *mut std::ffi::c_void,
    vtable: WintunVTable,
    adapter: WintunAdapterHandle,
    session: WintunSessionHandle,
    interface_index: u32,
    closed: AtomicBool,
}

unsafe impl Send for WintunDevice {}
unsafe impl Sync for WintunDevice {}

impl WintunDevice {
    pub fn open_or_create(
        name: &str,
        tunnel_type: &str,
        guid: Option<&windows_sys::core::GUID>,
    ) -> Result<Self, TunError> {
        if !is_elevated_admin() {
            return Err(TunError::NotElevated);
        }

        let dll_path = find_wintun_dll().ok_or(TunError::DllNotFound)?;
        let wide_path = to_u16_vec(dll_path.to_str().unwrap_or("wintun.dll"));

        let module =
            unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(wide_path.as_ptr()) };
        if module.is_null() {
            return Err(TunError::LoadLibraryFailed(format!(
                "LoadLibraryW failed on {}",
                dll_path.display()
            )));
        }

        let vtable = match unsafe { WintunVTable::load_from_module(module as _) } {
            Ok(v) => v,
            Err(e) => {
                unsafe { FreeLibrary(module) };
                return Err(e);
            }
        };

        let wide_name = to_u16_vec(name);
        let wide_type = to_u16_vec(tunnel_type);
        let guid_ptr = guid.unwrap_or(&MULTINET_TUN_GUID);

        // First attempt to create; if it exists, open existing
        let mut adapter =
            unsafe { (vtable.create_adapter)(wide_name.as_ptr(), wide_type.as_ptr(), guid_ptr) };

        if adapter.is_null() {
            adapter = unsafe { (vtable.open_adapter)(wide_name.as_ptr()) };
        }

        if adapter.is_null() {
            unsafe { FreeLibrary(module) };
            return Err(TunError::AdapterCreateFailed(unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            }));
        }

        let session = unsafe { (vtable.start_session)(adapter, DEFAULT_RING_CAPACITY) };
        if session.is_null() {
            unsafe {
                (vtable.close_adapter)(adapter);
                FreeLibrary(module);
            }
            return Err(TunError::SessionStartFailed(unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            }));
        }

        let mut luid: u64 = 0;
        unsafe { (vtable.get_adapter_luid)(adapter, &mut luid) };

        let mut if_index: u32 = 0;
        #[cfg(windows)]
        {
            use windows_sys::Win32::NetworkManagement::IpHelper::ConvertInterfaceLuidToIndex;
            let res = unsafe {
                ConvertInterfaceLuidToIndex(
                    &luid as *const _
                        as *const windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH,
                    &mut if_index,
                )
            };
            if res != 0 {
                tracing::warn!("Failed to map Wintun LUID to interface index: {res}");
            }
        }

        Ok(Self {
            name: name.to_string(),
            _module: module as _,
            vtable,
            adapter,
            session,
            interface_index: if_index,
            closed: AtomicBool::new(false),
        })
    }
}

impl VirtualTunDevice for WintunDevice {
    fn read_packet(&self) -> Result<Vec<u8>, TunError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(TunError::DeviceClosed);
        }

        let mut packet_size: u32 = 0;
        let ptr = unsafe { (self.vtable.receive_packet)(self.session, &mut packet_size) };
        if ptr.is_null() {
            return Err(TunError::ReadTimeout);
        }

        let size = packet_size as usize;
        let packet = unsafe { std::slice::from_raw_parts(ptr, size).to_vec() };
        unsafe { (self.vtable.release_receive_packet)(self.session, ptr) };

        Ok(packet)
    }

    fn write_packet(&self, packet: &[u8]) -> Result<(), TunError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(TunError::DeviceClosed);
        }

        if packet.is_empty() || packet.len() > 65535 {
            return Err(TunError::InvalidPacketSize(packet.len()));
        }

        let ptr = unsafe { (self.vtable.allocate_send_packet)(self.session, packet.len() as u32) };
        if ptr.is_null() {
            return Err(TunError::RingBufferFull);
        }

        unsafe {
            std::ptr::copy_nonoverlapping(packet.as_ptr(), ptr, packet.len());
            (self.vtable.send_packet)(self.session, ptr);
        }

        Ok(())
    }

    fn get_interface_index(&self) -> u32 {
        self.interface_index
    }

    fn get_adapter_name(&self) -> String {
        self.name.clone()
    }

    fn is_live_wintun(&self) -> bool {
        true
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            unsafe {
                (self.vtable.end_session)(self.session);
                (self.vtable.close_adapter)(self.adapter);
            }
        }
    }
}

impl Drop for WintunDevice {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// Mock Virtual TUN Device for Testing & Un-elevated Environments
// ---------------------------------------------------------------------------

/// Thread-safe in-memory virtual TUN device for testing packet flow and pipelines.
#[derive(Debug, Clone)]
pub struct MockTunDevice {
    name: String,
    if_index: u32,
    inbound_queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    outbound_queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    closed: Arc<AtomicBool>,
}

impl Default for MockTunDevice {
    fn default() -> Self {
        Self::new("MockTun-0", 42)
    }
}

impl MockTunDevice {
    pub fn new(name: &str, if_index: u32) -> Self {
        Self {
            name: name.to_string(),
            if_index,
            inbound_queue: Arc::new(Mutex::new(VecDeque::new())),
            outbound_queue: Arc::new(Mutex::new(VecDeque::new())),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Enqueues a packet to be read as if sent by the host operating system.
    pub fn inject_host_packet(&self, packet: Vec<u8>) {
        let mut q = self.inbound_queue.lock().unwrap();
        q.push_back(packet);
    }

    /// Extracts a packet that was delivered back to the operating system.
    pub fn pop_delivered_packet(&self) -> Option<Vec<u8>> {
        let mut q = self.outbound_queue.lock().unwrap();
        q.pop_front()
    }

    pub fn delivered_count(&self) -> usize {
        self.outbound_queue.lock().unwrap().len()
    }
}

impl VirtualTunDevice for MockTunDevice {
    fn read_packet(&self) -> Result<Vec<u8>, TunError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(TunError::DeviceClosed);
        }
        let mut q = self.inbound_queue.lock().unwrap();
        q.pop_front().ok_or(TunError::ReadTimeout)
    }

    fn write_packet(&self, packet: &[u8]) -> Result<(), TunError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(TunError::DeviceClosed);
        }
        if packet.is_empty() || packet.len() > 65535 {
            return Err(TunError::InvalidPacketSize(packet.len()));
        }
        let mut q = self.outbound_queue.lock().unwrap();
        q.push_back(packet.to_vec());
        Ok(())
    }

    fn get_interface_index(&self) -> u32 {
        self.if_index
    }

    fn get_adapter_name(&self) -> String {
        self.name.clone()
    }

    fn is_live_wintun(&self) -> bool {
        false
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_tun_roundtrip() {
        let tun = MockTunDevice::new("test-tun", 101);
        assert_eq!(tun.get_interface_index(), 101);
        assert_eq!(tun.get_adapter_name(), "test-tun");
        assert!(!tun.is_live_wintun());

        // Empty read returns ReadTimeout
        assert!(matches!(tun.read_packet(), Err(TunError::ReadTimeout)));

        // Inject packet and read
        let sample_ip = vec![0x45, 0x00, 0x00, 0x28, 0x01, 0x02];
        tun.inject_host_packet(sample_ip.clone());
        let read = tun.read_packet().unwrap();
        assert_eq!(read, sample_ip);

        // Write packet to OS
        let reply = vec![0x45, 0x00, 0x00, 0x28, 0x02, 0x01];
        tun.write_packet(&reply).unwrap();
        assert_eq!(tun.delivered_count(), 1);
        assert_eq!(tun.pop_delivered_packet().unwrap(), reply);

        // Close device
        tun.close();
        assert!(matches!(tun.read_packet(), Err(TunError::DeviceClosed)));
        assert!(matches!(
            tun.write_packet(&reply),
            Err(TunError::DeviceClosed)
        ));
    }

    #[test]
    fn invalid_packet_sizes_rejected() {
        let tun = MockTunDevice::new("test-tun", 101);
        assert!(matches!(
            tun.write_packet(&[]),
            Err(TunError::InvalidPacketSize(0))
        ));
        let oversized = vec![0u8; 65536];
        assert!(matches!(
            tun.write_packet(&oversized),
            Err(TunError::InvalidPacketSize(65536))
        ));
    }

    #[test]
    fn wintun_dll_is_found_in_repository() {
        let found = find_wintun_dll();
        assert!(
            found.is_some(),
            "wintun.dll must be found in staging or platform paths"
        );
        let path = found.unwrap();
        assert!(path.exists());
    }
}
