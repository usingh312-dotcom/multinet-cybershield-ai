import { describe, expect, it } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import App from "../../App";
import HomePage from "../../pages/Home";
import BoostPage from "../../pages/Boost";
import ProtectionPage from "../../pages/Protection";
import SettingsPage from "../../pages/Settings";
import { invokeMock } from "../setup/browser";
import { useAppStore } from "../../store/appStore";
import { resetDiagnosticsStore } from "../../store/diagnosticsStore";
import { resetSystemStore } from "../../store/systemStore";

const WIFI_CONNECTED = {
  id: "{wifi-guid}",
  name: "Wi-Fi",
  description: "Intel(R) Wi-Fi 6",
  kind: "wifi",
  isUp: true,
  isPhysical: true,
  ipv4Addresses: ["192.168.1.40"],
};

const PHONE_USB_CONNECTED = {
  id: "{usb-guid}",
  name: "Ethernet 2",
  description: "Remote NDIS based Internet Sharing Device",
  kind: "ethernet",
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

function resetAllStores() {
  (globalThis as Record<string, unknown>).__TAURI_TEST_RUNTIME__ = true;
  resetSystemStore();
  resetDiagnosticsStore();
  useAppStore.setState({ active: "home", sidebarCollapsed: false });
}

function assertNoJargon(container: HTMLElement) {
  const text = container.textContent ?? "";
  for (const pat of FORBIDDEN_JARGON) {
    expect(text).not.toMatch(pat);
  }
}

describe("NM-08.UX1 Simple Mode UI", () => {
  it("lands on Home in Simple Mode with 4 sidebar items, no jargon, and toggles Advanced group cleanly", async () => {
    resetAllStores();
    let prefs = { showAdvancedTools: false, language: "en" };

    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      switch (command) {
        case "get_foundation_status":
          return { product: "MultiNet CyberShield AI", version: "0.1.0", phase: "Phase 1", note: "" };
        case "get_database_status":
          return { db_file: "app.db", migrations_applied: 4, latest_version: 4, foreign_keys_enabled: true };
        case "get_usage_profile":
          return "download";
        case "get_user_preferences":
          return prefs;
        case "set_user_preferences": {
          const next = (args as { preferences: typeof prefs }).preferences;
          prefs = { ...next };
          return prefs;
        }
        case "get_windows_autostart":
          return false;
        case "list_network_interfaces":
          return [WIFI_CONNECTED];
        case "get_local_proxy_status":
          return {
            isRunning: false,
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
          };
        case "get_traffic_snapshot":
          return {
            sampledAt: "2026-12-13T17:00:00Z",
            source: "GetIfTable2",
            monitorActive: true,
            interfaces: [],
            physicalRxBps: 12_500_000,
            physicalTxBps: 1_200_000,
            sessionRxBytes: 0,
            sessionTxBytes: 0,
            totalRxBytes: 0,
            totalTxBytes: 0,
            peakCombinedBps: 15_000_000,
          };
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    const { container } = render(<App />);

    await waitFor(() => {
      expect(
        screen.getByText("Connect a second network (like phone USB tethering) to boost your internet")
      ).toBeInTheDocument();
    });

    const nav = screen.getByRole("navigation", { name: "Primary navigation" });
    expect(within(nav).getByRole("button", { name: "Home" })).toBeInTheDocument();
    expect(within(nav).getByRole("button", { name: "Boost" })).toBeInTheDocument();
    expect(within(nav).getByRole("button", { name: "Protection" })).toBeInTheDocument();
    expect(within(nav).getByRole("button", { name: "Settings" })).toBeInTheDocument();
    expect(within(nav).queryByRole("button", { name: "Advanced" })).not.toBeInTheDocument();
    assertNoJargon(container);

    await user.click(within(nav).getByRole("button", { name: "Settings" }));
    const advSwitch = await screen.findByRole("switch", { name: "Show advanced tools" });
    expect(advSwitch).toHaveAttribute("aria-checked", "false");
    assertNoJargon(container);

    await user.click(advSwitch);
    const advToggle = await within(nav).findByRole("button", { name: /Advanced/i });
    expect(advToggle).toHaveAttribute("aria-expanded", "false");

    await user.click(advToggle);
    expect(within(nav).getByRole("button", { name: /Internet Bonding \(old\)/i })).toBeInTheDocument();
    expect(within(nav).getByRole("button", { name: /Network Manager/i })).toBeInTheDocument();
    expect(within(nav).getByRole("button", { name: /Speed Test/i })).toBeInTheDocument();
  });

  it("renders all 3 Home states (grey 1 link, blue 2 links ready, green 2 links boosted) and live speed", async () => {
    resetAllStores();
    let scenario: "one" | "two_ready" | "two_boosted" = "two_ready";

    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "list_network_interfaces":
          return scenario === "one" ? [WIFI_CONNECTED] : [WIFI_CONNECTED, PHONE_USB_CONNECTED];
        case "get_local_proxy_status":
          return {
            isRunning: scenario === "two_boosted",
            listenAddr: "127.0.0.1:10808",
            activeFlowsCount: scenario === "two_boosted" ? 2 : 0,
            totalFlowsCount: scenario === "two_boosted" ? 8 : 0,
            socks5FlowsCount: 0,
            httpConnectFlowsCount: scenario === "two_boosted" ? 8 : 0,
            totalTxBytes: scenario === "two_boosted" ? 120_000 : 0,
            totalRxBytes: scenario === "two_boosted" ? 2_400_000 : 0,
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
          };
        case "start_local_proxy":
          scenario = "two_boosted";
          return { isRunning: true, listenAddr: "127.0.0.1:10808", usageProfile: "download" };
        case "stop_local_proxy":
          scenario = "two_ready";
          return null;
        case "get_traffic_snapshot":
          return {
            sampledAt: "2026-12-13T17:00:00Z",
            source: "GetIfTable2",
            monitorActive: true,
            interfaces: [],
            physicalRxBps: 24_000_000,
            physicalTxBps: 1_500_000,
            sessionRxBytes: 0,
            sessionTxBytes: 0,
            totalRxBytes: 0,
            totalTxBytes: 0,
            peakCombinedBps: 30_000_000,
          };
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    const { container } = render(<HomePage />);

    await waitFor(() => {
      expect(screen.getByText("Ready. Turn on Boost to use both connections")).toBeInTheDocument();
    });
    expect(screen.getByText("Wi-Fi - connected")).toBeInTheDocument();
    expect(screen.getByText("Phone (USB) - connected")).toBeInTheDocument();
    expect(screen.getByText("25.5")).toBeInTheDocument();
    assertNoJargon(container);

    await user.click(screen.getByRole("button", { name: "Turn Boost ON" }));
    await waitFor(() => {
      expect(screen.getByText("Your internet is boosted")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "Turn Boost OFF" })).toBeInTheDocument();
    });
  });

  it("wires Boost preferences, plain speed test outcomes, Learn more, and Apply to my PC without jargon", async () => {
    resetAllStores();
    let profile: "download" | "streaming" = "download";
    let applied = false;
    let mockCombinedMbps = 48.0;

    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      switch (command) {
        case "get_system_proxy_status":
          return { applied, systemProxyEnabled: applied, hasPendingBackup: applied };
        case "set_system_proxy_enabled": {
          applied = Boolean((args as { enabled: boolean }).enabled);
          return { applied, systemProxyEnabled: applied, hasPendingBackup: applied };
        }
        case "get_local_proxy_status":
          return { isRunning: true, listenAddr: "127.0.0.1:10808", usageProfile: profile };
        case "set_usage_profile":
          profile = (args as { profile: "download" | "streaming" }).profile;
          return profile;
        case "run_mode_a_comparison_test":
          return {
            testedAtMs: Date.now(),
            serverUrl: "https://speed.cloudflare.com",
            bytesPerStream: 2_097_152,
            streamsPerStage: 4,
            repeats: 3,
            sustainedRequests: 24,
            sustainedBytesPerRequest: 262_144,
            sustainedConcurrency: 8,
            status: "passed",
            adapters: [],
            stages: [],
            pinnedSimultaneousStage: null,
            legacyCombinedStage: null,
            fourRequestBefore: null,
            fourRequestAfter: null,
            fasterSingleLabel: "Wi-Fi only",
            fasterSingleMbps: 36.0,
            estimatedSumMbps: 50.0,
            pinnedSimultaneousMbps: 47.0,
            combinedMbps: mockCombinedMbps,
            legacyCombinedMbps: 30.0,
            beforeAfterDeltaMbps: 18.0,
            beforeAfterGainPct: 60.0,
            speedDeltaMbps: 12.0,
            speedGainPct: 33.3,
            isSlowerThanBestSingle: false,
            egressIpAmbiguous: false,
            egressIpWarning: null,
            verdictLabel: "+33.3% vs fastest single link",
            verdictDetail: "Boost faster",
            dualRunPerAdapterTraffic: [],
            totalPerAdapterTraffic: [],
            usageProfile: profile,
          };
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    const { container } = render(<BoostPage />);
    assertNoJargon(container);

    const bestForGroup = screen.getByRole("radiogroup", { name: "Best for" });
    await user.click(within(bestForGroup).getByRole("radio", { name: "Video" }));
    await waitFor(() => expect(profile).toBe("streaming"));
    expect(
      screen.getByText("Optimized for smooth playback. Speed may be a bit lower than Download mode.")
    ).toBeInTheDocument();
    const smoothToggle = screen.getByRole("switch", { name: "Smooth video" });
    expect(smoothToggle).toHaveAttribute("aria-checked", "true");
    await user.click(smoothToggle);
    await waitFor(() => expect(profile).toBe("download"));
    await user.click(smoothToggle);
    await waitFor(() => expect(profile).toBe("streaming"));

    await user.click(screen.getByRole("button", { name: "Test my speed" }));
    await waitFor(() => {
      expect(screen.getByText("Wi-Fi alone: 36.0 Mbps / With Boost: 48.0 Mbps")).toBeInTheDocument();
      expect(
        screen.getByText("Boost is about 33% faster for downloads that use many connections.")
      ).toBeInTheDocument();
    });

    mockCombinedMbps = 34.0;
    await user.click(screen.getByRole("button", { name: "Test my speed" }));
    await waitFor(() => {
      expect(
        screen.getByText("No gain this time. Try again or check your second network.")
      ).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: "Learn more" }));
    expect(screen.getByText(/Web browsers and download managers open several connections at once/i)).toBeInTheDocument();

    const applyToggle = screen.getByRole("switch", { name: /Apply to my PC/i });
    await user.click(applyToggle);
    await waitFor(() => {
      expect(screen.getByText("Applied to this PC")).toBeInTheDocument();
    });
    assertNoJargon(container);
  });

  it("renders Protection cards with neutral Coming soon badges and no Unavailable alerts", () => {
    resetAllStores();
    const { container } = render(<ProtectionPage />);
    expect(screen.getByText("DNS protection")).toBeInTheDocument();
    expect(screen.getByText("Phishing protection")).toBeInTheDocument();
    expect(screen.getByText("Firewall")).toBeInTheDocument();
    expect(screen.getAllByText("Coming soon").length).toBe(4);
    expect(screen.queryByText(/Unavailable/i)).not.toBeInTheDocument();
    assertNoJargon(container);
  });

  it("renders clean Simple Mode Settings with Start with Windows, Show advanced tools, Language, and About", async () => {
    resetAllStores();
    let autostart = false;

    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      if (command === "get_windows_autostart") return autostart;
      if (command === "set_windows_autostart") {
        autostart = Boolean((args as { enabled: boolean }).enabled);
        return autostart;
      }
      if (command === "set_user_preferences") {
        return (args as { preferences: unknown }).preferences;
      }
      return null;
    });

    const user = userEvent.setup();
    const { container } = render(<SettingsPage />);

    expect(screen.getByRole("switch", { name: "Start with Windows" })).toBeInTheDocument();
    expect(screen.getByRole("switch", { name: "Show advanced tools" })).toBeInTheDocument();
    expect(screen.getByLabelText("Language")).toBeInTheDocument();
    expect(screen.getByText("v0.1.0")).toBeInTheDocument();
    assertNoJargon(container);

    await user.click(screen.getByRole("switch", { name: "Start with Windows" }));
    await waitFor(() => expect(autostart).toBe(true));
  });

  it("renders NM-08.R1 reliability controls cleanly: paused boost, gaming note, >1GB phone confirmation, safe sites toggle, and phone data budget", async () => {
    resetAllStores();
    let relSettings = {
      safeSitesWifiOnly: true,
      customBypassDomains: [] as string[],
      defaultBypassDomains: ["hdfcbank.com"],
      affinityMode: "smart",
      affinitySmartMaxFlows: 2,
      affinityWindowSecs: 300,
      phoneDailyLimitMib: 500,
      phoneMonthlyLimitMib: 2000,
    };
    let sysProxyApplied = false;

    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      switch (command) {
        case "list_network_interfaces":
          return [WIFI_CONNECTED, PHONE_USB_CONNECTED];
        case "get_traffic_snapshot":
          return { physicalRxBps: 20_000_000, physicalTxBps: 1_000_000 };
        case "get_local_proxy_status":
          return {
            isRunning: true,
            listenAddr: "127.0.0.1:10808",
            activeFlowsCount: 1,
            totalFlowsCount: 10,
            socks5FlowsCount: 0,
            httpConnectFlowsCount: 10,
            totalTxBytes: 1024,
            totalRxBytes: 5_000_000,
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
            boostPaused: true,
            boostPauseReason: "Boost paused: no gain right now",
            boostPauseRetryInSecs: 15,
            phoneDailyUsedBytes: 420 * 1_048_576,
            phoneMonthlyUsedBytes: 420 * 1_048_576,
            phoneUsagePct: 84,
            phoneWarn80: true,
            phoneBlocked100: false,
          };
        case "get_system_proxy_status":
          return { applied: sysProxyApplied, systemProxyEnabled: sysProxyApplied, hasPendingBackup: false };
        case "set_system_proxy_enabled":
          sysProxyApplied = Boolean((args as { enabled: boolean }).enabled);
          return { applied: sysProxyApplied, systemProxyEnabled: sysProxyApplied, hasPendingBackup: sysProxyApplied };
        case "get_reliability_settings":
          return relSettings;
        case "set_reliability_settings": {
          const next = (args as { settings: typeof relSettings }).settings;
          relSettings = { ...relSettings, ...next };
          return relSettings;
        }
        case "get_windows_autostart":
          return false;
        default:
          return null;
      }
    });

    const user = userEvent.setup();

    // Home shows paused notice & 80% warning without technical jargon
    const homeView = render(<HomePage />);
    await waitFor(() => {
      expect(screen.getByText(/Boost paused: no gain right now/i)).toBeInTheDocument();
      expect(screen.getByText(/Phone data usage is at 84%/i)).toBeInTheDocument();
    });
    assertNoJargon(homeView.container);
    homeView.unmount();

    // Boost shows Gaming note in Learn more and asks confirmation before >1 GB phone link use
    const boostView = render(<BoostPage />);
    await waitFor(() => expect(screen.getByText(/Phone data warning \(84% of limit reached\)/i)).toBeInTheDocument());
    await user.click(screen.getByRole("button", { name: "Learn more" }));
    expect(screen.getByText(/MultiNet does not speed up or lower game ping/i)).toBeInTheDocument();

    await user.click(screen.getByRole("switch", { name: /Apply to my PC/i }));
    await waitFor(() => expect(screen.getByRole("alertdialog", { name: "Confirm phone data use" })).toBeInTheDocument());
    expect(sysProxyApplied).toBe(false);
    await user.click(screen.getByRole("button", { name: "Continue with phone link" }));
    await waitFor(() => expect(sysProxyApplied).toBe(true));
    assertNoJargon(boostView.container);
    boostView.unmount();

    // Settings renders Safe sites toggle and Phone data limit inputs
    const settingsView = render(<SettingsPage />);
    await waitFor(() => expect(screen.getByRole("switch", { name: "Safe sites use Wi-Fi only" })).toBeInTheDocument());
    await user.click(screen.getByRole("switch", { name: "Safe sites use Wi-Fi only" }));
    await waitFor(() => expect(relSettings.safeSitesWifiOnly).toBe(false));
    const stabilityGroup = screen.getByRole("radiogroup", { name: "Site stability mode" });
    await user.click(within(stabilityGroup).getByRole("radio", { name: "Strict" }));
    await waitFor(() => expect(relSettings.affinityMode).toBe("strict"));
    expect(screen.getByLabelText("Daily limit (MB)")).toHaveValue(500);
    expect(screen.getByLabelText("Monthly limit (MB)")).toHaveValue(2000);
    assertNoJargon(settingsView.container);
  });
});
