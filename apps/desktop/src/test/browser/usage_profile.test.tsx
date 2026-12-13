import { describe, expect, it } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import InternetBondingPage from "../../pages/InternetBonding";
import SpeedTestPage from "../../pages/SpeedTest";
import { ApplicationHeader } from "../../components/ApplicationHeader";
import { invokeMock } from "../setup/browser";
import { resetDiagnosticsStore } from "../../store/diagnosticsStore";
import { resetSystemStore } from "../../store/systemStore";
import { useAppStore } from "../../store/appStore";

function enterNativeRuntime() {
  (globalThis as Record<string, unknown>).__TAURI_TEST_RUNTIME__ = true;
  resetSystemStore();
  resetDiagnosticsStore();
  useAppStore.setState({ active: "internet-bonding" });
}

describe("NM-08.W2 Usage Profile Selector (Download / Streaming)", () => {
  it("renders segmented control, helper text, honest single-connection note, persists selection, and updates status bar", async () => {
    enterNativeRuntime();
    let persistedProfile: "download" | "streaming" = "download";

    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      switch (command) {
        case "list_network_interfaces":
          return [];
        case "list_wan_paths":
          return [];
        case "get_bonding_status":
          return {
            state: "IDLE",
            strategy: "WeightedAggregation",
            sessionId: null,
            activePathsCount: 0,
            degradedPathsCount: 0,
            aggregatedThroughputBps: 0,
            totalTxBytes: 0,
            totalRxBytes: 0,
            uptimeSeconds: 0,
            lastEvent: null,
          };
        case "get_speed_test_history":
          return [];
        case "get_local_proxy_status":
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
            healthyPathsCount: 2,
            usageProfile: persistedProfile,
            usageProfileHistory: [],
          };
        case "set_usage_profile": {
          const req = args as { profile: "download" | "streaming" };
          persistedProfile = req.profile;
          return persistedProfile;
        }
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
            fasterSingleLabel: "Wi-Fi",
            fasterSingleMbps: 35.0,
            estimatedSumMbps: 42.0,
            pinnedSimultaneousMbps: 41.0,
            combinedMbps: 43.0,
            legacyCombinedMbps: 30.0,
            beforeAfterDeltaMbps: 13.0,
            beforeAfterGainPct: 43.3,
            speedDeltaMbps: 8.0,
            speedGainPct: 22.9,
            isSlowerThanBestSingle: false,
            egressIpAmbiguous: false,
            egressIpWarning: null,
            verdictLabel: "+22.9% vs fastest single link",
            verdictDetail: "Profile test run.",
            dualRunPerAdapterTraffic: [],
            totalPerAdapterTraffic: [],
            usageProfile: (args as { request?: { usageProfile?: "download" | "streaming" } })?.request?.usageProfile ?? persistedProfile,
          };
        default:
          throw new Error(`unexpected command: ${command}`);
      }
    });

    const user = userEvent.setup();
    render(
      <>
        <ApplicationHeader />
        <InternetBondingPage />
      </>
    );

    const group = await screen.findByRole("radiogroup", { name: "Usage profile" });
    const downloadBtn = within(group).getByRole("radio", { name: /Download/i });
    const streamingBtn = within(group).getByRole("radio", { name: /Streaming/i });

    expect(downloadBtn).toHaveAttribute("aria-checked", "true");
    expect(streamingBtn).toHaveAttribute("aria-checked", "false");
    expect(screen.getByText("Best speed for downloads and large files.")).toBeInTheDocument();
    expect(screen.getByText("Smoother video and calls, may reduce peak speed.")).toBeInTheDocument();
    expect(
      screen.getByText(
        "Single-file downloads use one connection and run at the speed of one link; speed gain applies to multiple connections."
      )
    ).toBeInTheDocument();
    expect(screen.getByLabelText("Active Mode A usage profile: Download")).toBeInTheDocument();

    await user.click(streamingBtn);

    await waitFor(() => {
      expect(persistedProfile).toBe("streaming");
      expect(streamingBtn).toHaveAttribute("aria-checked", "true");
      expect(screen.getByLabelText("Active Mode A usage profile: Streaming")).toBeInTheDocument();
    });
  });

  it("labels SpeedTest hero result card and history rows with the profile used", async () => {
    enterNativeRuntime();

    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "list_network_interfaces":
          return [];
        case "get_bonding_status":
          return {
            state: "IDLE",
            strategy: "WeightedAggregation",
            sessionId: null,
            activePathsCount: 0,
            degradedPathsCount: 0,
            aggregatedThroughputBps: 0,
            totalTxBytes: 0,
            totalRxBytes: 0,
            uptimeSeconds: 0,
            lastEvent: null,
          };
        case "get_local_proxy_status":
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
            healthyPathsCount: 1,
            usageProfile: "streaming",
          };
        case "get_speed_test_history":
          return [
            {
              id: "st-1",
              serverUrl: "https://speed.cloudflare.com",
              serverName: "Cloudflare",
              interfaceId: "multi-wan",
              interfaceLocalIp: null,
              downloadMbps: 44.2,
              uploadMbps: 12.1,
              pingMs: 18.4,
              jitterMs: 3.2,
              lossPct: 0,
              durationMs: 4200,
              startedAt: "2026-12-13T16:00:00Z",
              completedAt: "2026-12-13T16:00:05Z",
              usageProfile: "streaming",
            },
          ];
        default:
          throw new Error(`unexpected command: ${command}`);
      }
    });

    render(<SpeedTestPage />);

    await waitFor(() => {
      expect(screen.getByText("Profile: Streaming")).toBeInTheDocument();
      expect(screen.getByText("Streaming")).toBeInTheDocument();
    });
  });
});
