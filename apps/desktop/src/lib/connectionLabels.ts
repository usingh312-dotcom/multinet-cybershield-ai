import type { BackendInterface } from "../api";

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

export function isPhysicalAdapterCandidate(iface: BackendInterface): boolean {
  const kind = (iface.kind || "").toLowerCase();
  const desc = (iface.description || "").toLowerCase();
  const name = (iface.name || "").toLowerCase();
  if (!iface.isPhysical) return false;
  if (kind === "loopback" || kind === "tunnel" || kind === "ppp" || kind === "virtual") {
    return false;
  }
  return !(
    desc.includes("virtual") ||
    desc.includes("loopback") ||
    desc.includes("wi-fi direct") ||
    desc.includes("wintun") ||
    desc.includes("hyper-v") ||
    desc.includes("bluetooth") ||
    name.includes("loopback") ||
    name.includes("bluetooth")
  );
}

export function hasUsableIpv4(iface: BackendInterface): boolean {
  return iface.ipv4Addresses.some(
    (ip) => Boolean(ip) && !ip.startsWith("127.") && !ip.startsWith("169.254.")
  );
}

export function isWifiAdapter(iface: BackendInterface): boolean {
  const kind = (iface.kind || "").toLowerCase();
  const name = (iface.name || "").toLowerCase();
  const desc = (iface.description || "").toLowerCase();
  return kind === "wifi" || name.includes("wi-fi") || name.includes("wlan") || desc.includes("wireless");
}

export function isPhoneUsbAdapter(iface: BackendInterface): boolean {
  const name = (iface.name || "").toLowerCase();
  const desc = (iface.description || "").toLowerCase();
  return (
    desc.includes("rndis") ||
    desc.includes("usb") ||
    desc.includes("tether") ||
    desc.includes("android") ||
    desc.includes("iphone") ||
    name.includes("usb") ||
    name.includes("ethernet 2")
  );
}

/**
 * Summarizes OS network adapters into plain, jargon-free rows for Simple Mode.
 */
export function summarizeSimpleConnections(interfaces: BackendInterface[]): SimpleConnectionSummary {
  const candidates = interfaces.filter(isPhysicalAdapterCandidate);
  const connected = candidates.filter((iface) => iface.isUp && hasUsableIpv4(iface));

  const wifiConnected = connected.some(isWifiAdapter);
  const phoneUsbConnected = connected.some((iface) => !isWifiAdapter(iface) && isPhoneUsbAdapter(iface));
  const extraWiredConnected = connected.filter(
    (iface) => !isWifiAdapter(iface) && !isPhoneUsbAdapter(iface)
  );

  const items: SimpleConnectionItem[] = [
    {
      id: "wifi",
      label: "Wi-Fi",
      connected: wifiConnected,
      statusText: wifiConnected ? "Wi-Fi - connected" : "Wi-Fi - not connected",
    },
    {
      id: "phone-usb",
      label: "Phone (USB)",
      connected: phoneUsbConnected || extraWiredConnected.length > 0,
      statusText:
        phoneUsbConnected || extraWiredConnected.length > 0
          ? phoneUsbConnected
            ? "Phone (USB) - connected"
            : "Second network - connected"
          : "Phone (USB) - not connected",
    },
  ];

  return {
    connectedCount: connected.length,
    wifiConnected,
    phoneUsbConnected: phoneUsbConnected || extraWiredConnected.length > 0,
    items,
  };
}
