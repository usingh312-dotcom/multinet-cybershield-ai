import { describe, expect, it } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import HomePage from "../../pages/Home";
import BoostPage from "../../pages/Boost";
import SettingsPage from "../../pages/Settings";
import {
  HOTSPOT_REQUIREMENT_TEXT,
  evaluateHotspotWizardCapability,
  getConnectionFriendlyName,
  isMeteredConnection,
  pickTwoBoostLinks,
} from "../../lib/connectionLabels";
import type { BackendInterface } from "../../api";
import { invokeMock } from "../setup/browser";
import { useAppStore } from "../../store/appStore";
import { resetDiagnosticsStore } from "../../store/diagnosticsStore";
import { resetSystemStore } from "../../store/systemStore";

function makeIface(overrides: Partial<BackendInterface> = {}): BackendInterface {
  return {
    id: "{if-1}",
    name: "Wi-Fi",
    description: "Realtek RTL8822CE 802.11ac PCIe Adapter",
    kind: "wifi",
    friendlyName: "Wi-Fi",
    isMetered: false,
    meteredSource: "os_flag",
    osMetered: false,
    userMeteredOverride: null,
    meteredDefault: false,
    interfaceIndex: 9,
    isUp: true,
    isPhysical: true,
    ipv4Addresses: ["192.168.1.20"],
    ipv6Addresses: [],
    macAddress: "90:0f:0c:78:7d:9d",
    mtu: 1500,
    linkSpeedBps: 520_000_000,
    ...overrides,
  };
}

function resetStores() {
  (globalThis as Record<string, unknown>).__TAURI_TEST_RUNTIME__ = true;
  resetSystemStore();
  resetDiagnosticsStore();
  useAppStore.setState({ active: "home", sidebarCollapsed: false });
}

describe("NM-08.H1 Add a second connection, labels, hotspot gating, and overrides", () => {
  it("renders classified friendly labels across Wi-Fi, Phone (USB), Phone hotspot, Mobile data, Ethernet, and Bluetooth", () => {
    const wifi = makeIface({ id: "{wifi}", kind: "wifi", friendlyName: "Wi-Fi", osMetered: false });
    const usb = makeIface({
      id: "{usb}",
      name: "Ethernet 3",
      description: "Remote NDIS Compatible Device",
      kind: "usb_tether",
      friendlyName: "Phone (USB)",
      isMetered: true,
      meteredDefault: true,
    });
    const hotspot = makeIface({
      id: "{hot}",
      name: "Wi-Fi 2",
      description: "TP-Link Wireless USB Adapter",
      kind: "wifi",
      friendlyName: "Phone hotspot",
      isMetered: true,
      osMetered: true,
    });
    const wwan = makeIface({
      id: "{wwan}",
      name: "Cellular",
      description: "Snapdragon X62 5G Modem",
      kind: "mobile_broadband",
      friendlyName: "Mobile data",
      isMetered: true,
    });
    const lan = makeIface({
      id: "{lan}",
      name: "Ethernet",
      description: "Realtek Gaming GbE Family Controller",
      kind: "ethernet",
      friendlyName: "Ethernet",
      isMetered: false,
    });

    expect(getConnectionFriendlyName(wifi)).toBe("Wi-Fi");
    expect(getConnectionFriendlyName(usb)).toBe("Phone (USB)");
    expect(getConnectionFriendlyName(hotspot)).toBe("Phone hotspot");
    expect(getConnectionFriendlyName(wwan)).toBe("Mobile data");
    expect(getConnectionFriendlyName(lan)).toBe("Ethernet");
    expect(isMeteredConnection(wifi)).toBe(false);
    expect(isMeteredConnection(hotspot)).toBe(true);
    expect(isMeteredConnection(wwan)).toBe(true);
  });

  it("evaluates Phone Wi-Fi hotspot requirement honestly for 1 Wi-Fi + disconnected LAN vs 2 Wi-Fi vs connected LAN", () => {
    const wifi1 = makeIface({ id: "{wifi1}", kind: "wifi", isUp: true });
    const wifi2 = makeIface({ id: "{wifi2}", name: "Wi-Fi 2", kind: "wifi", isUp: false, ipv4Addresses: [] });
    const ethDown = makeIface({
      id: "{eth-down}",
      name: "Ethernet",
      description: "Realtek Gaming GbE Family Controller",
      kind: "ethernet",
      isUp: false,
      ipv4Addresses: ["169.254.1.5"],
    });
    const ethUp = makeIface({
      id: "{eth-up}",
      name: "Ethernet",
      description: "Realtek Gaming GbE Family Controller",
      kind: "ethernet",
      isUp: true,
      ipv4Addresses: ["192.168.10.25"],
    });

    const notMet = evaluateHotspotWizardCapability([wifi1, ethDown]);
    expect(notMet.met).toBe(false);
    expect(notMet.requirementText).toBe(HOTSPOT_REQUIREMENT_TEXT);

    const metTwoWifi = evaluateHotspotWizardCapability([wifi1, wifi2]);
    expect(metTwoWifi.met).toBe(true);

    const metLan = evaluateHotspotWizardCapability([wifi1, ethUp]);
    expect(metLan.met).toBe(true);
  });

  it("shows wizard from Home with hotspot disabled when unmet and independent/shared provider check", async () => {
    resetStores();
    const wifi = makeIface({ id: "{wifi}", kind: "wifi", friendlyName: "Wi-Fi" });
    const ethDown = makeIface({
      id: "{eth-down}",
      name: "Ethernet",
      description: "Realtek PCIe GbE",
      kind: "ethernet",
      friendlyName: "Ethernet",
      isUp: false,
      ipv4Addresses: [],
    });
    const usb = makeIface({
      id: "{usb}",
      name: "Ethernet 3",
      description: "Remote NDIS Compatible Device",
      kind: "usb_tether",
      friendlyName: "Phone (USB)",
      isMetered: true,
      isUp: true,
      ipv4Addresses: ["10.184.46.19"],
    });
    let currentInterfaces = [wifi, ethDown, usb];
    let independenceResult = {
      status: "shared",
      differentProviders: false,
      message: "These two connections share the same internet. Boost will not help.",
      checkedCount: 2,
    };

    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "list_network_interfaces":
          return currentInterfaces;
        case "get_selected_links":
          return { primaryInterfaceId: null, secondaryInterfaceId: null };
        case "get_local_proxy_status":
          return { isRunning: false, listenAddr: "127.0.0.1:10808", activeFlowsCount: 0, usageProfile: "download" };
        case "get_traffic_snapshot":
          return { sampledAt: "2026-12-15T12:00:00Z", source: "GetIfTable2", monitorActive: true, interfaces: [], physicalRxBps: 0, physicalTxBps: 0, sessionRxBytes: 0, sessionTxBytes: 0, totalRxBytes: 0, totalTxBytes: 0, peakCombinedBps: 0 };
        case "get_traffic_history":
          return [];
        case "list_wan_paths":
          return [];
        case "get_reliability_settings":
          return { safeSitesWifiOnly: true, customBypassDomains: [], defaultBypassDomains: [], affinityMode: "smart", affinitySmartMaxFlows: 2, affinityWindowSecs: 300, phoneDailyLimitMib: 0, phoneMonthlyLimitMib: 0 };
        case "check_connection_independence":
          return independenceResult;
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<HomePage />);

    const openWizardBtn = await screen.findByRole("button", { name: "Add a second connection" });
    await user.click(openWizardBtn);

    const dialog = await screen.findByRole("dialog", { name: "Add a second connection" });
    expect(within(dialog).getByText("Phone USB (recommended)")).toBeInTheDocument();
    expect(within(dialog).getByText("Connected")).toBeInTheDocument();
    expect(within(dialog).getByText("Phone Wi-Fi hotspot")).toBeInTheDocument();
    expect(within(dialog).getByText(HOTSPOT_REQUIREMENT_TEXT)).toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: "Requirement not met" })).toBeDisabled();
    expect(within(dialog).getByText("Another internet connection")).toBeInTheDocument();
    await waitFor(() => {
      expect(
        within(dialog).getByText("These two connections share the same internet. Boost will not help."),
      ).toBeInTheDocument();
    });

    // Switch to independent providers and open user guide ("Learn more").
    independenceResult = {
      status: "independent",
      differentProviders: true,
      message: "Both connections use different internet providers",
      checkedCount: 2,
    };
    await user.click(within(dialog).getByRole("button", { name: "Re-check providers" }));
    await waitFor(() => {
      expect(within(dialog).getByText("Both connections use different internet providers")).toBeInTheDocument();
    });
    await user.click(within(dialog).getByRole("button", { name: /Learn more: Three ways/i }));
    expect(within(dialog).getByText(/Windows can only connect a single Wi-Fi card/i)).toBeInTheDocument();
  });

  it("lets user select primary & second connection when >2 usable links exist on Home and Boost, and toggles limited-data override in Settings", async () => {
    resetStores();
    const wifi = makeIface({ id: "{wifi}", name: "Wi-Fi", kind: "wifi", friendlyName: "Wi-Fi", isMetered: false, osMetered: false });
    const lan = makeIface({ id: "{lan}", name: "Ethernet", description: "Realtek GbE", kind: "ethernet", friendlyName: "Ethernet", isMetered: false, osMetered: null, meteredSource: "unknown" });
    const usb = makeIface({ id: "{usb}", name: "Ethernet 3", description: "Remote NDIS", kind: "usb_tether", friendlyName: "Phone (USB)", isMetered: true, osMetered: null, meteredSource: "unknown", meteredDefault: true });

    let interfacesState = [wifi, lan, usb];
    let selectedState = { primaryInterfaceId: "{lan}", secondaryInterfaceId: "{usb}" };
    const overrideCalls: Array<{ id: string; val: boolean }> = [];
    const selectedCalls: Array<{ p: string; s: string }> = [];

    expect(pickTwoBoostLinks(interfacesState, selectedState).primary?.id).toBe("{lan}");

    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      switch (command) {
        case "list_network_interfaces":
          return interfacesState;
        case "get_selected_links":
          return selectedState;
        case "set_selected_links": {
          const a = args as { primaryInterfaceId: string; secondaryInterfaceId: string };
          selectedCalls.push({ p: a.primaryInterfaceId, s: a.secondaryInterfaceId });
          selectedState = { primaryInterfaceId: a.primaryInterfaceId, secondaryInterfaceId: a.secondaryInterfaceId };
          return selectedState;
        }
        case "set_interface_metered_override": {
          const a = args as { interfaceId: string; isMetered: boolean };
          overrideCalls.push({ id: a.interfaceId, val: a.isMetered });
          interfacesState = interfacesState.map((i) =>
            i.id === a.interfaceId
              ? { ...i, isMetered: a.isMetered, userMeteredOverride: a.isMetered, meteredSource: "user_override" as const }
              : i,
          );
          return interfacesState;
        }
        case "get_local_proxy_status":
          return { isRunning: true, listenAddr: "127.0.0.1:10808", activeFlowsCount: 0, usageProfile: "download" };
        case "get_system_proxy_status":
          return { applied: false, systemProxyEnabled: false, hasPendingBackup: false };
        case "get_reliability_settings":
          return { safeSitesWifiOnly: true, customBypassDomains: [], defaultBypassDomains: [], affinityMode: "smart", affinitySmartMaxFlows: 2, affinityWindowSecs: 300, phoneDailyLimitMib: 0, phoneMonthlyLimitMib: 0 };
        case "get_windows_autostart":
          return false;
        case "get_traffic_snapshot":
          return null;
        case "get_traffic_history":
          return [];
        case "list_wan_paths":
          return [];
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    const { unmount } = render(<BoostPage />);
    await waitFor(() => {
      expect(screen.getByText("Ethernet + Phone (USB)")).toBeInTheDocument();
    });
    const primarySelect = screen.getByLabelText("Boost primary connection");
    await user.selectOptions(primarySelect, "{wifi}");
    expect(selectedCalls).toEqual([{ p: "{wifi}", s: "{usb}" }]);
    unmount();

    render(<SettingsPage />);
    const toggleEth = await screen.findByRole("switch", {
      name: "Count this connection as limited data for Ethernet",
    });
    // OS metered was unknown on Ethernet -> never shows fake "Windows: Unlimited" badge
    expect(screen.getAllByText("Windows: Unlimited").length).toBe(1);
    await user.click(toggleEth);
    expect(overrideCalls).toEqual([{ id: "{lan}", val: true }]);
    await waitFor(() => {
      expect(toggleEth).toHaveAttribute("aria-checked", "true");
    });
  });
});
