import { describe, expect, it } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import HomePage from "../../pages/Home";
import {
  BOOST_TRAFFIC_ACTIVE_WINDOW_MS,
  PHONE_LIMIT_PROMPT_STORAGE_KEY,
  isBoostTrafficRecent,
  readRememberedPhoneLimitChoice,
  resolveHomeBoostStatus,
  shouldPromptPhoneLimitOnBoostOn,
  updateLastBoostTrafficAt,
} from "../../lib/homeStatus";
import type { LocalProxyTelemetry } from "../../api";
import { invokeMock } from "../setup/browser";
import { useAppStore } from "../../store/appStore";
import { resetDiagnosticsStore } from "../../store/diagnosticsStore";
import { resetSystemStore } from "../../store/systemStore";

const WIFI_CONNECTED = {
  id: "{wifi-guid}",
  name: "Wi-Fi",
  description: "Intel(R) Wi-Fi 6",
  kind: "wifi",
  interfaceIndex: 9,
  isUp: true,
  isPhysical: true,
  ipv4Addresses: ["192.168.1.40"],
};

const PHONE_USB_CONNECTED = {
  id: "{usb-guid}",
  name: "Ethernet 2",
  description: "Remote NDIS based Internet Sharing Device",
  kind: "ethernet",
  interfaceIndex: 14,
  isUp: true,
  isPhysical: true,
  ipv4Addresses: ["192.168.42.100"],
};

const FORBIDDEN_JARGON = [
  /HTTP CONNECT/i,
  /\bproxy\b/i,
  /GetIfTable2/i,
  /link rate/i,
  /IP_UNICAST_IF/i,
  /\bMode A\b/i,
  /\b10808\b/,
];

function makeTelemetry(overrides: Partial<LocalProxyTelemetry> = {}): LocalProxyTelemetry {
  return {
    isRunning: true,
    listenAddr: "127.0.0.1:10808",
    activeFlowsCount: 0,
    totalFlowsCount: 0,
    socks5FlowsCount: 0,
    httpConnectFlowsCount: 0,
    totalTxBytes: 0,
    totalRxBytes: 0,
    perPathActiveFlows: {},
    perPathTotalFlows: {},
    perPathTxBytes: {},
    perPathRxBytes: {},
    failoverEventsCount: 0,
    lastFailoverEvent: null,
    p50FailoverLatencyMs: 0,
    p95FailoverLatencyMs: 0,
    p99FailoverLatencyMs: 0,
    usageProfile: "download",
    ...overrides,
  };
}

function resetStores() {
  (globalThis as Record<string, unknown>).__TAURI_TEST_RUNTIME__ = true;
  window.localStorage.removeItem(PHONE_LIMIT_PROMPT_STORAGE_KEY);
  resetSystemStore();
  resetDiagnosticsStore();
  useAppStore.setState({ active: "home", sidebarCollapsed: false });
}

describe("NM-08.UX2 Home screen honest status and layout", () => {
  it("resolves Boost ON idle vs recent traffic vs both links flowing vs OFF vs single link", () => {
    const idleNotApplied = resolveHomeBoostStatus({
      errorMsg: null,
      hasTwoLinks: true,
      isRunning: true,
      hasRecentBoostTraffic: false,
      wifiBps: 0,
      secondLinkBps: 0,
      systemProxyApplied: false,
    });
    expect(idleNotApplied.tone).toBe("ready");
    expect(idleNotApplied.headline).toBe("Boost is ready. Waiting for app traffic.");
    expect(idleNotApplied.showSystemProxyHint).toBe(true);

    const idleAlreadyApplied = resolveHomeBoostStatus({
      errorMsg: null,
      hasTwoLinks: true,
      isRunning: true,
      hasRecentBoostTraffic: false,
      wifiBps: 4_000_000,
      secondLinkBps: 0,
      systemProxyApplied: true,
    });
    expect(idleAlreadyApplied.tone).toBe("ready");
    expect(idleAlreadyApplied.headline).toBe("Boost is ready. Waiting for app traffic.");
    expect(idleAlreadyApplied.showSystemProxyHint).toBe(false);

    const activeBoostPath = resolveHomeBoostStatus({
      errorMsg: null,
      hasTwoLinks: true,
      isRunning: true,
      hasRecentBoostTraffic: true,
      wifiBps: 0,
      secondLinkBps: 0,
      systemProxyApplied: true,
    });
    expect(activeBoostPath.tone).toBe("boosted");
    expect(activeBoostPath.headline).toBe("Your internet is boosted");
    expect(activeBoostPath.showSystemProxyHint).toBe(false);

    const bothLinksFlowing = resolveHomeBoostStatus({
      errorMsg: null,
      hasTwoLinks: true,
      isRunning: true,
      hasRecentBoostTraffic: false,
      wifiBps: 18_000_000,
      secondLinkBps: 7_500_000,
      systemProxyApplied: false,
    });
    expect(bothLinksFlowing.tone).toBe("boosted");
    expect(bothLinksFlowing.headline).toBe("Your internet is boosted");

    const boostOff = resolveHomeBoostStatus({
      errorMsg: null,
      hasTwoLinks: true,
      isRunning: false,
      hasRecentBoostTraffic: false,
      wifiBps: 0,
      secondLinkBps: 0,
      systemProxyApplied: false,
    });
    expect(boostOff.tone).toBe("ready");
    expect(boostOff.headline).toBe("Ready. Turn on Boost to use both connections");

    const singleLink = resolveHomeBoostStatus({
      errorMsg: null,
      hasTwoLinks: false,
      isRunning: true,
      hasRecentBoostTraffic: false,
      wifiBps: 12_000_000,
      secondLinkBps: null,
      systemProxyApplied: false,
    });
    expect(singleLink.tone).toBe("neutral");
    expect(singleLink.headline).toBe(
      "Connect a second network (like phone USB tethering) to boost your internet",
    );
  });

  it("tracks the 30s Boost activity window accurately without counting stale history", () => {
    const t0 = 1_000_000;
    const staleInitial = makeTelemetry({ activeFlowsCount: 0, totalRxBytes: 5_000_000, totalFlowsCount: 12 });
    const ts0 = updateLastBoostTrafficAt(null, staleInitial, t0, null);
    expect(ts0).toBeNull();
    expect(isBoostTrafficRecent(ts0, t0, 0)).toBe(false);

    const byteDelta = makeTelemetry({ activeFlowsCount: 0, totalRxBytes: 5_500_000, totalFlowsCount: 13 });
    const ts1 = updateLastBoostTrafficAt(staleInitial, byteDelta, t0 + 2_000, ts0);
    expect(ts1).toBe(t0 + 2_000);
    expect(isBoostTrafficRecent(ts1, t0 + 15_000, 0)).toBe(true);
    expect(isBoostTrafficRecent(ts1, t0 + 2_000 + BOOST_TRAFFIC_ACTIVE_WINDOW_MS + 1, 0)).toBe(false);
  });

  it("renders Boost ON idle state with PC hint, sparkline, per-link speeds, and hides Phone data card when no limit is set", async () => {
    resetStores();
    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "list_network_interfaces":
          return [WIFI_CONNECTED, PHONE_USB_CONNECTED];
        case "get_local_proxy_status":
          return makeTelemetry({ isRunning: true, activeFlowsCount: 0, phoneDailyUsedBytes: 0 });
        case "get_system_proxy_status":
          return { applied: false, systemProxyEnabled: false, hasPendingBackup: false };
        case "get_reliability_settings":
          return {
            safeSitesWifiOnly: true,
            customBypassDomains: [],
            defaultBypassDomains: [],
            affinityMode: "smart",
            affinitySmartMaxFlows: 2,
            affinityWindowSecs: 300,
            phoneDailyLimitMib: 0,
            phoneMonthlyLimitMib: 0,
          };
        case "get_traffic_snapshot":
          return {
            sampledAt: "2026-12-14T12:00:00Z",
            source: "GetIfTable2",
            monitorActive: true,
            interfaces: [
              {
                interfaceId: "{wifi-guid}",
                interfaceIndex: 9,
                name: "Wi-Fi",
                description: "Intel(R) Wi-Fi 6",
                kind: "wifi",
                isPhysical: true,
                isUp: true,
                rxBps: 0,
                txBps: 0,
                sessionRxBytes: 0,
                sessionTxBytes: 0,
                totalRxBytes: 0,
                totalTxBytes: 0,
                counterReset: false,
              },
              {
                interfaceId: "{usb-guid}",
                interfaceIndex: 14,
                name: "Ethernet 2",
                description: "Remote NDIS based Internet Sharing Device",
                kind: "ethernet",
                isPhysical: true,
                isUp: true,
                rxBps: 0,
                txBps: 0,
                sessionRxBytes: 0,
                sessionTxBytes: 0,
                totalRxBytes: 0,
                totalTxBytes: 0,
                counterReset: false,
              },
            ],
            physicalRxBps: 0,
            physicalTxBps: 0,
            sessionRxBytes: 0,
            sessionTxBytes: 0,
            totalRxBytes: 0,
            totalTxBytes: 0,
            peakCombinedBps: 0,
          };
        case "get_traffic_history":
          return [
            {
              interfaceId: "__all__",
              interfaceIndex: 0,
              rxRateBps: 10_000_000,
              txRateBps: 500_000,
              rxBytes: 1000,
              txBytes: 100,
              counterReset: false,
              sampledAt: "2026-12-14T11:59:30Z",
            },
            {
              interfaceId: "__all__",
              interfaceIndex: 0,
              rxRateBps: 0,
              txRateBps: 0,
              rxBytes: 1000,
              txBytes: 100,
              counterReset: false,
              sampledAt: "2026-12-14T12:00:00Z",
            },
          ];
        default:
          return null;
      }
    });

    const { container } = render(<HomePage />);

    await waitFor(() => {
      expect(screen.getByText("Boost is ready. Waiting for app traffic.")).toBeInTheDocument();
    });

    expect(
      screen.getByText("Turn on 'Apply to my PC' in Boost to send apps through Boost"),
    ).toBeInTheDocument();
    expect(screen.getByRole("img", { name: "Live speed over the last 60 seconds" })).toBeInTheDocument();
    expect(screen.getByText(/Peak \(last 60 s\)/i)).toBeInTheDocument();
    expect(screen.getByText("Wi-Fi 0.0 Mbps · Phone (USB) 0.0 Mbps")).toBeInTheDocument();
    expect(screen.getAllByText("0% share of traffic").length).toBe(2);
    expect(screen.getByText("No active downloads")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add download" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Open Downloads →" })).toBeInTheDocument();
    expect(screen.queryByText("Phone data today")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Set a limit" })).toBeInTheDocument();
    expect(screen.getByText("DNS protection")).toBeInTheDocument();
    expect(screen.getByText("Phishing protection")).toBeInTheDocument();
    expect(screen.getByText("Firewall")).toBeInTheDocument();

    const text = container.textContent ?? "";
    for (const pat of FORBIDDEN_JARGON) {
      expect(text).not.toMatch(pat);
    }
  });

  it("shows probed per-link latency and share of traffic %, hiding latency when unprobed", async () => {
    resetStores();
    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "list_network_interfaces":
          return [WIFI_CONNECTED, PHONE_USB_CONNECTED];
        case "list_wan_paths":
          return [
            {
              pathId: "wifi-if9",
              interfaceId: "{wifi-guid}",
              interfaceIndex: 9,
              rttMs: 18.4,
              lastHealthCheckMs: 1_797_000_000_000,
              available: true,
              state: "healthy",
            },
            {
              pathId: "usb-if14",
              interfaceId: "{usb-guid}",
              interfaceIndex: 14,
              rttMs: 0,
              lastHealthCheckMs: 0,
              available: true,
              state: "disconnected",
            },
          ];
        case "get_local_proxy_status":
          return makeTelemetry({ isRunning: true, activeFlowsCount: 2, totalRxBytes: 5_000_000 });
        case "get_traffic_snapshot":
          return {
            sampledAt: "2026-12-14T12:00:00Z",
            source: "GetIfTable2",
            monitorActive: true,
            interfaces: [
              {
                interfaceId: "{wifi-guid}",
                interfaceIndex: 9,
                name: "Wi-Fi",
                description: "Intel(R) Wi-Fi 6",
                kind: "wifi",
                isPhysical: true,
                isUp: true,
                rxBps: 25_000_000,
                txBps: 0,
                sessionRxBytes: 0,
                sessionTxBytes: 0,
                totalRxBytes: 0,
                totalTxBytes: 0,
                counterReset: false,
              },
              {
                interfaceId: "{usb-guid}",
                interfaceIndex: 14,
                name: "Ethernet 2",
                description: "Remote NDIS based Internet Sharing Device",
                kind: "ethernet",
                isPhysical: true,
                isUp: true,
                rxBps: 15_000_000,
                txBps: 0,
                sessionRxBytes: 0,
                sessionTxBytes: 0,
                totalRxBytes: 0,
                totalTxBytes: 0,
                counterReset: false,
              },
            ],
            physicalRxBps: 40_000_000,
            physicalTxBps: 0,
            sessionRxBytes: 0,
            sessionTxBytes: 0,
            totalRxBytes: 0,
            totalTxBytes: 0,
            peakCombinedBps: 40_000_000,
          };
        default:
          return null;
      }
    });

    render(<HomePage />);

    await waitFor(() => {
      expect(screen.getByText("Latency 18 ms")).toBeInTheDocument();
    });
    expect(screen.queryByText(/Latency 0 ms/i)).not.toBeInTheDocument();
    expect(screen.getByText("63% share of traffic")).toBeInTheDocument();
    expect(screen.getByText("38% share of traffic")).toBeInTheDocument();
  });

  it("prompts once on first Boost ON with phone connected, requires explicit No limit, and remembers chosen limit", async () => {
    resetStores();
    let isRunning = false;
    let savedDailyMib = 0;
    let startCalls = 0;

    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      switch (command) {
        case "list_network_interfaces":
          return [WIFI_CONNECTED, PHONE_USB_CONNECTED];
        case "get_local_proxy_status":
          return makeTelemetry({ isRunning, activeFlowsCount: 0, phoneDailyUsedBytes: 0 });
        case "get_reliability_settings":
          return {
            safeSitesWifiOnly: true,
            customBypassDomains: [],
            defaultBypassDomains: [],
            affinityMode: "smart",
            affinitySmartMaxFlows: 2,
            affinityWindowSecs: 300,
            phoneDailyLimitMib: savedDailyMib,
            phoneMonthlyLimitMib: 0,
          };
        case "set_reliability_settings": {
          const req = (args as { settings: { phoneDailyLimitMib: number } }).settings;
          savedDailyMib = req.phoneDailyLimitMib;
          return {
            safeSitesWifiOnly: true,
            customBypassDomains: [],
            defaultBypassDomains: [],
            affinityMode: "smart",
            affinitySmartMaxFlows: 2,
            affinityWindowSecs: 300,
            phoneDailyLimitMib: savedDailyMib,
            phoneMonthlyLimitMib: 0,
          };
        }
        case "start_local_proxy":
          startCalls += 1;
          isRunning = true;
          return makeTelemetry({ isRunning: true });
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<HomePage />);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "Turn Boost ON" })).toBeEnabled();
    });

    // Click Turn Boost ON -> friendly one-time prompt opens; Cancel must NOT remember No limit or start Boost.
    await user.click(screen.getByRole("button", { name: "Turn Boost ON" }));
    const dialog = await screen.findByRole("dialog", { name: "Set a daily phone data limit" });
    expect(dialog).toBeInTheDocument();
    expect(startCalls).toBe(0);
    await user.click(screen.getByRole("button", { name: "Cancel" }));
    expect(readRememberedPhoneLimitChoice()).toBeNull();
    expect(
      shouldPromptPhoneLimitOnBoostOn({
        hasPhoneLink: true,
        reliability: {
          safeSitesWifiOnly: true,
          customBypassDomains: [],
          defaultBypassDomains: [],
          affinityMode: "smart",
          affinitySmartMaxFlows: 2,
          affinityWindowSecs: 300,
          phoneDailyLimitMib: 0,
          phoneMonthlyLimitMib: 0,
        },
        rememberedChoice: readRememberedPhoneLimitChoice(),
      }),
    ).toBe(true);

    // Click Turn Boost ON again -> choose "2 GB" preset -> saves 2048 MiB, starts Boost, and won't re-prompt.
    await user.click(screen.getByRole("button", { name: "Turn Boost ON" }));
    expect(screen.getByRole("button", { name: "1 GB" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "5 GB" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Custom" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "No limit" })).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "2 GB" }));

    await waitFor(() => {
      expect(savedDailyMib).toBe(2048);
      expect(startCalls).toBe(1);
      expect(readRememberedPhoneLimitChoice()).toBe("limit:2048");
    });

    // Also verify explicit No limit remembers choice cleanly when limit is 0.
    window.localStorage.removeItem(PHONE_LIMIT_PROMPT_STORAGE_KEY);
    savedDailyMib = 0;
    isRunning = false;
    const secondView = render(<HomePage />);
    await waitFor(() => {
      expect(secondView.getAllByRole("button", { name: "Turn Boost ON" }).length).toBeGreaterThan(0);
    });
    await user.click(secondView.getAllByRole("button", { name: "Turn Boost ON" })[0]);
    await user.click(await screen.findByRole("button", { name: "No limit" }));
    await waitFor(() => {
      expect(readRememberedPhoneLimitChoice()).toBe("no-limit");
      expect(startCalls).toBe(2);
    });
  });

  it("shows Phone data today progress bar when daily limit is set and hides missing sparkline/rates honestly", async () => {
    resetStores();
    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "list_network_interfaces":
          return [WIFI_CONNECTED];
        case "get_local_proxy_status":
          return makeTelemetry({
            isRunning: false,
            activeFlowsCount: 0,
            phoneDailyUsedBytes: 250 * 1_048_576,
          });
        case "get_reliability_settings":
          return {
            safeSitesWifiOnly: true,
            customBypassDomains: [],
            defaultBypassDomains: [],
            affinityMode: "smart",
            affinitySmartMaxFlows: 2,
            affinityWindowSecs: 300,
            phoneDailyLimitMib: 500,
            phoneMonthlyLimitMib: 2000,
          };
        case "get_traffic_snapshot":
          return {
            sampledAt: "2026-12-14T12:00:00Z",
            source: "GetIfTable2",
            monitorActive: true,
            interfaces: [],
            physicalRxBps: null,
            physicalTxBps: null,
            sessionRxBytes: 0,
            sessionTxBytes: 0,
            totalRxBytes: 0,
            totalTxBytes: 0,
            peakCombinedBps: 0,
          };
        case "get_traffic_history":
          return [];
        default:
          return null;
      }
    });

    render(<HomePage />);

    await waitFor(() => {
      expect(screen.getByText("Phone data today")).toBeInTheDocument();
    });
    expect(screen.getByText("Second network - not connected")).toBeInTheDocument();
    expect(
      screen.getByText("Add a second connection (phone USB, hotspot, or second internet) to boost."),
    ).toBeInTheDocument();
    expect(screen.getByText("250 MB")).toBeInTheDocument();
    expect(screen.getByText("/ 500 MB")).toBeInTheDocument();
    expect(
      screen.queryByRole("img", { name: "Live speed over the last 60 seconds" }),
    ).not.toBeInTheDocument();
  });
});
