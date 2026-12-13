import { describe, expect, it } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import InternetBondingPage from "../../pages/InternetBonding";
import { ApplicationSidebar } from "../../components/ApplicationSidebar";
import type { BackendBondingStatus } from "../../api";
import { invokeMock } from "../setup/browser";
import { resetSystemStore, useSystemStore } from "../../store/systemStore";

function enterNativeRuntime() {
  (globalThis as Record<string, unknown>).__TAURI_TEST_RUNTIME__ = true;
}

const WIFI_INTERFACE = {
  id: "adapter-wifi-guid",
  name: "Wi-Fi",
  description: "Realtek RTL8822CE 802.11ac PCIe Adapter",
  kind: "wifi",
  interfaceIndex: 10,
  isUp: true,
  isPhysical: true,
  ipv4Addresses: ["192.168.1.20"],
  ipv6Addresses: [],
  macAddress: "AA:BB:CC:DD:EE:FF",
  mtu: 1500,
  linkSpeedBps: 866_700_000,
  gateways: ["192.168.1.1"],
  ipv4Metric: 50,
  isDefaultRoute: false,
};

const USB_INTERFACE = {
  id: "adapter-eth-guid",
  name: "Ethernet 2",
  description: "Remote NDIS based Internet Sharing Device",
  kind: "ethernet",
  interfaceIndex: 15,
  isUp: true,
  isPhysical: true,
  ipv4Addresses: ["10.49.195.236"],
  ipv6Addresses: [],
  macAddress: "00:11:22:33:44:55",
  mtu: 1500,
  linkSpeedBps: 426_000_000,
  gateways: ["10.49.195.132"],
  ipv4Metric: 5,
  isDefaultRoute: true,
};

const ETH_DISCONNECTED = {
  id: "adapter-lan-guid",
  name: "Ethernet",
  description: "Realtek Gaming GbE Family Controller",
  kind: "ethernet",
  interfaceIndex: 3,
  isUp: false,
  isPhysical: true,
  ipv4Addresses: [],
  ipv6Addresses: [],
  macAddress: "48:9E:BD:28:67:D3",
  mtu: 1500,
  linkSpeedBps: null,
  gateways: [],
  ipv4Metric: 25,
  isDefaultRoute: false,
};

const MOCK_WAN_PATHS = [
  {
    pathId: "wan-eth-001122334455",
    interfaceId: "adapter-eth-guid",
    interfaceName: "Ethernet 2",
    macAddress: "00:11:22:33:44:55",
    kind: "ethernet",
    localIp: "10.49.195.236",
    gatewayIp: "10.49.195.132",
    mtu: 1500,
    state: "healthy",
    available: true,
    rttMs: 15.0,
    lossPct: 0.0,
    jitterMs: 1.2,
    estimatedBandwidthBps: 426_000_000,
    lastHealthCheckMs: Date.now(),
    consecutiveFailures: 0,
    lastError: null,
    txBytes: 0,
    ackedBytes: 0,
    adapterGuid: "adapter-eth-guid",
    interfaceIndex: 15,
    relayObservedIp: null,
    authenticated: false,
    relayReachable: false,
    isEligible: true,
    physicalLink: "UP",
    bondingState: "ELIGIBLE",
  },
  {
    pathId: "wan-wifi-aabbccddeeff",
    interfaceId: "adapter-wifi-guid",
    interfaceName: "Wi-Fi",
    macAddress: "AA:BB:CC:DD:EE:FF",
    kind: "wifi",
    localIp: "192.168.1.20",
    gatewayIp: "192.168.1.1",
    mtu: 1500,
    state: "healthy",
    available: true,
    rttMs: 25.0,
    lossPct: 0.0,
    jitterMs: 3.5,
    estimatedBandwidthBps: 866_700_000,
    lastHealthCheckMs: Date.now(),
    consecutiveFailures: 0,
    lastError: null,
    txBytes: 0,
    ackedBytes: 0,
    adapterGuid: "adapter-wifi-guid",
    interfaceIndex: 10,
    relayObservedIp: null,
    authenticated: false,
    relayReachable: false,
    isEligible: true,
    physicalLink: "UP",
    bondingState: "ELIGIBLE",
  },
];

const MOCK_PROXY_RUNNING_ACTIVE = {
  isRunning: true,
  listenAddr: "127.0.0.1:10808",
  activeFlowsCount: 2,
  totalFlowsCount: 14,
  socks5FlowsCount: 10,
  httpConnectFlowsCount: 4,
  totalTxBytes: 2_000_000,
  totalRxBytes: 8_000_000,
  perPathActiveFlows: {
    "wan-eth-001122334455": 1,
    "wan-wifi-aabbccddeeff": 1,
  },
  perPathTotalFlows: {
    "wan-eth-001122334455": 8,
    "wan-wifi-aabbccddeeff": 6,
  },
  perPathTxBytes: {
    "wan-eth-001122334455": 1_200_000,
    "wan-wifi-aabbccddeeff": 800_000,
  },
  perPathRxBytes: {
    "wan-eth-001122334455": 5_000_000,
    "wan-wifi-aabbccddeeff": 3_000_000,
  },
  failoverEventsCount: 1,
  lastFailoverEvent: null,
  p50FailoverLatencyMs: 12.4,
  p95FailoverLatencyMs: 12.4,
  p99FailoverLatencyMs: 12.4,
  healthyPathsCount: 2,
  sampledAtMs: Date.now(),
};

const MOCK_PROXY_RUNNING_IDLE_AFTER = {
  ...MOCK_PROXY_RUNNING_ACTIVE,
  activeFlowsCount: 0,
  perPathActiveFlows: {
    "wan-eth-001122334455": 0,
    "wan-wifi-aabbccddeeff": 0,
  },
};

const MOCK_PROXY_RUNNING_ZERO = {
  ...MOCK_PROXY_RUNNING_ACTIVE,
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
};

const MOCK_PROXY_STOPPED = {
  ...MOCK_PROXY_RUNNING_ZERO,
  isRunning: false,
  healthyPathsCount: 0,
};

const MOCK_BONDING_IDLE: BackendBondingStatus = {
  state: "IDLE",
  sessionId: null,
  relayEndpoint: null,
  strategy: "WEIGHTED_AGGREGATION",
  activePathsCount: 0,
  healthyPathsCount: 0,
  authenticatedPathsCount: 0,
  aggregatedThroughputBps: 0,
  totalTxBytes: 0,
  totalRxBytes: 0,
  uptimeSeconds: 0,
  lastEvent: null,
};

const MOCK_BONDING_CONNECTED: BackendBondingStatus = {
  state: "CONNECTED",
  sessionId: "sess-abc-12345",
  relayEndpoint: "198.51.100.1:51820",
  strategy: "WEIGHTED_AGGREGATION",
  activePathsCount: 2,
  healthyPathsCount: 2,
  authenticatedPathsCount: 2,
  aggregatedThroughputBps: 180_000_000,
  totalTxBytes: 25_000_000,
  totalRxBytes: 75_000_000,
  uptimeSeconds: 120,
  lastEvent: null,
};

function setupMockResponses(overrides?: Record<string, unknown>) {
  invokeMock.mockImplementation(async (command: string, args?: unknown) => {
    if (overrides && command in overrides) {
      const val = overrides[command];
      if (typeof val === "function") {
        return (val as (a?: unknown) => unknown)(args);
      }
      if (val instanceof Error) throw val;
      return val;
    }
    switch (command) {
      case "list_network_interfaces":
        return [WIFI_INTERFACE, ETH_DISCONNECTED];
      case "list_wan_paths":
        return [MOCK_WAN_PATHS[1]];
      case "get_local_proxy_status":
        return MOCK_PROXY_STOPPED;
      case "get_bonding_status":
        return MOCK_BONDING_IDLE;
      case "get_speed_test_history":
        return [];
      case "start_local_proxy":
        return MOCK_PROXY_RUNNING_ZERO;
      case "stop_local_proxy":
        return null;
      case "test_wan_paths":
        return [];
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
          adapters: [
            {
              pathId: "wan-wifi-10",
              interfaceId: WIFI_INTERFACE.id,
              interfaceName: WIFI_INTERFACE.name,
              interfaceIndex: WIFI_INTERFACE.interfaceIndex,
              localIp: "192.168.1.20",
              kind: "wifi",
              linkSpeedBps: 866_700_000,
            },
            {
              pathId: "wan-eth-15",
              interfaceId: USB_INTERFACE.id,
              interfaceName: USB_INTERFACE.name,
              interfaceIndex: USB_INTERFACE.interfaceIndex,
              localIp: "10.49.195.236",
              kind: "ethernet",
              linkSpeedBps: 426_000_000,
            },
          ],
          stages: [
            {
              id: "single:wan-wifi-10",
              label: "Wi-Fi only",
              kind: "single",
              policy: "adaptive",
              mbps: 29.7,
              minMbps: 28.4,
              maxMbps: 30.8,
              stdDevMbps: 1.0,
              trialMbps: [28.4, 29.7, 30.8],
              medianTrialIndex: 1,
              slowestTrialIndex: 0,
              trials: [],
              bytesDownloaded: 18_874_368,
              elapsedMs: 1694,
              succeededRequests: 72,
              failedRequests: 0,
              incompleteRequests: 0,
              totalRequests: 72,
              concurrency: 8,
              repeats: 3,
              observedEgressIps: ["106.219.169.6"],
              status: "passed",
              isSlow: false,
              error: null,
              perAdapterTraffic: [],
              medianTrialPerAdapterTraffic: [],
              slowestTrialPerAdapterTraffic: [],
            },
            {
              id: "single:wan-eth-15",
              label: "Ethernet 2 only",
              kind: "single",
              policy: "adaptive",
              mbps: 6.4,
              minMbps: 5.9,
              maxMbps: 6.8,
              stdDevMbps: 0.4,
              trialMbps: [5.9, 6.4, 6.8],
              medianTrialIndex: 1,
              slowestTrialIndex: 0,
              trials: [],
              bytesDownloaded: 18_874_368,
              elapsedMs: 7864,
              succeededRequests: 72,
              failedRequests: 0,
              incompleteRequests: 0,
              totalRequests: 72,
              concurrency: 8,
              repeats: 3,
              observedEgressIps: ["152.59.172.85"],
              status: "passed",
              isSlow: false,
              error: null,
              perAdapterTraffic: [],
              medianTrialPerAdapterTraffic: [],
              slowestTrialPerAdapterTraffic: [],
            },
            {
              id: "combined",
              label: "Both links (After: Adaptive Mode A)",
              kind: "combined",
              policy: "adaptive",
              mbps: 33.8,
              minMbps: 32.5,
              maxMbps: 35.1,
              stdDevMbps: 1.1,
              trialMbps: [32.5, 33.8, 35.1],
              medianTrialIndex: 1,
              slowestTrialIndex: 0,
              trials: [
                {
                  trialIndex: 1,
                  mbps: 32.5,
                  sharedWallMs: 1548,
                  verifiedPayloadBytes: 6_291_456,
                  succeededRequests: 24,
                  failedRequests: 0,
                  incompleteRequests: 0,
                  lastDispatchOffsetMs: 1120,
                  spanWindowMs: 1540,
                  perAdapter: [
                    {
                      pathId: "wan-wifi-10",
                      interfaceId: WIFI_INTERFACE.id,
                      interfaceName: "Wi-Fi",
                      interfaceIndex: 10,
                      localIp: "192.168.1.20",
                      flows: 19,
                      rxBytes: 5_210_000,
                      txBytes: 12_000,
                      totalBytes: 5_222_000,
                      attributedPayloadBytes: 5_108_466,
                      sharePct: 81.2,
                      contributionMbps: 26.4,
                      activeTransferMs: 1490,
                      occupiedMs: 1520,
                      idleGapMs: 20,
                      idleGapWhileQueuedMs: 0,
                      tailIdleMs: 20,
                      avgConnectMs: 28,
                      maxConnectMs: 55,
                      maxFlowMs: 520,
                      ipUnicastIfVerifiedFlows: 19,
                    },
                    {
                      pathId: "wan-eth-15",
                      interfaceId: USB_INTERFACE.id,
                      interfaceName: "Ethernet 2",
                      interfaceIndex: 15,
                      localIp: "10.49.195.236",
                      flows: 5,
                      rxBytes: 1_210_000,
                      txBytes: 3_000,
                      totalBytes: 1_213_000,
                      attributedPayloadBytes: 1_182_990,
                      sharePct: 18.8,
                      contributionMbps: 6.1,
                      activeTransferMs: 1420,
                      occupiedMs: 1510,
                      idleGapMs: 30,
                      idleGapWhileQueuedMs: 10,
                      tailIdleMs: 20,
                      avgConnectMs: 65,
                      maxConnectMs: 110,
                      maxFlowMs: 690,
                      ipUnicastIfVerifiedFlows: 5,
                    },
                  ],
                },
                {
                  trialIndex: 2,
                  mbps: 33.8,
                  sharedWallMs: 1489,
                  verifiedPayloadBytes: 6_291_456,
                  succeededRequests: 24,
                  failedRequests: 0,
                  incompleteRequests: 0,
                  lastDispatchOffsetMs: 1080,
                  spanWindowMs: 1485,
                  perAdapter: [
                    {
                      pathId: "wan-wifi-10",
                      interfaceId: WIFI_INTERFACE.id,
                      interfaceName: "Wi-Fi",
                      interfaceIndex: 10,
                      localIp: "192.168.1.20",
                      flows: 20,
                      rxBytes: 5_290_000,
                      txBytes: 12_000,
                      totalBytes: 5_302_000,
                      attributedPayloadBytes: 5_155_960,
                      sharePct: 82.0,
                      contributionMbps: 27.7,
                      activeTransferMs: 1460,
                      occupiedMs: 1480,
                      idleGapMs: 5,
                      idleGapWhileQueuedMs: 0,
                      tailIdleMs: 5,
                      avgConnectMs: 25,
                      maxConnectMs: 50,
                      maxFlowMs: 490,
                      ipUnicastIfVerifiedFlows: 20,
                    },
                    {
                      pathId: "wan-eth-15",
                      interfaceId: USB_INTERFACE.id,
                      interfaceName: "Ethernet 2",
                      interfaceIndex: 15,
                      localIp: "10.49.195.236",
                      flows: 4,
                      rxBytes: 1_160_000,
                      txBytes: 3_000,
                      totalBytes: 1_163_000,
                      attributedPayloadBytes: 1_135_496,
                      sharePct: 18.0,
                      contributionMbps: 6.1,
                      activeTransferMs: 1400,
                      occupiedMs: 1450,
                      idleGapMs: 35,
                      idleGapWhileQueuedMs: 15,
                      tailIdleMs: 20,
                      avgConnectMs: 58,
                      maxConnectMs: 95,
                      maxFlowMs: 640,
                      ipUnicastIfVerifiedFlows: 4,
                    },
                  ],
                },
              ],
              bytesDownloaded: 18_874_368,
              elapsedMs: 1489,
              succeededRequests: 72,
              failedRequests: 0,
              incompleteRequests: 0,
              totalRequests: 72,
              concurrency: 8,
              repeats: 3,
              observedEgressIps: ["106.219.169.6", "152.59.172.85"],
              status: "passed",
              isSlow: false,
              error: null,
              perAdapterTraffic: [
                {
                  pathId: "wan-wifi-10",
                  interfaceId: WIFI_INTERFACE.id,
                  interfaceName: "Wi-Fi",
                  interfaceIndex: 10,
                  localIp: "192.168.1.20",
                  flows: 59,
                  rxBytes: 15_520_000,
                  txBytes: 38_000,
                  totalBytes: 15_558_000,
                  attributedPayloadBytes: 15_476_982,
                  sharePct: 82.0,
                  contributionMbps: 27.7,
                  activeTransferMs: 4380,
                  occupiedMs: 4440,
                  idleGapMs: 20,
                  idleGapWhileQueuedMs: 0,
                  tailIdleMs: 20,
                  avgConnectMs: 25,
                  maxConnectMs: 55,
                  maxFlowMs: 520,
                  ipUnicastIfVerifiedFlows: 59,
                },
                {
                  pathId: "wan-eth-15",
                  interfaceId: USB_INTERFACE.id,
                  interfaceName: "Ethernet 2",
                  interfaceIndex: 15,
                  localIp: "10.49.195.236",
                  flows: 13,
                  rxBytes: 3_410_000,
                  txBytes: 9_000,
                  totalBytes: 3_419_000,
                  attributedPayloadBytes: 3_397_386,
                  sharePct: 18.0,
                  contributionMbps: 6.1,
                  activeTransferMs: 4120,
                  occupiedMs: 4290,
                  idleGapMs: 170,
                  idleGapWhileQueuedMs: 40,
                  tailIdleMs: 130,
                  avgConnectMs: 60,
                  maxConnectMs: 110,
                  maxFlowMs: 690,
                  ipUnicastIfVerifiedFlows: 13,
                },
              ],
              medianTrialPerAdapterTraffic: [],
              slowestTrialPerAdapterTraffic: [],
            },
          ],
          pinnedSimultaneousStage: {
            id: "pinned:simultaneous",
            label: "Pinned Simultaneous (Independent Pools)",
            kind: "pinned_simultaneous",
            policy: "pinned_simultaneous",
            mbps: 35.4,
            minMbps: 34.1,
            maxMbps: 36.2,
            stdDevMbps: 0.9,
            trialMbps: [34.1, 35.4, 36.2],
            medianTrialIndex: 1,
            slowestTrialIndex: 0,
            trials: [],
            bytesDownloaded: 18_874_368,
            elapsedMs: 1420,
            succeededRequests: 72,
            failedRequests: 0,
            incompleteRequests: 0,
            totalRequests: 72,
            concurrency: 8,
            repeats: 3,
            observedEgressIps: ["106.219.169.6", "152.59.172.85"],
            status: "passed",
            isSlow: false,
            error: null,
            perAdapterTraffic: [],
            medianTrialPerAdapterTraffic: [],
            slowestTrialPerAdapterTraffic: [],
          },
          legacyCombinedStage: {
            id: "combined:round_robin",
            label: "Both links (Before: Round-Robin)",
            kind: "combined_legacy",
            policy: "round_robin",
            mbps: 13.8,
            minMbps: 12.9,
            maxMbps: 14.4,
            stdDevMbps: 0.6,
            trialMbps: [12.9, 13.8, 14.4],
            medianTrialIndex: 1,
            slowestTrialIndex: 0,
            trials: [],
            bytesDownloaded: 18_874_368,
            elapsedMs: 3647,
            succeededRequests: 72,
            failedRequests: 0,
            incompleteRequests: 0,
            totalRequests: 72,
            concurrency: 8,
            repeats: 3,
            observedEgressIps: ["106.219.169.6", "152.59.172.85"],
            status: "passed",
            isSlow: false,
            error: null,
            perAdapterTraffic: [],
            medianTrialPerAdapterTraffic: [],
            slowestTrialPerAdapterTraffic: [],
          },
          fourRequestBefore: {
            id: "regression:4req_rr",
            label: "4-Request Regression (Round-Robin)",
            kind: "regression_legacy",
            policy: "round_robin",
            mbps: 13.8,
            minMbps: 13.8,
            maxMbps: 13.8,
            stdDevMbps: 0,
            trialMbps: [13.8],
            medianTrialIndex: 0,
            slowestTrialIndex: 0,
            trials: [],
            bytesDownloaded: 8_388_608,
            elapsedMs: 4863,
            succeededRequests: 4,
            failedRequests: 0,
            incompleteRequests: 0,
            totalRequests: 4,
            concurrency: 4,
            repeats: 1,
            observedEgressIps: ["106.219.169.6", "152.59.172.85"],
            status: "passed",
            isSlow: false,
            error: null,
            perAdapterTraffic: [],
            medianTrialPerAdapterTraffic: [],
            slowestTrialPerAdapterTraffic: [],
          },
          fourRequestAfter: {
            id: "regression:4req_adaptive",
            label: "4-Request Regression (Adaptive)",
            kind: "regression_adaptive",
            policy: "adaptive",
            mbps: 27.9,
            minMbps: 27.9,
            maxMbps: 27.9,
            stdDevMbps: 0,
            trialMbps: [27.9],
            medianTrialIndex: 0,
            slowestTrialIndex: 0,
            trials: [],
            bytesDownloaded: 8_388_608,
            elapsedMs: 2405,
            succeededRequests: 4,
            failedRequests: 0,
            incompleteRequests: 0,
            totalRequests: 4,
            concurrency: 4,
            repeats: 1,
            observedEgressIps: ["106.219.169.6", "152.59.172.85"],
            status: "passed",
            isSlow: false,
            error: null,
            perAdapterTraffic: [],
            medianTrialPerAdapterTraffic: [],
            slowestTrialPerAdapterTraffic: [],
          },
          fasterSingleLabel: "Wi-Fi only",
          fasterSingleMbps: 29.7,
          estimatedSumMbps: 36.1,
          pinnedSimultaneousMbps: 35.4,
          combinedMbps: 33.8,
          legacyCombinedMbps: 13.8,
          beforeAfterDeltaMbps: 20.0,
          beforeAfterGainPct: 144.9,
          speedDeltaMbps: 4.1,
          speedGainPct: 13.8,
          isSlowerThanBestSingle: false,
          egressIpAmbiguous: false,
          egressIpWarning: null,
          verdictLabel: "+13.8% vs fastest single link",
          verdictDetail: "Adaptive Mode A median (33.8 Mbps) outperformed Wi-Fi only (29.7 Mbps) (Legacy Round-Robin measured 13.8 Mbps, +144.9% improvement).",
          dualRunPerAdapterTraffic: [
            {
              pathId: "wan-wifi-10",
              interfaceId: WIFI_INTERFACE.id,
              interfaceName: "Wi-Fi",
              interfaceIndex: 10,
              localIp: "192.168.1.20",
              flows: 20,
              rxBytes: 5_290_000,
              txBytes: 12_000,
              totalBytes: 5_302_000,
              attributedPayloadBytes: 5_155_960,
              sharePct: 82.0,
              contributionMbps: 27.7,
              activeTransferMs: 1460,
              occupiedMs: 1480,
              idleGapMs: 5,
              idleGapWhileQueuedMs: 0,
              tailIdleMs: 5,
              avgConnectMs: 25,
              maxConnectMs: 50,
              maxFlowMs: 490,
              ipUnicastIfVerifiedFlows: 20,
            },
            {
              pathId: "wan-eth-15",
              interfaceId: USB_INTERFACE.id,
              interfaceName: "Ethernet 2",
              interfaceIndex: 15,
              localIp: "10.49.195.236",
              flows: 4,
              rxBytes: 1_160_000,
              txBytes: 3_000,
              totalBytes: 1_163_000,
              attributedPayloadBytes: 1_135_496,
              sharePct: 18.0,
              contributionMbps: 6.1,
              activeTransferMs: 1400,
              occupiedMs: 1450,
              idleGapMs: 35,
              idleGapWhileQueuedMs: 15,
              tailIdleMs: 20,
              avgConnectMs: 58,
              maxConnectMs: 95,
              maxFlowMs: 640,
              ipUnicastIfVerifiedFlows: 4,
            },
          ],
          totalPerAdapterTraffic: [],
        };
      case "run_mode_a_sustained_test":
        return {
          testedAtMs: Date.now(),
          serverUrl: "https://speed.cloudflare.com",
          durationSecs: 30,
          repeats: 3,
          concurrency: 8,
          bytesPerRequest: 524_288,
          adapters: [],
          adaptive: {
            policy: "adaptive",
            label: "Adaptive Mode A (30s sustained)",
            medianMbps: 51.2,
            minMbps: 48.0,
            maxMbps: 53.4,
            medianTrialIndex: 1,
            totalSecondsAtOrAbove50Mbps: 54,
            totalIntervals: 90,
            trials: [
              {
                trialIndex: 1,
                policy: "adaptive",
                durationSecs: 30,
                mbps: 48.0,
                verifiedWindowBytes: 180_000_000,
                totalVerifiedBytes: 182_000_000,
                succeededRequests: 344,
                failedRequests: 0,
                incompleteRequests: 0,
                totalRequests: 344,
                oneSecondMbps: Array(30).fill(48.0),
                secondsAtOrAbove50Mbps: 12,
                observedEgressIps: ["106.219.169.6", "152.59.175.254"],
                firstError: null,
                perAdapter: [
                  {
                    pathId: "wan-wifi-10",
                    interfaceId: WIFI_INTERFACE.id,
                    interfaceName: "Wi-Fi",
                    interfaceIndex: 10,
                    localIp: "192.168.1.20",
                    flows: 260,
                    rxBytes: 140_000_000,
                    txBytes: 100_000,
                    totalBytes: 140_100_000,
                    attributedPayloadBytes: 138_750_000,
                    sharePct: 77.1,
                    contributionMbps: 37.0,
                    activeTransferMs: 29900,
                    occupiedMs: 29950,
                    idleGapMs: 50,
                    idleGapWhileQueuedMs: 0,
                    tailIdleMs: 50,
                    avgConnectMs: 25,
                    maxConnectMs: 50,
                    maxFlowMs: 400,
                    ipUnicastIfVerifiedFlows: 260,
                  },
                  {
                    pathId: "wan-eth-15",
                    interfaceId: USB_INTERFACE.id,
                    interfaceName: "Ethernet 2",
                    interfaceIndex: 15,
                    localIp: "10.49.195.236",
                    flows: 84,
                    rxBytes: 42_000_000,
                    txBytes: 40_000,
                    totalBytes: 42_040_000,
                    attributedPayloadBytes: 41_250_000,
                    sharePct: 22.9,
                    contributionMbps: 11.0,
                    activeTransferMs: 29800,
                    occupiedMs: 29900,
                    idleGapMs: 100,
                    idleGapWhileQueuedMs: 0,
                    tailIdleMs: 100,
                    avgConnectMs: 65,
                    maxConnectMs: 120,
                    maxFlowMs: 900,
                    ipUnicastIfVerifiedFlows: 84,
                  },
                ],
              },
              {
                trialIndex: 2,
                policy: "adaptive",
                durationSecs: 30,
                mbps: 51.2,
                verifiedWindowBytes: 192_000_000,
                totalVerifiedBytes: 194_000_000,
                succeededRequests: 366,
                failedRequests: 0,
                incompleteRequests: 0,
                totalRequests: 366,
                oneSecondMbps: Array(30).fill(51.2),
                secondsAtOrAbove50Mbps: 22,
                observedEgressIps: ["106.219.169.6", "152.59.175.254"],
                firstError: null,
                perAdapter: [
                  {
                    pathId: "wan-wifi-10",
                    interfaceId: WIFI_INTERFACE.id,
                    interfaceName: "Wi-Fi",
                    interfaceIndex: 10,
                    localIp: "192.168.1.20",
                    flows: 280,
                    rxBytes: 148_000_000,
                    txBytes: 110_000,
                    totalBytes: 148_110_000,
                    attributedPayloadBytes: 146_625_000,
                    sharePct: 76.4,
                    contributionMbps: 39.1,
                    activeTransferMs: 29950,
                    occupiedMs: 29980,
                    idleGapMs: 20,
                    idleGapWhileQueuedMs: 0,
                    tailIdleMs: 20,
                    avgConnectMs: 24,
                    maxConnectMs: 48,
                    maxFlowMs: 390,
                    ipUnicastIfVerifiedFlows: 280,
                  },
                  {
                    pathId: "wan-eth-15",
                    interfaceId: USB_INTERFACE.id,
                    interfaceName: "Ethernet 2",
                    interfaceIndex: 15,
                    localIp: "10.49.195.236",
                    flows: 86,
                    rxBytes: 46_000_000,
                    txBytes: 42_000,
                    totalBytes: 46_042_000,
                    attributedPayloadBytes: 45_375_000,
                    sharePct: 23.6,
                    contributionMbps: 12.1,
                    activeTransferMs: 29850,
                    occupiedMs: 29940,
                    idleGapMs: 60,
                    idleGapWhileQueuedMs: 0,
                    tailIdleMs: 60,
                    avgConnectMs: 60,
                    maxConnectMs: 115,
                    maxFlowMs: 850,
                    ipUnicastIfVerifiedFlows: 86,
                  },
                ],
              },
            ],
            medianTrialPerAdapter: [
              {
                pathId: "wan-wifi-10",
                interfaceId: WIFI_INTERFACE.id,
                interfaceName: "Wi-Fi",
                interfaceIndex: 10,
                localIp: "192.168.1.20",
                flows: 280,
                rxBytes: 148_000_000,
                txBytes: 110_000,
                totalBytes: 148_110_000,
                attributedPayloadBytes: 146_625_000,
                sharePct: 76.4,
                contributionMbps: 39.1,
                activeTransferMs: 29950,
                occupiedMs: 29980,
                idleGapMs: 20,
                idleGapWhileQueuedMs: 0,
                tailIdleMs: 20,
                avgConnectMs: 24,
                maxConnectMs: 48,
                maxFlowMs: 390,
                ipUnicastIfVerifiedFlows: 280,
              },
              {
                pathId: "wan-eth-15",
                interfaceId: USB_INTERFACE.id,
                interfaceName: "Ethernet 2",
                interfaceIndex: 15,
                localIp: "10.49.195.236",
                flows: 86,
                rxBytes: 46_000_000,
                txBytes: 42_000,
                totalBytes: 46_042_000,
                attributedPayloadBytes: 45_375_000,
                sharePct: 23.6,
                contributionMbps: 12.1,
                activeTransferMs: 29850,
                occupiedMs: 29940,
                idleGapMs: 60,
                idleGapWhileQueuedMs: 0,
                tailIdleMs: 60,
                avgConnectMs: 60,
                maxConnectMs: 115,
                maxFlowMs: 850,
                ipUnicastIfVerifiedFlows: 86,
              },
            ],
          },
          pinnedSimultaneous: {
            policy: "pinned_simultaneous",
            label: "Pinned Simultaneous Reference (30s sustained)",
            medianMbps: 50.8,
            minMbps: 49.1,
            maxMbps: 52.0,
            medianTrialIndex: 0,
            totalSecondsAtOrAbove50Mbps: 48,
            totalIntervals: 90,
            trials: [],
            medianTrialPerAdapter: [],
          },
          totalMobileDataBytes: 185_000_000,
          egressIpAmbiguous: false,
          egressIpWarning: null,
        };
      default:
        throw new Error(`Unexpected mock command: ${command}`);
    }
  });
}

describe("Internet Bonding — Reference State, State Machine, App Traffic & Relay Modes", () => {
  it("renders reference state (Wi-Fi untested, Ethernet disconnected, proxy stopped) cleanly and hides ambiguous speed readings", async () => {
    enterNativeRuntime();
    setupMockResponses({
      // Ambiguous speed test (matched only by IP, interfaceId: null) must stay hidden
      get_speed_test_history: [
        {
          id: "st-ambiguous",
          serverUrl: "https://speed.cloudflare.com",
          serverName: "Cloudflare",
          interfaceId: null,
          interfaceLocalIp: "192.168.1.20",
          downloadMbps: 10.8,
          uploadMbps: 5.2,
          pingMs: 20,
          jitterMs: 2,
          lossPct: 0,
          durationMs: 3000,
          startedAt: "2026-12-01T10:00:00Z",
          completedAt: "2026-12-01T10:00:05Z",
        },
      ],
    });

    render(<InternetBondingPage />);

    await waitFor(() => {
      expect(screen.getByText("1 of 2 connected · Test pending")).toBeInTheDocument();
    });

    // Mode explanation & distinct mode switch
    expect(screen.getByText(/Local load balancing distributes new app connections across eligible links/i)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Local load balancing/i })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Relay bonding/i })).toBeInTheDocument();

    // Connections facts
    const connections = screen.getByRole("region", { name: /Connections/i });
    expect(within(connections).getByText("Wi-Fi")).toBeInTheDocument();
    expect(within(connections).getByText("Connected")).toBeInTheDocument();
    expect(within(connections).getByText("Not tested")).toBeInTheDocument();
    expect(within(connections).getByText("Ethernet")).toBeInTheDocument();
    expect(within(connections).getByText("Disconnected")).toBeInTheDocument();
    expect(within(connections).getAllByText("Unavailable").length).toBeGreaterThanOrEqual(2); // Link speed + Internet test
    expect(within(connections).getByText("Adapter disconnected.")).toBeInTheDocument();

    // Never display ambiguous "Measured: 10.8 Mbps" or unconfirmed "Last speed test"
    expect(screen.queryByText(/Measured:/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/Last speed test/i)).not.toBeInTheDocument();

    // One visually primary action (Test connections); Start proxy is secondary; compact Proxy stopped
    const testBtn = screen.getByRole("button", { name: /^Test connections$/i });
    const startBtn = screen.getByRole("button", { name: /^Start proxy$/i });
    expect(testBtn.className).toContain("from-[#2563EB]");
    expect(startBtn.className).not.toContain("from-[#2563EB]");
    expect(screen.getByText(/^Proxy stopped$/i)).toBeInTheDocument();
    expect(screen.queryByRole("img", { name: /Throughput graph/i })).not.toBeInTheDocument();
    expect(screen.queryByText(/^Upload$/i)).not.toBeInTheDocument();
  });

  it("displays confirmed Last speed test with timestamp when adapterId and timestamp match", async () => {
    enterNativeRuntime();
    setupMockResponses({
      get_speed_test_history: [
        {
          id: "st-confirmed",
          serverUrl: "https://speed.cloudflare.com",
          serverName: "Cloudflare",
          interfaceId: "adapter-wifi-guid",
          interfaceLocalIp: "192.168.1.20",
          downloadMbps: 42.6,
          uploadMbps: 12.1,
          pingMs: 18,
          jitterMs: 1.5,
          lossPct: 0,
          durationMs: 3000,
          startedAt: "2026-12-01T10:00:00Z",
          completedAt: "2026-12-01T10:00:05Z",
        },
      ],
    });

    render(<InternetBondingPage />);

    await waitFor(() => {
      expect(screen.getByText(/Last speed test:/i)).toBeInTheDocument();
      expect(screen.getByText(/42\.6 Mbps/i)).toBeInTheDocument();
    });
  });

  it("transitions primary action across Testing…, Passed (promotes Start proxy), Failed, and link disconnect", async () => {
    enterNativeRuntime();
    let currentInterfaces = [WIFI_INTERFACE, USB_INTERFACE];
    let resolveTest!: (v: unknown) => void;
    let testCalls = 0;

    setupMockResponses({
      list_network_interfaces: () => currentInterfaces,
      list_wan_paths: () => MOCK_WAN_PATHS,
      test_wan_paths: () => {
        testCalls += 1;
        return new Promise((resolve) => {
          resolveTest = resolve;
        });
      },
    });

    const user = userEvent.setup();
    render(<InternetBondingPage />);

    await waitFor(() => {
      expect(screen.getByText("2 of 2 connected · Test pending")).toBeInTheDocument();
    });

    // Click Test connections -> Testing… prevents duplicate submission
    const testBtn = screen.getByRole("button", { name: /^Test connections$/i });
    await user.click(testBtn);
    await waitFor(() => {
      const testingBtns = screen.getAllByRole("button", { name: /^Testing…$/i });
      expect(testingBtns.length).toBeGreaterThanOrEqual(1);
      expect(testingBtns[0]).toHaveAttribute("aria-disabled", "true");
      expect(screen.getAllByText("Testing…").length).toBeGreaterThanOrEqual(2);
    });
    expect(testCalls).toBe(1);

    // Resolve mixed Pass (Wi-Fi) + Fail (Ethernet 2)
    resolveTest([
      {
        pathId: "wan-wifi-aabbccddeeff",
        interfaceId: "adapter-wifi-guid",
        interfaceName: "Wi-Fi",
        interfaceIndex: 10,
        localIp: "192.168.1.20",
        target: "1.1.1.1:53",
        status: "passed",
        rttMs: 22.1,
        ipUnicastIfVerified: true,
        reason: null,
        testedAtMs: Date.now(),
      },
      {
        pathId: "wan-eth-001122334455",
        interfaceId: "adapter-eth-guid",
        interfaceName: "Ethernet 2",
        interfaceIndex: 15,
        localIp: "10.49.195.236",
        target: "1.1.1.1:53",
        status: "failed",
        rttMs: null,
        ipUnicastIfVerified: false,
        reason: "TCP connect timed out after 2000ms",
        testedAtMs: Date.now(),
      },
    ]);

    await waitFor(() => {
      expect(screen.getByText("2 of 2 connected · 1 passed, 1 failed")).toBeInTheDocument();
      expect(screen.getByText(/Passed \(22 ms\)/i)).toBeInTheDocument();
      expect(screen.getByText(/Reached 1\.1\.1\.1:53/i)).toBeInTheDocument();
      expect(screen.getByText("Failed")).toBeInTheDocument();
      // Passed link available -> Start proxy is promoted to primary; Retest connections is secondary
      expect(screen.getByRole("button", { name: /^Start proxy$/i }).className).toContain("from-[#2563EB]");
      expect(screen.getByRole("button", { name: /^Retest connections$/i }).className).not.toContain("from-[#2563EB]");
    });

    // Disconnect Wi-Fi -> Passed becomes Unavailable ("Adapter disconnected."); Ethernet 2 Failed preserved
    currentInterfaces = [{ ...WIFI_INTERFACE, isUp: false, ipv4Addresses: [] }, USB_INTERFACE];
    await user.click(screen.getByRole("button", { name: /^Refresh adapters$/i }));
    await waitFor(() => {
      expect(screen.queryByText(/Reached 1\.1\.1\.1:53/i)).not.toBeInTheDocument();
      expect(screen.getByText("Adapter disconnected.")).toBeInTheDocument();
      expect(screen.getByText("Failed")).toBeInTheDocument();
      // Zero passed links now -> Retest connections becomes primary; Start proxy still eligible secondary
      expect(screen.getByRole("button", { name: /^Retest connections$/i }).className).toContain("from-[#2563EB]");
      expect(screen.getByRole("button", { name: /^Start proxy$/i })).toHaveAttribute("aria-disabled", "false");
    });

    // Disconnect Ethernet 2 too -> 0 connected -> Refresh adapters promoted primary & Start proxy disabled
    currentInterfaces = [
      { ...WIFI_INTERFACE, isUp: false, ipv4Addresses: [] },
      { ...USB_INTERFACE, isUp: false, ipv4Addresses: [] },
    ];
    await user.click(screen.getByRole("button", { name: /^Refresh adapters$/i }));
    await waitFor(() => {
      expect(screen.getByText("0 of 2 connected · Connection needed")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: /^Refresh adapters$/i }).className).toContain("from-[#2563EB]");
      expect(screen.getByRole("button", { name: /^Start proxy$/i })).toHaveAttribute("aria-disabled", "true");
    });
  });

  it("handles proxy start pending, start failure, running idle, multi-link active traffic, idle-after-traffic retention, and setup copy", async () => {
    enterNativeRuntime();
    let proxyPhase: "stopped" | "zero" | "active" | "idle_after" = "stopped";
    let shouldFailStart = true;
    let resolveStart!: (v: unknown) => void;

    setupMockResponses({
      list_network_interfaces: () => [WIFI_INTERFACE, USB_INTERFACE],
      list_wan_paths: () => MOCK_WAN_PATHS,
      get_local_proxy_status: () => {
        if (proxyPhase === "stopped") return MOCK_PROXY_STOPPED;
        if (proxyPhase === "zero") return MOCK_PROXY_RUNNING_ZERO;
        if (proxyPhase === "active") return MOCK_PROXY_RUNNING_ACTIVE;
        return MOCK_PROXY_RUNNING_IDLE_AFTER;
      },
      start_local_proxy: () => {
        if (shouldFailStart) {
          return Promise.reject(new Error("Port 10808 is already in use."));
        }
        return new Promise((resolve) => {
          resolveStart = resolve;
        });
      },
      stop_local_proxy: () => {
        proxyPhase = "stopped";
        return null;
      },
    });

    const user = userEvent.setup();
    render(<InternetBondingPage />);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^Start proxy$/i })).toBeInTheDocument();
    });

    // Start failure keeps physical link Connected and reports error cleanly
    await user.click(screen.getByRole("button", { name: /^Start proxy$/i }));
    await waitFor(() => {
      expect(screen.getByText("Proxy error")).toBeInTheDocument();
      expect(screen.getAllByText(/Port 10808 is already in use/i).length).toBeGreaterThan(0);
      expect(screen.getAllByText("Connected").length).toBe(2);
    });

    // Start pending -> shows Starting proxy… before confirmed running
    shouldFailStart = false;
    await user.click(screen.getByRole("button", { name: /^Start proxy$/i }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^Starting proxy…$/i })).toBeInTheDocument();
    });

    // Confirm running with zero traffic -> Waiting for app traffic & promotes Set up an app primary
    proxyPhase = "zero";
    resolveStart(MOCK_PROXY_RUNNING_ZERO);
    await waitFor(() => {
      expect(screen.getByText(/Proxy running · Waiting for app traffic/i)).toBeInTheDocument();
      expect(screen.getByText(/waiting once app traffic starts|2 connected links eligible/i)).toBeInTheDocument();
      expect(screen.getByRole("button", { name: /^Set up an app$/i }).className).toContain("from-[#2563EB]");
    });

    // Setup opens & copy buttons work
    await user.click(screen.getByRole("button", { name: /^Set up an app$/i }));
    await waitFor(() => {
      expect(screen.getByText(/SOCKS5 Protocol/i)).toBeInTheDocument();
      expect(screen.getByRole("button", { name: /Copy SOCKS5 endpoint/i })).toBeInTheDocument();
    });
    await user.click(screen.getByRole("button", { name: /Copy SOCKS5 endpoint/i }));
    await waitFor(() => {
      expect(screen.getByText(/Copied SOCKS5 endpoint/i)).toBeInTheDocument();
    });

    // Observed traffic on 2 paths
    proxyPhase = "active";
    await user.click(screen.getByRole("button", { name: /^Refresh adapters$/i }));
    await waitFor(() => {
      expect(screen.getByText(/Proxy running · 2 active/i)).toBeInTheDocument();
      expect(screen.getByText(/Traffic observed on 2 links this session/i)).toBeInTheDocument();
      expect(screen.getByRole("img", { name: /throughput history/i })).toBeInTheDocument();
    });

    // Return to 0 active flows -> Waiting for app traffic + retains session totals
    proxyPhase = "idle_after";
    await user.click(screen.getByRole("button", { name: /^Refresh adapters$/i }));
    await waitFor(() => {
      expect(screen.getByText(/Proxy running · Idle/i)).toBeInTheDocument();
      expect(screen.getByText(/Retained session totals: 14 flows/i)).toBeInTheDocument();
    });

    // Stop proxy -> back to compact Proxy stopped
    await user.click(screen.getByRole("button", { name: /^Stop proxy$/i }));
    await waitFor(() => {
      expect(screen.getByText(/^Proxy stopped$/i)).toBeInTheDocument();
      expect(screen.queryByRole("img", { name: /throughput history/i })).not.toBeInTheDocument();
    });
  });

  it("switches to Relay bonding and back, showing Configure/Connect relay only when valid", async () => {
    enterNativeRuntime();
    let modeBState: BackendBondingStatus = { ...MOCK_BONDING_IDLE };

    setupMockResponses({
      list_network_interfaces: () => [WIFI_INTERFACE, USB_INTERFACE],
      list_wan_paths: () => MOCK_WAN_PATHS,
      get_bonding_status: () => modeBState,
      start_bonding: () => {
        modeBState = {
          ...MOCK_BONDING_IDLE,
          state: "CONNECTING",
          relayEndpoint: "198.51.100.1:51820",
        };
        return modeBState;
      },
      stop_bonding: () => {
        modeBState = { ...MOCK_BONDING_IDLE };
        return modeBState;
      },
    });

    const user = userEvent.setup();
    render(<InternetBondingPage />);

    await waitFor(() => {
      expect(screen.getByRole("button", { name: /Relay bonding/i })).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Relay bonding/i }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /Configure relay/i })).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: /Connect relay/i })).not.toBeInTheDocument();
    });

    await user.type(screen.getByLabelText(/Relay Host:Port/i), "198.51.100.1:51820");
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /Connect relay/i })).toBeInTheDocument();
    });

    await user.click(screen.getByRole("button", { name: /Connect relay/i }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^Cancel$/i })).toBeInTheDocument();
      expect(screen.queryByRole("button", { name: /Configure relay/i })).not.toBeInTheDocument();
    });

    modeBState = { ...MOCK_BONDING_CONNECTED };
    await user.click(screen.getByRole("button", { name: /^Refresh adapters$/i }));
    await waitFor(() => {
      expect(screen.getByRole("button", { name: /^Disconnect$/i })).toBeInTheDocument();
    });

    // Switch back to Local load balancing
    await user.click(screen.getByRole("button", { name: /Local load balancing/i }));
    await waitFor(() => {
      expect(screen.getByRole("region", { name: /App traffic/i })).toBeInTheDocument();
    });
  });

  it("clarifies sidebar Core online wording without claiming WAN tests passed", () => {
    resetSystemStore();
    useSystemStore.setState({
      foundation: { product: "MultiNet CyberShield AI", version: "0.1.0", phase: "Phase 1", note: "ok" },
      database: { db_file: "app.db", migrations_applied: 3, latest_version: 3, foreign_keys_enabled: true },
      loading: false,
      error: null,
    });

    render(<ApplicationSidebar />);

    expect(screen.getAllByText("Core online").length).toBeGreaterThanOrEqual(1);
    expect(screen.getByText("Local runtime and DB ready")).toBeInTheDocument();
    expect(screen.queryByText(/All systems operational/i)).not.toBeInTheDocument();
    expect(screen.queryByText(/No issues detected/i)).not.toBeInTheDocument();
  });

  it("runs one-click Mode A comparison showing single vs combined speeds, slow warning, per-adapter traffic, and separated link rate / live throughput labels", async () => {
    enterNativeRuntime();
    setupMockResponses({
      list_network_interfaces: [WIFI_INTERFACE, USB_INTERFACE],
      list_wan_paths: [MOCK_WAN_PATHS[1], MOCK_WAN_PATHS[0]],
    });

    const user = userEvent.setup();
    render(<InternetBondingPage />);

    const connections = await screen.findByRole("region", { name: /Connections/i });
    expect(within(connections).getAllByText(/Link rate \(hardware\):/i).length).toBe(2);
    expect(within(connections).getAllByText(/local link, not Internet speed/i).length).toBe(2);

    const cmpSection = screen.getByRole("region", { name: /Mode A speed comparison/i });
    const runBtn = within(cmpSection).getByRole("button", { name: /Run Mode A speed test/i });
    await user.click(runBtn);

    await waitFor(() => {
      expect(within(cmpSection).getByText("Wi-Fi only")).toBeInTheDocument();
      expect(within(cmpSection).getByText("Ethernet 2 only")).toBeInTheDocument();
      expect(within(cmpSection).getByText("Both links (After: Adaptive Mode A)")).toBeInTheDocument();
    });

    expect(within(cmpSection).getByText("29.7")).toBeInTheDocument();
    expect(within(cmpSection).getByText("6.4")).toBeInTheDocument();
    expect(within(cmpSection).getByText("33.8")).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Estimated sum: 36\.1 Mbps/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Net gain vs Wi-Fi only: \+4\.1 Mbps \(\+13\.8%\)/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Dual-run downloaded payload & contribution per adapter/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Wi-Fi 27\.7 Mbps \+ Ethernet 2 6\.1 Mbps = Combined 33\.8 Mbps/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Pinned simultaneous reference/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Dual-link contribution: 27\.7 Mbps \(82\.0%\)/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Dual-link contribution: 6\.1 Mbps \(18\.0%\)/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Individual dual-WAN trials/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Trial 1: 32\.5 Mbps/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Trial 2: 33\.8 Mbps/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/20 flows/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/4 flows/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Scheduler before vs after/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/4-request regression check/i)).toBeInTheDocument();

    const sustainedBtn = within(cmpSection).getByRole("button", { name: /Run 30s sustained test/i });
    await user.click(sustainedBtn);
    await waitFor(() => {
      expect(within(cmpSection).getByText(/Sustained throughput \(30s × 3 trials/i)).toBeInTheDocument();
    });
    expect(within(cmpSection).getByText(/Wi-Fi 39\.1 Mbps \+ Ethernet 2 12\.1 Mbps = Combined 51\.2 Mbps/i)).toBeInTheDocument();
    expect(within(cmpSection).getByText(/Pinned simultaneous \(30s ref\)/i)).toBeInTheDocument();
  });
});
