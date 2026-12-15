import type { BackendInterface, SelectedLinks } from "../api";

export type AdapterCategoryKind =
  | "wifi"
  | "ethernet"
  | "usb_tether"
  | "mobile_broadband"
  | "bluetooth_pan"
  | "virtual";

export type SimpleConnectionItem = {
  id: string;
  label: string;
  connected: boolean;
  statusText: string;
};

export type SimpleConnectionSummary = {
  connectedCount: number;
  wifiConnected: boolean;
  phoneUsbConnected: boolean;
  items: SimpleConnectionItem[];
};

const HOTSPOT_HINTS = [
  "hotspot",
  "iphone",
  "android",
  "pixel",
  "oneplus",
  "galaxy",
  "samsung",
  "xiaomi",
  "redmi",
  "poco",
  "realme",
  "vivo",
  "oppo",
  "nothing phone",
  "tether",
];

function containsToken(haystack: string, needle: string): boolean {
  const escaped = needle.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return new RegExp(`(?:^|[^a-z0-9])${escaped}(?:$|[^a-z0-9])`, "i").test(haystack);
}

export function classifyAdapterKind(iface: BackendInterface): AdapterCategoryKind {
  const kind = (iface.kind || "").toLowerCase();
  const desc = (iface.description || "").toLowerCase();
  const name = (iface.name || "").toLowerCase();
  const hay = `${desc} ${name}`;

  if (
    !iface.isPhysical ||
    kind === "loopback" ||
    kind === "tunnel" ||
    kind === "ppp" ||
    kind === "virtual" ||
    desc.includes("virtual") ||
    desc.includes("loopback") ||
    desc.includes("wi-fi direct") ||
    desc.includes("wintun") ||
    desc.includes("hyper-v") ||
    desc.includes("wireguard") ||
    name.includes("loopback")
  ) {
    return "virtual";
  }

  if (
    kind === "mobile_broadband" ||
    ["wwan", "mobile broadband", "cellular", "mbim", "qmi"].some((k) => containsToken(hay, k))
  ) {
    return "mobile_broadband";
  }

  if (
    kind === "bluetooth_pan" ||
    hay.includes("bluetooth") ||
    hay.includes("personal area network") ||
    hay.includes("bthpan")
  ) {
    return "bluetooth_pan";
  }

  if (kind === "wifi" || name.includes("wi-fi") || name.includes("wlan") || desc.includes("wireless")) {
    return "wifi";
  }

  if (
    kind === "usb_tether" ||
    desc.includes("rndis") ||
    desc.includes("remote ndis") ||
    desc.includes("usb ncm") ||
    desc.includes("apple mobile device") ||
    desc.includes("tether") ||
    desc.includes("android") ||
    desc.includes("iphone") ||
    name.includes("usb") ||
    name.includes("ethernet 2") ||
    name.includes("ethernet 3")
  ) {
    return "usb_tether";
  }

  return "ethernet";
}

export function isPhysicalAdapterCandidate(iface: BackendInterface): boolean {
  return classifyAdapterKind(iface) !== "virtual";
}

export function hasUsableIpv4(iface: BackendInterface): boolean {
  return iface.ipv4Addresses.some(
    (ip) => Boolean(ip) && !ip.startsWith("127.") && !ip.startsWith("169.254.")
  );
}

export function isWifiAdapter(iface: BackendInterface): boolean {
  return classifyAdapterKind(iface) === "wifi";
}

export function isPhoneUsbAdapter(iface: BackendInterface): boolean {
  return classifyAdapterKind(iface) === "usb_tether";
}

export function isMeteredConnection(iface: BackendInterface): boolean {
  if (typeof iface.isMetered === "boolean") {
    return iface.isMetered;
  }
  const cat = classifyAdapterKind(iface);
  if (cat === "usb_tether" || cat === "mobile_broadband" || cat === "bluetooth_pan") {
    return true;
  }
  return iface.osMetered === true;
}

export function getConnectionFriendlyName(iface: BackendInterface): string {
  if (iface.friendlyName && iface.friendlyName.trim().length > 0) {
    return iface.friendlyName.trim();
  }
  const cat = classifyAdapterKind(iface);
  switch (cat) {
    case "usb_tether":
      return "Phone (USB)";
    case "mobile_broadband":
      return "Mobile data";
    case "bluetooth_pan":
      return "Bluetooth";
    case "ethernet":
      return "Ethernet";
    case "virtual":
      return "Virtual";
    case "wifi": {
      const hay = `${iface.name} ${iface.description}`.toLowerCase();
      if (iface.osMetered === true || HOTSPOT_HINTS.some((kw) => containsToken(hay, kw))) {
        return "Phone hotspot";
      }
      return "Wi-Fi";
    }
  }
}

export function pickTwoBoostLinks(
  interfaces: BackendInterface[],
  selectedLinks?: SelectedLinks | null,
): {
  usable: BackendInterface[];
  primary: BackendInterface | undefined;
  secondary: BackendInterface | undefined;
  usingCustomSelection: boolean;
} {
  const usable = interfaces
    .filter(isPhysicalAdapterCandidate)
    .filter((iface) => iface.isUp && hasUsableIpv4(iface));

  const reqPrimary = selectedLinks?.primaryInterfaceId ?? null;
  const reqSecondary = selectedLinks?.secondaryInterfaceId ?? null;
  if (reqPrimary && reqSecondary && reqPrimary !== reqSecondary) {
    const p = usable.find((u) => u.id === reqPrimary);
    const s = usable.find((u) => u.id === reqSecondary);
    if (p && s) {
      return { usable, primary: p, secondary: s, usingCustomSelection: true };
    }
  }

  const wifiPrimary = usable.find((i) => classifyAdapterKind(i) === "wifi");
  const primary =
    wifiPrimary ??
    usable.find((i) => classifyAdapterKind(i) === "ethernet") ??
    usable.find((i) => i.isDefaultRoute) ??
    usable[0];

  const remaining = usable.filter((i) => !primary || i.id !== primary.id);
  const secondary =
    remaining.find((i) => isPhoneUsbAdapter(i)) ??
    remaining.find((i) => isMeteredConnection(i)) ??
    remaining[0];

  return { usable, primary, secondary, usingCustomSelection: false };
}

export type HotspotWizardCapability = {
  met: boolean;
  wifiCount: number;
  connectedEthernetLan: boolean;
  requirementText: string;
  reason: string;
};

export const HOTSPOT_REQUIREMENT_TEXT =
  "Needs a second Wi-Fi adapter, or a laptop connected by LAN cable. A single Wi-Fi adapter can only join one Wi-Fi network.";

export function evaluateHotspotWizardCapability(
  interfaces: BackendInterface[],
): HotspotWizardCapability {
  const physical = interfaces.filter(isPhysicalAdapterCandidate);
  const wifiCount = physical.filter((i) => classifyAdapterKind(i) === "wifi").length;
  const connectedEthernetLan = physical.some(
    (i) => classifyAdapterKind(i) === "ethernet" && i.isUp && hasUsableIpv4(i),
  );
  const met = wifiCount >= 2 || connectedEthernetLan;
  let reason: string;
  if (wifiCount >= 2) {
    reason = "Second Wi-Fi adapter detected and ready for a phone hotspot.";
  } else if (connectedEthernetLan) {
    reason = "Connected LAN cable detected; your Wi-Fi adapter is free to join a phone hotspot.";
  } else {
    const hasUnpluggedLan = physical.some((i) => classifyAdapterKind(i) === "ethernet");
    reason = hasUnpluggedLan
      ? "Available LAN cable is unplugged and no second Wi-Fi adapter was found."
      : "Only 1 Wi-Fi adapter found and no wired LAN connection detected.";
  }
  return {
    met,
    wifiCount,
    connectedEthernetLan,
    requirementText: HOTSPOT_REQUIREMENT_TEXT,
    reason,
  };
}

export const TWO_WIFI_REQUIREMENT_TEXT =
  "Needs at least two physical Wi-Fi adapters (for example, your laptop's built-in Wi-Fi plus a USB Wi-Fi dongle).";

export type TwoWifiCapability = {
  met: boolean;
  wifiAdapters: BackendInterface[];
  connectedWifiAdapters: BackendInterface[];
  requirementText: string;
  reason: string;
};

export type TwoWifiAnalysis = {
  sameSsidWarning: string | null;
  sameGatewayWarning: string | null;
  bandTip: string | null;
};

export function evaluateTwoWifiCapability(
  interfaces: BackendInterface[],
): TwoWifiCapability {
  const physical = interfaces.filter(isPhysicalAdapterCandidate);
  const wifiAdapters = physical.filter((i) => classifyAdapterKind(i) === "wifi");
  const connectedWifiAdapters = wifiAdapters.filter((i) => i.isUp && hasUsableIpv4(i));
  const met = wifiAdapters.length >= 2;
  const reason = met
    ? connectedWifiAdapters.length >= 2
      ? `${connectedWifiAdapters.length} Wi-Fi connections are connected and ready.`
      : `${wifiAdapters.length} physical Wi-Fi adapters found. Connect both to different Wi-Fi networks.`
    : wifiAdapters.length === 1
      ? "Only 1 physical Wi-Fi adapter detected. Connect a second USB Wi-Fi adapter to use two Wi-Fi networks."
      : "No physical Wi-Fi adapters detected.";
  return {
    met,
    wifiAdapters,
    connectedWifiAdapters,
    requirementText: TWO_WIFI_REQUIREMENT_TEXT,
    reason,
  };
}

export function analyzeTwoWifiPair(
  a: BackendInterface | undefined,
  b: BackendInterface | undefined,
): TwoWifiAnalysis {
  if (!a || !b) {
    return { sameSsidWarning: null, sameGatewayWarning: null, bandTip: null };
  }
  const ssidA = a.wifiSsid?.trim() || null;
  const ssidB = b.wifiSsid?.trim() || null;
  const sameSsidWarning =
    ssidA && ssidB && ssidA.toLowerCase() === ssidB.toLowerCase()
      ? `Both Wi-Fi adapters are joined to "${ssidA}". Connect the second Wi-Fi adapter to a different router or phone hotspot.`
      : null;

  const gwsA = (a.gateways ?? []).filter((g) => g && !g.includes(":"));
  const gwsB = (b.gateways ?? []).filter((g) => g && !g.includes(":"));
  const sharedGw = gwsA.find((g) => gwsB.includes(g));
  const sameGatewayWarning = sharedGw
    ? `Both Wi-Fi connections share the same router gateway (${sharedGw}), so traffic may share one internet line.`
    : null;

  const bandA = a.wifiBand?.trim() || null;
  const bandB = b.wifiBand?.trim() || null;
  const chA = a.wifiChannel ?? null;
  const chB = b.wifiChannel ?? null;
  let bandTip: string | null = null;
  if (bandA && bandB) {
    if (bandA === bandB) {
      const sameCh = chA !== null && chB !== null && chA === chB;
      bandTip = sameCh
        ? `Both adapters are on ${bandA} (channel ${chA}). Use 5 GHz on one and 2.4 GHz (or a non-overlapping channel) on the other to cut interference.`
        : `Both adapters are on ${bandA}. Keeping one on 5 GHz and the other on 2.4 GHz (or well-separated channels) gives steadier speed.`;
    } else {
      bandTip = `Good radio separation: ${bandA} and ${bandB}.`;
    }
  } else if (bandA || bandB) {
    bandTip = "Tip: if speed fluctuates with two Wi-Fi adapters, put one router on 5 GHz and the other on 2.4 GHz.";
  }

  return { sameSsidWarning, sameGatewayWarning, bandTip };
}

/**
 * Summarizes OS network adapters into plain, jargon-free rows for Simple Mode.
 */
export function summarizeSimpleConnections(interfaces: BackendInterface[]): SimpleConnectionSummary {
  const { usable, primary, secondary } = pickTwoBoostLinks(interfaces);

  const primaryLabel = primary ? getConnectionFriendlyName(primary) : "Wi-Fi";
  const secondaryLabel = secondary ? getConnectionFriendlyName(secondary) : "Second network";
  const primaryConnected = Boolean(primary);
  const secondaryConnected = Boolean(secondary);

  const items: SimpleConnectionItem[] = [
    {
      id: "primary",
      label: primaryLabel,
      connected: primaryConnected,
      statusText: primaryConnected
        ? `${primaryLabel} - connected`
        : `${primaryLabel} - not connected`,
    },
    {
      id: "secondary",
      label: secondaryLabel,
      connected: secondaryConnected,
      statusText: secondaryConnected
        ? `${secondaryLabel} - connected`
        : "Second network - not connected",
    },
  ];

  return {
    connectedCount: usable.length,
    wifiConnected: usable.some(isWifiAdapter),
    phoneUsbConnected: usable.some(isMeteredConnection) || secondaryConnected,
    items,
  };
}
