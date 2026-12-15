//! interface-discovery — real Windows network adapter enumeration via the
//! IP Helper API (`GetAdaptersAddresses`). No system mutations.

use network_core::{
    friendly_connection_label, AdapterCategory, InterfaceDiscovery, InterfaceKind, MeteredSource,
    NetworkError, NetworkInterface,
};
use serde::{Deserialize, Serialize};

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::{
    discover_interfaces_classified as discover_windows_classified,
    get_default_route_interface_index,
    query_minimize_simultaneous_connections_policy as query_windows_minimize_policy,
    WindowsInterfaceDiscovery,
};

#[cfg(not(windows))]
pub fn get_default_route_interface_index() -> Option<u32> {
    None
}

/// Fallback used on non-Windows targets. Real discovery is Windows-only in
/// this stage; it never fabricates interfaces.
#[cfg(not(windows))]
pub struct WindowsInterfaceDiscovery;

#[cfg(not(windows))]
impl InterfaceDiscovery for WindowsInterfaceDiscovery {
    fn discover_interfaces(&self) -> Result<Vec<NetworkInterface>, NetworkError> {
        Err(NetworkError::UnsupportedPlatform(
            "interface discovery is implemented for Windows only".to_string(),
        ))
    }
}

pub const NDIS_PHYSICAL_MEDIUM_WIRELESS_LAN: i32 = 1;
pub const NDIS_PHYSICAL_MEDIUM_WIRELESS_WAN: i32 = 8;
pub const NDIS_PHYSICAL_MEDIUM_NATIVE_802_11: i32 = 9;
pub const NDIS_PHYSICAL_MEDIUM_BLUETOOTH: i32 = 10;
pub const NDIS_PHYSICAL_MEDIUM_802_3: i32 = 14;

/// Read-only state of Windows "Minimize the number of simultaneous connections to the Internet or a Windows Domain" policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct MinimizeConnectionsPolicy {
    pub enabled: Option<bool>,
    pub value: Option<u32>,
    pub source: Option<String>,
}

/// Derives approximate Wi-Fi radio frequency band from the 802.11 channel number reported by WLAN API.
pub fn band_from_wifi_channel(channel: u32) -> Option<String> {
    match channel {
        1..=14 => Some("2.4 GHz".to_string()),
        32..=177 => Some("5 GHz".to_string()),
        178..=233 => Some("6 GHz".to_string()),
        _ => None,
    }
}

/// Read-only query of Windows `fMinimizeConnections` policy (`None` when unavailable or unset).
pub fn query_minimize_simultaneous_connections_policy() -> MinimizeConnectionsPolicy {
    #[cfg(windows)]
    {
        query_windows_minimize_policy()
    }
    #[cfg(not(windows))]
    {
        MinimizeConnectionsPolicy::default()
    }
}

/// Additional OS-derived classification and cost metadata accompanying a `NetworkInterface`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AdapterMetadata {
    pub category: AdapterCategory,
    pub friendly_name: String,
    pub os_metered: Option<bool>,
    pub profile_name: Option<String>,
    pub ndis_physical_medium: Option<i32>,
    pub wifi_ssid: Option<String>,
    pub wifi_band: Option<String>,
    pub wifi_channel: Option<u32>,
}

/// Effective limited-data status resolved from OS cost, adapter category default, and user override.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MeteredResolution {
    pub is_metered: bool,
    pub source: MeteredSource,
    pub default_metered: bool,
}

pub fn resolve_metered_status(
    category: AdapterCategory,
    os_metered: Option<bool>,
    user_override: Option<bool>,
) -> MeteredResolution {
    let default_metered = category.is_default_metered() || os_metered == Some(true);
    let source = if user_override.is_some() {
        MeteredSource::UserOverride
    } else if os_metered.is_some() {
        MeteredSource::OsFlag
    } else {
        MeteredSource::Unknown
    };
    MeteredResolution {
        is_metered: user_override.unwrap_or(default_metered),
        source,
        default_metered,
    }
}

/// Convenience wrapper around the platform discovery implementation.
pub fn discover_interfaces() -> Result<Vec<NetworkInterface>, NetworkError> {
    WindowsInterfaceDiscovery.discover_interfaces()
}

/// Returns physical + virtual interfaces together with real OS classification and network cost metadata.
pub fn discover_interfaces_classified(
) -> Result<Vec<(NetworkInterface, AdapterMetadata)>, NetworkError> {
    #[cfg(windows)]
    {
        discover_windows_classified()
    }
    #[cfg(not(windows))]
    {
        Err(NetworkError::UnsupportedPlatform(
            "interface discovery is implemented for Windows only".to_string(),
        ))
    }
}

/// Map a raw Windows `IfType` value to a coarse classification.
pub fn classify_if_type(if_type: u32) -> InterfaceKind {
    match if_type {
        6 => InterfaceKind::Ethernet,
        71 => InterfaceKind::Wifi,
        24 => InterfaceKind::Loopback,
        131 => InterfaceKind::Tunnel,
        23 | 108 => InterfaceKind::Ppp,
        _ => InterfaceKind::Other,
    }
}

/// Adapter descriptions that indicate a software/virtual/tunnel link even when
/// the OS reports an Ethernet-like `IfType`.
const VIRTUAL_KEYWORDS: &[&str] = &[
    "virtual",
    "hyper-v",
    "vethernet",
    "vmware",
    "virtualbox",
    "vbox",
    "npcap",
    "winpcap",
    "loopback",
    "tap-",
    "tap adapter",
    "openvpn",
    "wireguard",
    "tunnel",
    "teredo",
    "isatap",
    "6to4",
    "pseudo",
    "wan miniport",
    "wi-fi direct",
    "wireless direct",
    "kernel debug",
    "zerotier",
    "tailscale",
    "hamachi",
    "docker",
    "wsl",
    "container",
    "vpn",
];

/// True when the adapter name/description identifies a virtual or software
/// link. Heuristic by design; the raw `IfType` is still preserved.
pub fn looks_virtual(description: &str, name: &str) -> bool {
    let haystack = format!("{} {}", description, name).to_ascii_lowercase();
    VIRTUAL_KEYWORDS
        .iter()
        .any(|keyword| haystack.contains(keyword))
}

/// A link is treated as physical when it is Ethernet, Wi-Fi, Bluetooth PAN, or WWAN (`if_type` 243/244),
/// is not flagged as virtual, and (outside WWAN) reports a hardware MAC address.
pub fn is_physical_link(kind: InterfaceKind, mac_length: usize, looks_virtual: bool) -> bool {
    matches!(kind, InterfaceKind::Ethernet | InterfaceKind::Wifi)
        && !looks_virtual
        && mac_length >= 6
}

fn has_word_or_phrase(haystack: &str, phrase: &str) -> bool {
    let tokens: Vec<&str> = haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let needle: Vec<&str> = phrase
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    if needle.is_empty() || tokens.len() < needle.len() {
        return false;
    }
    tokens.windows(needle.len()).any(|w| w == needle.as_slice())
}

/// Checks physical eligibility while accounting for cellular WWAN (`IfType` 243/244 / NDIS medium 8)
/// and Bluetooth PAN (`NDIS` medium 10), which are physical WAN candidates even without classic 802.3 framing.
pub fn is_physical_link_with_medium(
    kind: InterfaceKind,
    if_type: u32,
    mac_length: usize,
    looks_virtual: bool,
    ndis_physical_medium: Option<i32>,
    name: &str,
    description: &str,
) -> bool {
    if looks_virtual {
        return false;
    }
    if matches!(if_type, 243 | 244)
        || ndis_physical_medium == Some(NDIS_PHYSICAL_MEDIUM_WIRELESS_WAN)
    {
        return true;
    }
    if ndis_physical_medium == Some(NDIS_PHYSICAL_MEDIUM_BLUETOOTH) {
        return mac_length >= 6;
    }
    let hay = format!("{description} {name}").to_ascii_lowercase();
    if ["wwan", "mobile broadband", "cellular", "mbim", "qmi"]
        .iter()
        .any(|kw| has_word_or_phrase(&hay, kw))
    {
        return true;
    }
    is_physical_link(kind, mac_length, false)
}

/// Classifies an interface into `Wifi`, `Ethernet`, `UsbTether`, `MobileBroadband`,
/// `BluetoothPan`, or `Virtual` using OS `IfType`, NDIS physical medium, MAC presence, and adapter text.
pub fn classify_adapter_category(
    kind: InterfaceKind,
    if_type: u32,
    mac_length: usize,
    name: &str,
    description: &str,
    ndis_physical_medium: Option<i32>,
) -> AdapterCategory {
    if matches!(
        kind,
        InterfaceKind::Loopback | InterfaceKind::Tunnel | InterfaceKind::Virtual | InterfaceKind::Ppp
    ) || looks_virtual(description, name)
    {
        return AdapterCategory::Virtual;
    }

    let hay = format!("{description} {name}").to_ascii_lowercase();
    let is_wifi_medium = matches!(
        ndis_physical_medium,
        Some(NDIS_PHYSICAL_MEDIUM_WIRELESS_LAN | NDIS_PHYSICAL_MEDIUM_NATIVE_802_11)
    ) || kind == InterfaceKind::Wifi;

    let is_wwan = ndis_physical_medium == Some(NDIS_PHYSICAL_MEDIUM_WIRELESS_WAN)
        || matches!(if_type, 243 | 244)
        || (!is_wifi_medium
            && ["wwan", "mobile broadband", "cellular", "mbim", "qmi", "lte", "5g"]
                .iter()
                .any(|kw| has_word_or_phrase(&hay, kw)));
    if is_wwan {
        return AdapterCategory::MobileBroadband;
    }

    if mac_length < 6 {
        return AdapterCategory::Virtual;
    }

    let is_bt_pan = ndis_physical_medium == Some(NDIS_PHYSICAL_MEDIUM_BLUETOOTH)
        || ["bluetooth", "personal area network", "bthpan"]
            .iter()
            .any(|kw| has_word_or_phrase(&hay, kw));
    if is_bt_pan {
        return AdapterCategory::BluetoothPan;
    }

    let is_wifi = is_wifi_medium
        || has_word_or_phrase(&hay, "wi fi")
        || hay.contains("wi-fi")
        || has_word_or_phrase(&hay, "wifi")
        || has_word_or_phrase(&hay, "wlan")
        || has_word_or_phrase(&hay, "802.11")
        || has_word_or_phrase(&hay, "wireless lan");

    let is_usb_tether = [
        "remote ndis",
        "rndis",
        "usb ncm",
        "usbnm",
        "ncm compatible",
        "cdc ecm",
        "cdc ncm",
        "apple mobile device ethernet",
        "tether",
        "internet sharing",
        "android",
        "iphone",
        "pixel",
        "oneplus",
        "samsung mobile",
        "phone",
    ]
    .iter()
    .any(|kw| has_word_or_phrase(&hay, kw) || hay.contains("rndis"));

    if is_usb_tether && !is_wifi {
        return AdapterCategory::UsbTether;
    }

    if is_wifi {
        return AdapterCategory::Wifi;
    }

    if kind == InterfaceKind::Ethernet
        || ndis_physical_medium == Some(NDIS_PHYSICAL_MEDIUM_802_3)
    {
        return AdapterCategory::Ethernet;
    }

    AdapterCategory::Virtual
}

/// Derives `AdapterMetadata` from a `NetworkInterface` and optional OS hints (NDIS medium,
/// Windows WinRT profile name, and Windows network cost flag).
pub fn classify_network_interface(
    iface: &NetworkInterface,
    ndis_physical_medium: Option<i32>,
    os_metered: Option<bool>,
    profile_name: Option<String>,
) -> AdapterMetadata {
    let mac_len = iface
        .mac_address
        .as_deref()
        .map(|m| m.split(':').filter(|s| !s.is_empty()).count())
        .unwrap_or(0);
    let category = if !iface.is_physical && !matches!(iface.if_type, 243 | 244) {
        AdapterCategory::Virtual
    } else {
        classify_adapter_category(
            iface.kind,
            iface.if_type,
            mac_len,
            &iface.name,
            &iface.description,
            ndis_physical_medium,
        )
    };
    let friendly_name = friendly_connection_label(
        category,
        profile_name.as_deref(),
        os_metered,
        &iface.name,
        &iface.description,
    );
    AdapterMetadata {
        category,
        friendly_name,
        os_metered,
        profile_name,
        ndis_physical_medium,
        wifi_ssid: None,
        wifi_band: None,
        wifi_channel: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_interface_types() {
        assert_eq!(classify_if_type(6), InterfaceKind::Ethernet);
        assert_eq!(classify_if_type(71), InterfaceKind::Wifi);
        assert_eq!(classify_if_type(24), InterfaceKind::Loopback);
        assert_eq!(classify_if_type(131), InterfaceKind::Tunnel);
        assert_eq!(classify_if_type(23), InterfaceKind::Ppp);
        assert_eq!(classify_if_type(108), InterfaceKind::Ppp);
        assert_eq!(classify_if_type(0), InterfaceKind::Other);
    }

    #[test]
    fn detects_virtual_adapters() {
        assert!(looks_virtual(
            "Hyper-V Virtual Ethernet Adapter",
            "vEthernet (Default Switch)"
        ));
        assert!(looks_virtual("", "VMware Network Adapter VMnet8"));
        assert!(looks_virtual("TAP-Windows Adapter V9", ""));
        assert!(looks_virtual("Microsoft Wi-Fi Direct Virtual Adapter", ""));
        assert!(!looks_virtual(
            "Intel(R) Ethernet Connection I219-V",
            "Ethernet"
        ));
        assert!(!looks_virtual("Intel(R) Wi-Fi 6 AX201 160MHz", "Wi-Fi"));
        assert!(!looks_virtual(
            "Bluetooth Device (Personal Area Network)",
            "Bluetooth Network Connection"
        ));
    }

    #[test]
    fn physical_requires_mac_and_non_virtual() {
        assert!(is_physical_link(InterfaceKind::Ethernet, 6, false));
        assert!(is_physical_link(InterfaceKind::Wifi, 6, false));
        assert!(!is_physical_link(InterfaceKind::Ethernet, 6, true));
        assert!(!is_physical_link(InterfaceKind::Ethernet, 0, false));
        assert!(!is_physical_link(InterfaceKind::Loopback, 6, false));
        assert!(!is_physical_link(InterfaceKind::Tunnel, 6, false));
    }

    #[test]
    fn classification_table_handles_synthetic_adapters_across_all_categories() {
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Wifi,
                71,
                6,
                "Wi-Fi",
                "Realtek RTL8822CE 802.11ac PCIe Adapter",
                Some(NDIS_PHYSICAL_MEDIUM_NATIVE_802_11),
            ),
            AdapterCategory::Wifi
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Ethernet,
                6,
                6,
                "Ethernet",
                "Realtek Gaming GbE Family Controller",
                Some(NDIS_PHYSICAL_MEDIUM_802_3),
            ),
            AdapterCategory::Ethernet
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Ethernet,
                6,
                6,
                "Ethernet 3",
                "Remote NDIS Compatible Device",
                Some(NDIS_PHYSICAL_MEDIUM_802_3),
            ),
            AdapterCategory::UsbTether
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Ethernet,
                6,
                6,
                "Ethernet 4",
                "USB NCM Compatible Device",
                None,
            ),
            AdapterCategory::UsbTether
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Ethernet,
                6,
                6,
                "Ethernet 5",
                "Apple Mobile Device Ethernet",
                None,
            ),
            AdapterCategory::UsbTether
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Other,
                243,
                0,
                "Cellular",
                "Generic Mobile Broadband Adapter",
                Some(NDIS_PHYSICAL_MEDIUM_WIRELESS_WAN),
            ),
            AdapterCategory::MobileBroadband
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Ethernet,
                6,
                6,
                "Bluetooth Network Connection",
                "Bluetooth Device (Personal Area Network)",
                Some(NDIS_PHYSICAL_MEDIUM_BLUETOOTH),
            ),
            AdapterCategory::BluetoothPan
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Ethernet,
                6,
                6,
                "vEthernet (Default Switch)",
                "Hyper-V Virtual Ethernet Adapter",
                Some(NDIS_PHYSICAL_MEDIUM_802_3),
            ),
            AdapterCategory::Virtual
        );
        assert_eq!(
            classify_adapter_category(
                InterfaceKind::Tunnel,
                131,
                0,
                "WireGuard Tunnel",
                "WireGuard Tunnel",
                None,
            ),
            AdapterCategory::Virtual
        );
    }

    #[test]
    fn metered_resolution_and_friendly_labels_handle_os_flag_override_and_unknown() {
        let os_hotspot = resolve_metered_status(AdapterCategory::Wifi, Some(true), None);
        assert!(os_hotspot.is_metered);
        assert_eq!(os_hotspot.source, MeteredSource::OsFlag);
        assert_eq!(
            friendly_connection_label(
                AdapterCategory::Wifi,
                Some("OnePlus 13R"),
                Some(true),
                "Wi-Fi",
                "Intel Wi-Fi 6"
            ),
            "Phone hotspot"
        );

        let wifi_override_on = resolve_metered_status(AdapterCategory::Wifi, Some(false), Some(true));
        assert!(wifi_override_on.is_metered);
        assert_eq!(wifi_override_on.source, MeteredSource::UserOverride);

        let usb_override_off = resolve_metered_status(AdapterCategory::UsbTether, None, Some(false));
        assert!(!usb_override_off.is_metered);
        assert_eq!(usb_override_off.source, MeteredSource::UserOverride);

        let unknown_wifi = resolve_metered_status(AdapterCategory::Wifi, None, None);
        assert!(!unknown_wifi.is_metered);
        assert_eq!(unknown_wifi.source, MeteredSource::Unknown);

        let unknown_usb = resolve_metered_status(AdapterCategory::UsbTether, None, None);
        assert!(unknown_usb.is_metered);
        assert_eq!(unknown_usb.source, MeteredSource::Unknown);
    }

    #[test]
    fn non_windows_fallback_never_fabricates() {
        #[cfg(not(windows))]
        {
            assert!(discover_interfaces().is_err());
        }
    }
}
