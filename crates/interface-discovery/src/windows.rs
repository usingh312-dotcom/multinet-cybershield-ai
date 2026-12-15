//! Windows adapter enumeration through `GetAdaptersAddresses` (iphlpapi).
//!
//! The API is read-only. All values come from the OS; nothing is synthesized.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ptr;

use network_core::{
    AdapterCategory, InterfaceDiscovery, NetworkError, NetworkInterface, OperationalStatus,
};
use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetAdaptersAddresses, GetBestRoute, GetIfTable2, GAA_FLAG_INCLUDE_GATEWAYS,
    GAA_FLAG_INCLUDE_PREFIX, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_GATEWAY_ADDRESS_LH,
    IP_ADAPTER_UNICAST_ADDRESS_LH, MIB_IF_TABLE2, MIB_IPFORWARDROW,
};
use windows_sys::Win32::NetworkManagement::Ndis::{
    IfOperStatusDormant, IfOperStatusDown, IfOperStatusLowerLayerDown, IfOperStatusNotPresent,
    IfOperStatusTesting, IfOperStatusUnknown, IfOperStatusUp,
};
use windows_sys::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_channel_number,
    wlan_intf_opcode_current_connection, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory,
    WlanOpenHandle, WlanQueryInterface, WLAN_CONNECTION_ATTRIBUTES, WLAN_INTERFACE_INFO_LIST,
};
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD,
};

use crate::{
    band_from_wifi_channel, classify_if_type, classify_network_interface,
    is_physical_link_with_medium, looks_virtual, AdapterMetadata, MinimizeConnectionsPolicy,
};

/// Queries the Windows IP Helper routing table for the best route to the public internet (8.8.8.8)
/// to determine which local network interface currently holds the primary default route.
pub fn get_default_route_interface_index() -> Option<u32> {
    unsafe {
        let mut best_route: MIB_IPFORWARDROW = std::mem::zeroed();
        // Destination 8.8.8.8 in network byte order: 0x08080808
        let dest: u32 = 0x08080808;
        if GetBestRoute(dest, 0, &mut best_route) == 0 {
            Some(best_route.dwForwardIfIndex)
        } else {
            None
        }
    }
}

pub struct WindowsInterfaceDiscovery;

impl InterfaceDiscovery for WindowsInterfaceDiscovery {
    fn discover_interfaces(&self) -> Result<Vec<NetworkInterface>, NetworkError> {
        enumerate()
    }
}

#[derive(Debug, Clone)]
struct OsProfileInfo {
    os_metered: Option<bool>,
    profile_name: Option<String>,
}

fn normalize_guid_key(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .to_ascii_lowercase()
}

fn query_ndis_physical_media() -> HashMap<u32, i32> {
    let mut media = HashMap::new();
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = ptr::null_mut();
        if GetIfTable2(&mut table) != 0 || table.is_null() {
            return media;
        }
        let rows = std::slice::from_raw_parts(
            (&*table).Table.as_ptr(),
            (&*table).NumEntries as usize,
        );
        for row in rows {
            media.insert(row.InterfaceIndex, row.PhysicalMediumType);
        }
        FreeMibTable(table as *const core::ffi::c_void);
    }
    media
}

fn query_windows_connection_costs_impl() -> HashMap<String, OsProfileInfo> {
    use windows::Networking::Connectivity::{
        NetworkConnectivityLevel, NetworkCostType, NetworkInformation,
    };

    let mut result = HashMap::new();
    if let Ok(profiles) = NetworkInformation::GetConnectionProfiles() {
        for profile in &profiles {
            let Ok(level) = profile.GetNetworkConnectivityLevel() else {
                continue;
            };
            if level == NetworkConnectivityLevel::None {
                continue;
            }
            let Ok(adapter) = profile.NetworkAdapter() else {
                continue;
            };
            let Ok(guid) = adapter.NetworkAdapterId() else {
                continue;
            };
            let guid_key = normalize_guid_key(&format!("{guid:?}"));
            let os_metered = profile
                .GetConnectionCost()
                .ok()
                .and_then(|cost| cost.NetworkCostType().ok())
                .and_then(|cost_type| match cost_type {
                    NetworkCostType::Fixed | NetworkCostType::Variable => Some(true),
                    NetworkCostType::Unrestricted => Some(false),
                    _ => None,
                });
            let profile_name = profile
                .ProfileName()
                .ok()
                .map(|s| s.to_string())
                .filter(|s| !s.trim().is_empty());
            result.insert(
                guid_key,
                OsProfileInfo {
                    os_metered,
                    profile_name,
                },
            );
        }
    }
    result
}

#[derive(Debug, Clone, Default)]
struct WifiConnectionInfo {
    ssid: Option<String>,
    channel: Option<u32>,
    band: Option<String>,
}

fn format_windows_guid(g: &windows_sys::core::GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn query_wifi_connection_details() -> HashMap<String, WifiConnectionInfo> {
    let mut details = HashMap::new();
    unsafe {
        let mut negotiated: u32 = 0;
        let mut handle = ptr::null_mut();
        if WlanOpenHandle(2, ptr::null(), &mut negotiated, &mut handle) != 0 || handle.is_null() {
            return details;
        }

        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = ptr::null_mut();
        if WlanEnumInterfaces(handle, ptr::null(), &mut list_ptr) == 0 && !list_ptr.is_null() {
            let count = (*list_ptr).dwNumberOfItems as usize;
            let infos = std::slice::from_raw_parts((*list_ptr).InterfaceInfo.as_ptr(), count);
            for info in infos {
                if info.isState != wlan_interface_state_connected {
                    continue;
                }
                let guid_key = format_windows_guid(&info.InterfaceGuid);
                let mut entry = WifiConnectionInfo::default();

                let mut attr_size: u32 = 0;
                let mut attr_ptr: *mut core::ffi::c_void = ptr::null_mut();
                let mut value_type = 0i32;
                if WlanQueryInterface(
                    handle,
                    &info.InterfaceGuid,
                    wlan_intf_opcode_current_connection,
                    ptr::null(),
                    &mut attr_size,
                    &mut attr_ptr,
                    &mut value_type,
                ) == 0
                    && !attr_ptr.is_null()
                    && (attr_size as usize) >= std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>()
                {
                    let attrs = &*(attr_ptr as *const WLAN_CONNECTION_ATTRIBUTES);
                    let ssid_len = (attrs.wlanAssociationAttributes.dot11Ssid.uSSIDLength as usize)
                        .min(attrs.wlanAssociationAttributes.dot11Ssid.ucSSID.len());
                    if ssid_len > 0 {
                        let raw = &attrs.wlanAssociationAttributes.dot11Ssid.ucSSID[..ssid_len];
                        let ssid = String::from_utf8_lossy(raw).trim().to_string();
                        if !ssid.is_empty() {
                            entry.ssid = Some(ssid);
                        }
                    }
                    WlanFreeMemory(attr_ptr);
                }

                let mut ch_size: u32 = 0;
                let mut ch_ptr: *mut core::ffi::c_void = ptr::null_mut();
                let mut ch_type = 0i32;
                if WlanQueryInterface(
                    handle,
                    &info.InterfaceGuid,
                    wlan_intf_opcode_channel_number,
                    ptr::null(),
                    &mut ch_size,
                    &mut ch_ptr,
                    &mut ch_type,
                ) == 0
                    && !ch_ptr.is_null()
                    && (ch_size as usize) >= std::mem::size_of::<u32>()
                {
                    let ch = *(ch_ptr as *const u32);
                    if ch > 0 {
                        entry.channel = Some(ch);
                        entry.band = band_from_wifi_channel(ch);
                    }
                    WlanFreeMemory(ch_ptr);
                }

                details.insert(guid_key, entry);
            }
            WlanFreeMemory(list_ptr as *const core::ffi::c_void);
        }

        let _ = WlanCloseHandle(handle, ptr::null());
    }
    details
}

fn read_hklm_dword_readonly(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut hkey: HKEY = ptr::null_mut();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0
            || hkey.is_null()
        {
            return None;
        }
        let mut reg_type: u32 = 0;
        let mut data: u32 = 0;
        let mut data_size: u32 = std::mem::size_of::<u32>() as u32;
        let status = RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            ptr::null(),
            &mut reg_type,
            (&mut data as *mut u32) as *mut u8,
            &mut data_size,
        );
        let _ = RegCloseKey(hkey);
        if status == 0 && reg_type == REG_DWORD && data_size == 4 {
            Some(data)
        } else {
            None
        }
    }
}

/// Read-only inspection of the Windows `fMinimizeConnections` policy (`None` if unset/unavailable).
pub fn query_minimize_simultaneous_connections_policy() -> MinimizeConnectionsPolicy {
    let candidates = [
        (
            "GroupPolicy",
            r"SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy",
            "fMinimizeConnections",
        ),
        (
            "WcmSvcLocal",
            r"SOFTWARE\Policies\Microsoft\Windows\WcmSvc\Local",
            "fMinimizeConnections",
        ),
        (
            "WcmSvcConfig",
            r"SOFTWARE\Microsoft\wcmsvc\wifinetworkmanager\config",
            "MinimizeConnections",
        ),
    ];
    for (src, path, name) in candidates {
        if let Some(val) = read_hklm_dword_readonly(path, name) {
            return MinimizeConnectionsPolicy {
                enabled: Some(val != 0),
                value: Some(val),
                source: Some(src.to_string()),
            };
        }
    }
    MinimizeConnectionsPolicy::default()
}

/// Runs WinRT `NetworkInformation` queries on a single persistent MTA worker thread so COM
/// never initializes/uninitializes repeatedly on shared UI/runtime threads.
fn query_windows_connection_costs() -> HashMap<String, OsProfileInfo> {
    use std::sync::{mpsc, OnceLock};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    static WORKER: OnceLock<mpsc::SyncSender<mpsc::SyncSender<HashMap<String, OsProfileInfo>>>> =
        OnceLock::new();
    let sender = WORKER.get_or_init(|| {
        let (tx, rx) =
            mpsc::sync_channel::<mpsc::SyncSender<HashMap<String, OsProfileInfo>>>(16);
        let _ = std::thread::Builder::new()
            .name("winrt-network-cost".into())
            .spawn(move || {
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                while let Ok(reply) = rx.recv() {
                    let map = query_windows_connection_costs_impl();
                    let _ = reply.send(map);
                }
            });
        tx
    });
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    if sender.send(reply_tx).is_err() {
        return HashMap::new();
    }
    reply_rx.recv().unwrap_or_default()
}

/// Query the OS for every adapter address entry (fast IP Helper + NDIS medium path, zero COM).
pub fn enumerate() -> Result<Vec<NetworkInterface>, NetworkError> {
    Ok(discover_interfaces_internal(false)?
        .into_iter()
        .map(|(iface, _)| iface)
        .collect())
}

/// Query the OS for every adapter together with real NDIS classification and Windows cost flags.
pub fn discover_interfaces_classified(
) -> Result<Vec<(NetworkInterface, AdapterMetadata)>, NetworkError> {
    discover_interfaces_internal(true)
}

fn discover_interfaces_internal(
    include_os_costs: bool,
) -> Result<Vec<(NetworkInterface, AdapterMetadata)>, NetworkError> {
    let mut size: u32 = 16 * 1024;
    let ndis_media = query_ndis_physical_media();
    let wifi_details = if include_os_costs {
        query_wifi_connection_details()
    } else {
        HashMap::new()
    };
    let os_costs = if include_os_costs {
        query_windows_connection_costs()
    } else {
        HashMap::new()
    };
    let default_route_idx = get_default_route_interface_index();
    for _ in 0..5 {
        // `Vec<u64>` guarantees alignment for the adapter structures.
        let mut buffer: Vec<u64> = vec![0; (size as usize).div_ceil(8)];
        let result = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_INCLUDE_PREFIX,
                ptr::null(),
                buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };

        match result {
            0 => {
                let first = buffer.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
                // SAFETY: the OS returned success, so the buffer holds a valid
                // linked list of adapter structures.
                return Ok(unsafe {
                    collect(first, &ndis_media, &os_costs, &wifi_details, default_route_idx)
                });
            }
            ERROR_BUFFER_OVERFLOW => continue,
            code => {
                return Err(NetworkError::Discovery(format!(
                    "GetAdaptersAddresses failed with error code {code}"
                )));
            }
        }
    }

    Err(NetworkError::Discovery(
        "GetAdaptersAddresses buffer sizing did not converge".to_string(),
    ))
}

unsafe fn collect(
    mut current: *const IP_ADAPTER_ADDRESSES_LH,
    ndis_media: &HashMap<u32, i32>,
    os_costs: &HashMap<String, OsProfileInfo>,
    wifi_details: &HashMap<String, WifiConnectionInfo>,
    default_route_idx: Option<u32>,
) -> Vec<(NetworkInterface, AdapterMetadata)> {
    let mut interfaces = Vec::new();
    while !current.is_null() {
        if let Some(interface) =
            convert(current, ndis_media, os_costs, wifi_details, default_route_idx)
        {
            interfaces.push(interface);
        }
        current = (*current).Next as *const IP_ADAPTER_ADDRESSES_LH;
    }
    interfaces
}

unsafe fn convert(
    adapter: *const IP_ADAPTER_ADDRESSES_LH,
    ndis_media: &HashMap<u32, i32>,
    os_costs: &HashMap<String, OsProfileInfo>,
    wifi_details: &HashMap<String, WifiConnectionInfo>,
    default_route_idx: Option<u32>,
) -> Option<(NetworkInterface, AdapterMetadata)> {
    let adapter = &*adapter;

    let interface_index = adapter.Anonymous1.Anonymous.IfIndex;
    let name = wide_string(adapter.FriendlyName);
    let description = wide_string(adapter.Description);

    if interface_index == 0 && name.is_empty() && description.is_empty() {
        return None;
    }

    let id = c_string(adapter.AdapterName);
    let kind = classify_if_type(adapter.IfType);
    let mac_address = mac_string(&adapter.PhysicalAddress, adapter.PhysicalAddressLength);
    let ndis_medium = ndis_media.get(&interface_index).copied();
    let physical = is_physical_link_with_medium(
        kind,
        adapter.IfType,
        adapter.PhysicalAddressLength as usize,
        looks_virtual(&description, &name),
        ndis_medium,
        &name,
        &description,
    );
    let operational_status = map_oper_status(adapter.OperStatus);
    let is_default_route = default_route_idx == Some(interface_index);
    let ipv4_metric = if adapter.Ipv4Metric > 0 {
        Some(adapter.Ipv4Metric)
    } else {
        None
    };

    let iface = NetworkInterface {
        id: id.clone(),
        name,
        description,
        kind,
        if_type: adapter.IfType,
        is_up: operational_status == OperationalStatus::Up,
        operational_status,
        interface_index,
        ipv6_interface_index: adapter.Ipv6IfIndex,
        addresses: unsafe { unicast_addresses(adapter.FirstUnicastAddress) },
        gateways: unsafe { gateway_addresses(adapter.FirstGatewayAddress) },
        mac_address,
        mtu: nonzero_u32(adapter.Mtu),
        transmit_link_speed_bps: nonzero_u64(adapter.TransmitLinkSpeed),
        receive_link_speed_bps: nonzero_u64(adapter.ReceiveLinkSpeed),
        is_physical: physical,
        ipv4_metric,
        is_default_route,
    };
    let guid_key = normalize_guid_key(&id);
    let os_info = os_costs.get(&guid_key);
    let mut meta = classify_network_interface(
        &iface,
        ndis_medium,
        os_info.and_then(|o| o.os_metered),
        os_info.and_then(|o| o.profile_name.clone()),
    );
    if meta.category == AdapterCategory::Wifi && iface.is_up {
        if let Some(w) = wifi_details.get(&guid_key) {
            meta.wifi_ssid = w.ssid.clone();
            meta.wifi_band = w.band.clone();
            meta.wifi_channel = w.channel;
        }
    }
    Some((iface, meta))
}

unsafe fn unicast_addresses(mut address: *mut IP_ADAPTER_UNICAST_ADDRESS_LH) -> Vec<IpAddr> {
    let mut addresses = Vec::new();
    while !address.is_null() {
        let entry = &*address;
        if let Some(ip) = sockaddr_to_ip(entry.Address.lpSockaddr, entry.Address.iSockaddrLength) {
            addresses.push(ip);
        }
        address = entry.Next;
    }
    addresses
}

unsafe fn gateway_addresses(mut address: *mut IP_ADAPTER_GATEWAY_ADDRESS_LH) -> Vec<IpAddr> {
    let mut gateways = Vec::new();
    while !address.is_null() {
        let entry = &*address;
        if let Some(ip) = sockaddr_to_ip(entry.Address.lpSockaddr, entry.Address.iSockaddrLength) {
            gateways.push(ip);
        }
        address = entry.Next;
    }
    gateways
}

unsafe fn sockaddr_to_ip(sockaddr: *const SOCKADDR, length: i32) -> Option<IpAddr> {
    if sockaddr.is_null() || length <= 0 {
        return None;
    }

    match (*sockaddr).sa_family {
        AF_INET if length as usize >= std::mem::size_of::<SOCKADDR_IN>() => {
            let sin = &*(sockaddr as *const SOCKADDR_IN);
            // `S_addr` is stored in network byte order.
            let raw = sin.sin_addr.S_un.S_addr;
            Some(IpAddr::V4(Ipv4Addr::from(u32::from_be(raw))))
        }
        AF_INET6 if length as usize >= std::mem::size_of::<SOCKADDR_IN6>() => {
            let sin6 = &*(sockaddr as *const SOCKADDR_IN6);
            Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.u.Byte)))
        }
        _ => None,
    }
}

unsafe fn wide_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

unsafe fn c_string(ptr: *const u8) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
}

fn mac_string(bytes: &[u8; 8], length: u32) -> Option<String> {
    let length = (length as usize).min(bytes.len());
    if length < 6 {
        return None;
    }
    Some(
        bytes[..length]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

const IF_OPER_STATUS_UP: i32 = IfOperStatusUp;
const IF_OPER_STATUS_DOWN: i32 = IfOperStatusDown;
const IF_OPER_STATUS_TESTING: i32 = IfOperStatusTesting;
const IF_OPER_STATUS_UNKNOWN: i32 = IfOperStatusUnknown;
const IF_OPER_STATUS_DORMANT: i32 = IfOperStatusDormant;
const IF_OPER_STATUS_NOT_PRESENT: i32 = IfOperStatusNotPresent;
const IF_OPER_STATUS_LOWER_LAYER_DOWN: i32 = IfOperStatusLowerLayerDown;

fn map_oper_status(status: i32) -> OperationalStatus {
    match status {
        IF_OPER_STATUS_UP => OperationalStatus::Up,
        IF_OPER_STATUS_DOWN => OperationalStatus::Down,
        IF_OPER_STATUS_TESTING => OperationalStatus::Testing,
        IF_OPER_STATUS_UNKNOWN => OperationalStatus::Unknown,
        IF_OPER_STATUS_DORMANT => OperationalStatus::Dormant,
        IF_OPER_STATUS_NOT_PRESENT => OperationalStatus::NotPresent,
        IF_OPER_STATUS_LOWER_LAYER_DOWN => OperationalStatus::LowerLayerDown,
        _ => OperationalStatus::Unknown,
    }
}

fn nonzero_u32(value: u32) -> Option<u32> {
    (value != 0 && value != u32::MAX).then_some(value)
}

fn nonzero_u64(value: u64) -> Option<u64> {
    (value != 0 && value != u64::MAX).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_real_windows_interfaces() {
        let interfaces = WindowsInterfaceDiscovery
            .discover_interfaces()
            .expect("GetAdaptersAddresses should succeed");

        assert!(
            !interfaces.is_empty(),
            "expected at least one Windows adapter"
        );

        let mut ids = std::collections::HashSet::new();
        for interface in &interfaces {
            assert!(!interface.id.is_empty(), "adapter id must be populated");
            assert!(
                !interface.name.is_empty(),
                "friendly name must be populated"
            );
            assert!(
                interface.interface_index > 0,
                "interface index must be populated"
            );
            assert!(
                ids.insert(interface.id.clone()),
                "adapter ids must be unique"
            );
            println!("{interface:?}");
        }

        assert!(
            interfaces
                .iter()
                .any(|interface| interface.operational_status == OperationalStatus::Up),
            "expected at least one operational adapter"
        );
    }

    #[test]
    fn discovers_at_least_one_address() {
        let interfaces = WindowsInterfaceDiscovery.discover_interfaces().unwrap();
        let with_addresses = interfaces
            .iter()
            .filter(|interface| !interface.addresses.is_empty())
            .count();
        println!("adapters with addresses: {with_addresses}");
        assert!(with_addresses >= 1, "expected at least one adapter address");
    }

    #[test]
    fn inspects_default_route() {
        let default_idx = get_default_route_interface_index();
        println!("default route interface index: {default_idx:?}");
        if let Some(idx) = default_idx {
            assert!(idx > 0);
        }
    }

    #[test]
    fn classifies_real_windows_interfaces_with_os_cost() {
        let items = discover_interfaces_classified().expect("classified discovery should succeed");
        assert!(!items.is_empty());
        for (iface, meta) in &items {
            println!("{} [{}] => {:?}", iface.name, iface.description, meta);
        }
        assert!(items
            .iter()
            .any(|(i, m)| i.is_up && i.is_physical && m.category == network_core::AdapterCategory::Wifi));
    }
}
