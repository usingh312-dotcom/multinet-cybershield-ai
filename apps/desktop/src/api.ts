import { invoke, isTauri } from "@tauri-apps/api/core";

// ---------------------------------------------------------------------------
// Native bridge
//
// The application runs in two very different hosts:
//
//   1. The Tauri desktop runtime (WebView2) — the real product. Native
//      commands are reachable through the imported `invoke`.
//   2. A plain browser pointed at the Vite dev server — a developer preview.
//      There is no IPC channel here, so every native command must be refused
//      *before* it is dispatched.
//
// `isTauri()` is the supported Tauri 2 runtime probe. The project does not
// enable `withGlobalTauri`, so `window.__TAURI__` is intentionally absent and
// must never be used.
// ---------------------------------------------------------------------------

export type NativeRuntime = {
  /** True when the frontend is hosted inside the Tauri desktop runtime. */
  isTauri: boolean;
  /** Human readable explanation shown in browser-preview mode. */
  previewMessage: string;
};

export const BROWSER_PREVIEW_MESSAGE =
  "Browser preview: the native MultiNet bridge is unavailable, so live network, traffic and speed-test data cannot be read. Run the desktop application (npm run tauri:dev) to query the real Rust backend.";

/**
 * Probe the host runtime. Safe to call repeatedly and outside React.
 */
export function detectNativeRuntime(): NativeRuntime {
  let native = false;
  try {
    native = isTauri();
  } catch {
    native = false;
  }
  return {
    isTauri: native,
    previewMessage: native ? "" : BROWSER_PREVIEW_MESSAGE
  };
}

/** True when running inside the Tauri desktop runtime. */
export function isNativeRuntime(): boolean {
  return detectNativeRuntime().isTauri;
}

/**
 * Error raised when a native command cannot be dispatched or fails.
 *
 * The command name and the underlying reason are always preserved so the UI
 * can report exactly which bridge call failed — a failed command is never
 * silently replaced with fallback data.
 */
export class NativeCommandError extends Error {
  readonly command: string;
  readonly reason: string;
  readonly isRuntimeUnavailable: boolean;
  /** The structured error code the backend reported, when it reported one. */
  readonly code: string | null;
  /** True when the backend marked the failure as retryable. */
  readonly retryable: boolean;

  constructor(
    command: string,
    reason: string,
    isRuntimeUnavailable = false,
    code: string | null = null,
    retryable = false
  ) {
    super(`Native command "${command}" failed: ${reason}`);
    this.name = "NativeCommandError";
    this.command = command;
    this.reason = reason;
    this.isRuntimeUnavailable = isRuntimeUnavailable;
    this.code = code;
    this.retryable = retryable;
  }
}

/** Reads the structured `IpcError` payload a Tauri command rejects with. */
function structuredError(error: unknown): { code: string; message: string; retryable: boolean } | null {
  if (typeof error !== "object" || error === null) return null;
  const candidate = error as Record<string, unknown>;
  if (typeof candidate.code !== "string" || typeof candidate.message !== "string") return null;
  return {
    code: candidate.code,
    message: candidate.message,
    retryable: candidate.retryable === true
  };
}

function describeUnknown(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  const structured = structuredError(error);
  if (structured) return structured.message;
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

/**
 * Dispatch a native command with the runtime guard applied.
 *
 * - Refuses to dispatch when the host is not the Tauri runtime.
 * - Captures the exact IPC error and the command name on failure.
 * - Never returns fallback data on failure.
 */
export async function invokeNative<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isNativeRuntime()) {
    throw new NativeCommandError(command, BROWSER_PREVIEW_MESSAGE, true);
  }
  try {
    return await invoke<T>(command, args);
  } catch (error) {
    const structured = structuredError(error);
    throw new NativeCommandError(
      command,
      describeUnknown(error),
      false,
      structured?.code ?? null,
      structured?.retryable ?? false
    );
  }
}

export type FoundationStatus = {
  product: string;
  version: string;
  phase: string;
  note: string;
};

export type DatabaseStatus = {
  db_file: string;
  migrations_applied: number;
  latest_version: number | null;
  foreign_keys_enabled: boolean;
};

export async function getFoundationStatus(): Promise<FoundationStatus> {
  return invokeNative<FoundationStatus>("get_foundation_status");
}

export async function getDatabaseStatus(): Promise<DatabaseStatus> {
  return invokeNative<DatabaseStatus>("get_database_status");
}

// Day 10 contracts — applied to NEW commands only. Rejections carry the
// structured IpcError payload (Tauri serializes the Rust error as the
// rejection reason). Empty result arrays are valid, truthful results:
// the backend returns real rows only and never synthesizes records.

export type IpcError = {
  code: string;
  message: string;
  retryable: boolean;
};

export type BackendIncidentRecord = {
  id: string;
  title: string;
  severity: string;
  category: string | null;
  source: string | null;
  createdAt: string;
  assignedTo: string | null;
  status: string;
};

export type BackendSecurityEvent = {
  id: string;
  source: string;
  severity: string;
  category: string | null;
  summary: string;
  occurredAt: string;
  ingestedAt: string;
};

export async function getIncidents(): Promise<BackendIncidentRecord[]> {
  return invokeNative<BackendIncidentRecord[]>("get_incidents");
}

export async function getSecurityEvents(): Promise<BackendSecurityEvent[]> {
  return invokeNative<BackendSecurityEvent[]>("get_security_events");
}

// ---------------------------------------------------------------------------
// Diagnostics contracts
//
// Every type below mirrors the Rust DTOs in
// `apps/desktop/src-tauri/src/diagnostics.rs` exactly. All of those DTOs use
// `#[serde(rename_all = "camelCase")]`, so the wire format is camelCase.
// ---------------------------------------------------------------------------

export type MeteredSource = "os_flag" | "user_override" | "unknown";

/** `diagnostics::InterfaceDto` */
export type BackendInterface = {
  id: string;
  name: string;
  description: string;
  kind: string;
  friendlyName?: string;
  isMetered?: boolean;
  meteredSource?: MeteredSource;
  osMetered?: boolean | null;
  userMeteredOverride?: boolean | null;
  meteredDefault?: boolean;
  wifiSsid?: string | null;
  wifiBand?: string | null;
  wifiChannel?: number | null;
  interfaceIndex: number;
  isUp: boolean;
  isPhysical: boolean;
  ipv4Addresses: string[];
  ipv6Addresses: string[];
  macAddress: string | null;
  mtu: number | null;
  linkSpeedBps: number | null;
  gateways?: string[];
  ipv4Metric?: number | null;
  isDefaultRoute?: boolean;
};

export type SelectedLinks = {
  primaryInterfaceId: string | null;
  secondaryInterfaceId: string | null;
};

export type ConnectionIndependenceResult = {
  status: "independent" | "shared" | "unavailable";
  differentProviders: boolean | null;
  message: string | null;
  checkedCount: number;
};

/** `diagnostics::TrafficInterfaceDto` */
export type BackendTrafficInterface = {
  interfaceId: string;
  interfaceIndex: number;
  name: string;
  description: string;
  kind: string;
  isPhysical: boolean;
  isUp: boolean;
  rxBps: number | null;
  txBps: number | null;
  sessionRxBytes: number;
  sessionTxBytes: number;
  totalRxBytes: number;
  totalTxBytes: number;
  counterReset: boolean;
};

/** `diagnostics::TrafficSnapshotDto` */
export type BackendTrafficSnapshot = {
  sampledAt: string;
  source: string;
  monitorActive: boolean;
  interfaces: BackendTrafficInterface[];
  physicalRxBps: number | null;
  physicalTxBps: number | null;
  sessionRxBytes: number;
  sessionTxBytes: number;
  totalRxBytes: number;
  totalTxBytes: number;
  peakCombinedBps: number;
};

/** `diagnostics::TrafficSampleDto` */
export type BackendTrafficSample = {
  interfaceId: string;
  interfaceIndex: number;
  rxRateBps: number | null;
  txRateBps: number | null;
  rxBytes: number;
  txBytes: number;
  counterReset: boolean;
  sampledAt: string;
};

/** `diagnostics::TrafficMonitorStatusDto` */
export type BackendTrafficMonitorStatus = {
  running: boolean;
  lastSampleAgeMs: number | null;
  source: string;
};

/** `diagnostics::SpeedTestProgress` (from the `speed-test` crate) */
export type BackendSpeedTestProgress = {
  stage:
    | "preparing"
    | "latency"
    | "download"
    | "upload"
    | "finalizing"
    | "complete"
    | "cancelled"
    | "failed";
  fraction: number;
  currentMbps: number | null;
  detail: string;
};

/** `speed_test::SpeedTestReport` */
export type BackendSpeedTestReport = {
  serverUrl: string;
  serverName: string;
  serverObservedClientIp: string;
  interfaceLocalIp: string | null;
  downloadMbps: number;
  uploadMbps: number;
  pingMs: number;
  jitterMs: number;
  lossPct: number;
  downloadBytes: number;
  uploadBytes: number;
  pingSamples: number;
  pingReceived: number;
  rttSamples: number[];
  durationMs: number;
  startedAt: string;
  completedAt: string;
};

/** `diagnostics::SpeedTestStatusDto` */
export type BackendSpeedTestStatus = {
  id: string;
  state: "running" | "completed" | "failed" | "cancelled";
  progress: BackendSpeedTestProgress | null;
  report: BackendSpeedTestReport | null;
  error: string | null;
  usageProfile?: UsageProfile;
};

/** `diagnostics::SpeedTestHistoryDto` */
export type BackendSpeedTestHistoryEntry = {
  id: string;
  serverUrl: string;
  serverName: string;
  interfaceId: string | null;
  interfaceLocalIp: string | null;
  downloadMbps: number;
  uploadMbps: number;
  pingMs: number;
  jitterMs: number;
  lossPct: number;
  durationMs: number;
  startedAt: string;
  completedAt: string;
  usageProfile?: UsageProfile;
};

/** `diagnostics::StartSpeedTestRequest` */
export type StartSpeedTestRequest = {
  serverUrl: string;
  interfaceId?: string | null;
  interfaceLocalIp?: string | null;
  downloadBytes: number;
  uploadBytes: number;
  pingSamples: number;
  timeoutSecs: number;
  allowSelfSignedLoopback?: boolean;
};

export async function listNetworkInterfaces(): Promise<BackendInterface[]> {
  return invokeNative<BackendInterface[]>("list_network_interfaces");
}

export async function getTrafficMonitorStatus(): Promise<BackendTrafficMonitorStatus> {
  return invokeNative<BackendTrafficMonitorStatus>("get_traffic_monitor_status");
}

export async function setTrafficMonitorRunning(running: boolean): Promise<BackendTrafficMonitorStatus> {
  return invokeNative<BackendTrafficMonitorStatus>("set_traffic_monitor_running", { running });
}

export async function getTrafficSnapshot(): Promise<BackendTrafficSnapshot> {
  return invokeNative<BackendTrafficSnapshot>("get_traffic_snapshot");
}

export async function getTrafficHistory(
  interfaceId: string | null,
  seconds: number
): Promise<BackendTrafficSample[]> {
  return invokeNative<BackendTrafficSample[]>("get_traffic_history", { interfaceId, seconds });
}

export async function startSpeedTest(request: StartSpeedTestRequest): Promise<string> {
  return invokeNative<string>("start_speed_test", { request });
}

export async function getSpeedTestStatus(id: string): Promise<BackendSpeedTestStatus> {
  return invokeNative<BackendSpeedTestStatus>("get_speed_test_status", { id });
}

export async function cancelSpeedTest(id: string): Promise<void> {
  return invokeNative<void>("cancel_speed_test", { id });
}

export async function getSpeedTestHistory(): Promise<BackendSpeedTestHistoryEntry[]> {
  return invokeNative<BackendSpeedTestHistoryEntry[]>("get_speed_test_history");
}

// ---------------------------------------------------------------------------
// Multi-WAN Bonding Contracts
// ---------------------------------------------------------------------------

export type BackendWanPath = {
  pathId: string;
  interfaceId: string;
  interfaceName: string;
  macAddress: string | null;
  kind: string;
  localIp: string;
  gatewayIp: string | null;
  mtu: number;
  state: string;
  available: boolean;
  rttMs: number;
  lossPct: number;
  jitterMs: number;
  estimatedBandwidthBps: number;
  lastHealthCheckMs: number;
  consecutiveFailures: number;
  lastError: string | null;
  txBytes: number;
  ackedBytes: number;
  adapterGuid: string;
  interfaceIndex: number;
  relayObservedIp: string | null;
  authenticated: boolean;
  relayReachable: boolean;
  isEligible: boolean;
  physicalLink: string;
  bondingState: string;
};

export type BackendFailoverEvent = {
  timestampMs: number;
  fromState: string;
  toState: string;
  triggerPathId: string | null;
  reason: string;
};

export type BackendBondingStatus = {
  state: string;
  sessionId: string | null;
  relayEndpoint: string | null;
  strategy: string;
  activePathsCount: number;
  authenticatedPathsCount: number;
  healthyPathsCount: number;
  totalTxBytes: number;
  totalRxBytes: number;
  aggregatedThroughputBps: number;
  uptimeSeconds: number;
  lastEvent: BackendFailoverEvent | null;
};

export type StartBondingOptions = {
  relayEndpoint?: string;
  strategy?: string;
  selectedPaths?: string[];
};

export async function getBondingStatus(): Promise<BackendBondingStatus> {
  return invokeNative<BackendBondingStatus>("get_bonding_status");
}

export async function listWanPaths(): Promise<BackendWanPath[]> {
  return invokeNative<BackendWanPath[]>("list_wan_paths");
}

export async function startBonding(options?: StartBondingOptions): Promise<BackendBondingStatus> {
  return invokeNative<BackendBondingStatus>("start_bonding", { request: options });
}

export async function stopBonding(): Promise<BackendBondingStatus> {
  return invokeNative<BackendBondingStatus>("stop_bonding");
}

export async function setBondingStrategy(strategy: string): Promise<void> {
  return invokeNative<void>("set_bonding_strategy", { strategy });
}

export async function setWanPathExcluded(pathId: string, excluded: boolean): Promise<BackendBondingStatus> {
  return invokeNative<BackendBondingStatus>("set_wan_path_excluded", { pathId, excluded });
}

// ---------------------------------------------------------------------------
// Direct Local Multi-WAN Proxy Contracts (Mode A)
// ---------------------------------------------------------------------------

export type FailoverRecord = {
  timestampMs: number;
  failedPathId: string;
  failedAdapterName: string;
  fallbackPathId: string;
  fallbackAdapterName: string;
  detectionLatencyMs: number;
  reason: string;
};

export type FlowDiagnosticRecord = {
  flowId: number;
  timestampMs: number;
  protocol: string;
  targetDest: string;
  resolvedIp?: string | null;
  selectedPathId?: string | null;
  selectedInterfaceName?: string | null;
  selectedIfIndex?: number | null;
  localIp?: string | null;
  socketBindResult: string;
  setsockoptResult?: string | null;
  getsockoptReadback?: number | null;
  rawOsError?: number | null;
  ioError?: string | null;
  connectLatencyMs: number;
  totalAttemptDurationMs: number;
  failoverAttempted: boolean;
  failoverOutcome?: string | null;
  success: boolean;
};

export type LocalProxyTelemetry = {
  isRunning: boolean;
  listenAddr: string;
  activeFlowsCount: number;
  totalFlowsCount: number;
  socks5FlowsCount: number;
  httpConnectFlowsCount: number;
  totalTxBytes: number;
  totalRxBytes: number;
  perPathActiveFlows: Record<string, number>;
  perPathTotalFlows: Record<string, number>;
  perPathTxBytes: Record<string, number>;
  perPathRxBytes: Record<string, number>;
  failoverEventsCount: number;
  lastFailoverEvent: FailoverRecord | null;
  p50FailoverLatencyMs: number;
  p95FailoverLatencyMs: number;
  p99FailoverLatencyMs: number;
  healthyPathsCount?: number;
  sampledAtMs?: number;
  recentFlowDiagnostics?: FlowDiagnosticRecord[];
  floorGuardForcedTotal?: number;
  floorGuardExploreTotal?: number;
  usageProfile?: UsageProfile;
  usageProfileHistory?: UsageProfileChangeRecord[];
  boostPaused?: boolean;
  boostPauseReason?: string | null;
  boostPauseRetryInSecs?: number | null;
  recentErrorRatePct?: number;
  phoneDailyUsedBytes?: number;
  phoneMonthlyUsedBytes?: number;
  phoneUsagePct?: number;
  phoneWarn80?: boolean;
  phoneBlocked100?: boolean;
  bypassRoutedFlows?: number;
  activeAffinityDomains?: number;
  streamingConnectRacesTotal?: number;
  streamingConnectRaceFallbackWins?: number;
  streamingWarmPoolHitsTotal?: number;
  streamingWarmPoolMissesTotal?: number;
  streamingWarmPoolSize?: number;
};

export type UsageProfile = "download" | "streaming";

export type UsageProfileChangeRecord = {
  timestampMs: number;
  fromProfile: UsageProfile;
  toProfile: UsageProfile;
};

export function formatUsageProfileLabel(profile?: UsageProfile | null): string {
  return profile === "streaming" ? "Streaming" : "Download";
}

export type WanPathTestStatus = "passed" | "failed" | "unavailable";

export type WanPathTestResult = {
  pathId: string;
  interfaceId: string;
  interfaceName: string;
  interfaceIndex: number;
  localIp: string;
  target: string;
  status: WanPathTestStatus;
  rttMs: number | null;
  ipUnicastIfVerified: boolean;
  reason: string | null;
  testedAtMs: number;
};

export type TestWanPathsOptions = {
  target?: string;
  interfaceIds?: string[];
  timeoutMs?: number;
};

export async function startLocalProxy(listenPort?: number): Promise<LocalProxyTelemetry> {
  return invokeNative<LocalProxyTelemetry>("start_local_proxy", { listenPort });
}

export type LocalProxySchedulingPolicy =
  | "adaptive"
  | "round_robin"
  | "balanced_equal_share";

export async function setLocalProxyPolicy(
  policy: LocalProxySchedulingPolicy,
): Promise<LocalProxySchedulingPolicy> {
  return invokeNative<LocalProxySchedulingPolicy>("set_local_proxy_policy", { policy });
}

/** Benchmark-only: clears scheduler throughput, peak, debt, and floor-guard counters. */
export async function resetLocalProxySchedulerState(): Promise<void> {
  return invokeNative<void>("reset_local_proxy_scheduler_state");
}

export async function getUsageProfile(): Promise<UsageProfile> {
  return invokeNative<UsageProfile>("get_usage_profile");
}

export async function setUsageProfile(profile: UsageProfile): Promise<UsageProfile> {
  return invokeNative<UsageProfile>("set_usage_profile", { profile });
}

export async function stopLocalProxy(): Promise<void> {
  return invokeNative<void>("stop_local_proxy");
}

export async function getLocalProxyStatus(): Promise<LocalProxyTelemetry> {
  return invokeNative<LocalProxyTelemetry>("get_local_proxy_status");
}

export async function testWanPaths(options?: TestWanPathsOptions): Promise<WanPathTestResult[]> {
  return invokeNative<WanPathTestResult[]>("test_wan_paths", { request: options });
}

export type RunModeAComparisonOptions = {
  serverUrl?: string;
  bytesPerStream?: number;
  streamsPerStage?: number;
  repeats?: number;
  sustainedRequests?: number;
  sustainedBytesPerRequest?: number;
  sustainedConcurrency?: number;
  runFourRequestRegression?: boolean;
  usageProfile?: UsageProfile;
};

export type ModeAComparisonAdapter = {
  pathId: string;
  interfaceId: string;
  interfaceName: string;
  interfaceIndex: number;
  localIp: string;
  kind: string;
  linkSpeedBps: number | null;
};

export type ModeAAdapterTraffic = {
  pathId: string;
  interfaceId: string;
  interfaceName: string;
  interfaceIndex: number;
  localIp: string;
  flows: number;
  rxBytes: number;
  txBytes: number;
  totalBytes: number;
  attributedPayloadBytes: number;
  sharePct: number;
  contributionMbps: number;
  activeTransferMs: number;
  occupiedMs: number;
  idleGapMs: number;
  idleGapWhileQueuedMs: number;
  tailIdleMs: number;
  avgConnectMs: number;
  maxConnectMs: number;
  maxFlowMs: number;
  ipUnicastIfVerifiedFlows: number;
};

export type ModeATrialTelemetry = {
  trialIndex: number;
  mbps: number;
  sharedWallMs: number;
  verifiedPayloadBytes: number;
  succeededRequests: number;
  failedRequests: number;
  incompleteRequests: number;
  lastDispatchOffsetMs: number;
  spanWindowMs: number;
  perAdapter: ModeAAdapterTraffic[];
};

export type ModeAComparisonStage = {
  id: string;
  label: string;
  kind: string;
  policy: string;
  mbps: number;
  minMbps: number;
  maxMbps: number;
  stdDevMbps: number;
  trialMbps: number[];
  medianTrialIndex: number;
  slowestTrialIndex: number;
  trials: ModeATrialTelemetry[];
  bytesDownloaded: number;
  elapsedMs: number;
  succeededRequests: number;
  failedRequests: number;
  incompleteRequests: number;
  totalRequests: number;
  concurrency: number;
  repeats: number;
  observedEgressIps: string[];
  status: "passed" | "partial" | "failed";
  isSlow: boolean;
  error: string | null;
  perAdapterTraffic: ModeAAdapterTraffic[];
  medianTrialPerAdapterTraffic: ModeAAdapterTraffic[];
  slowestTrialPerAdapterTraffic: ModeAAdapterTraffic[];
};

export type ModeAComparisonReport = {
  testedAtMs: number;
  serverUrl: string;
  bytesPerStream: number;
  streamsPerStage: number;
  repeats: number;
  sustainedRequests: number;
  sustainedBytesPerRequest: number;
  sustainedConcurrency: number;
  status: "passed" | "partial" | "single_link_only" | "failed";
  adapters: ModeAComparisonAdapter[];
  stages: ModeAComparisonStage[];
  pinnedSimultaneousStage: ModeAComparisonStage | null;
  legacyCombinedStage: ModeAComparisonStage | null;
  fourRequestBefore: ModeAComparisonStage | null;
  fourRequestAfter: ModeAComparisonStage | null;
  fasterSingleLabel: string | null;
  fasterSingleMbps: number | null;
  estimatedSumMbps: number | null;
  pinnedSimultaneousMbps: number | null;
  combinedMbps: number | null;
  legacyCombinedMbps: number | null;
  beforeAfterDeltaMbps: number | null;
  beforeAfterGainPct: number | null;
  speedDeltaMbps: number | null;
  speedGainPct: number | null;
  isSlowerThanBestSingle: boolean;
  egressIpAmbiguous: boolean;
  egressIpWarning: string | null;
  verdictLabel: string;
  verdictDetail: string;
  dualRunPerAdapterTraffic: ModeAAdapterTraffic[];
  totalPerAdapterTraffic: ModeAAdapterTraffic[];
  usageProfile?: UsageProfile;
};

export async function runModeAComparisonTest(
  options?: RunModeAComparisonOptions
): Promise<ModeAComparisonReport> {
  return invokeNative<ModeAComparisonReport>("run_mode_a_comparison_test", {
    request: options,
  });
}

export type RunModeASustainedOptions = {
  serverUrl?: string;
  durationSecs?: number;
  repeats?: number;
  concurrency?: number;
  bytesPerRequest?: number;
  maxRequestsPerTrial?: number;
};

export type ModeASustainedTrial = {
  trialIndex: number;
  policy: string;
  durationSecs: number;
  mbps: number;
  verifiedWindowBytes: number;
  totalVerifiedBytes: number;
  succeededRequests: number;
  failedRequests: number;
  incompleteRequests: number;
  totalRequests: number;
  oneSecondMbps: number[];
  secondsAtOrAbove50Mbps: number;
  observedEgressIps: string[];
  firstError: string | null;
  perAdapter: ModeAAdapterTraffic[];
};

export type ModeASustainedPolicySummary = {
  policy: string;
  label: string;
  medianMbps: number;
  minMbps: number;
  maxMbps: number;
  medianTrialIndex: number;
  totalSecondsAtOrAbove50Mbps: number;
  totalIntervals: number;
  trials: ModeASustainedTrial[];
  medianTrialPerAdapter: ModeAAdapterTraffic[];
};

export type ModeASustainedReport = {
  testedAtMs: number;
  serverUrl: string;
  durationSecs: number;
  repeats: number;
  concurrency: number;
  bytesPerRequest: number;
  adapters: ModeAComparisonAdapter[];
  adaptive: ModeASustainedPolicySummary;
  pinnedSimultaneous: ModeASustainedPolicySummary;
  totalMobileDataBytes: number;
  egressIpAmbiguous: boolean;
  egressIpWarning: string | null;
};

export async function runModeASustainedTest(
  options?: RunModeASustainedOptions
): Promise<ModeASustainedReport> {
  return invokeNative<ModeASustainedReport>("run_mode_a_sustained_test", {
    request: options,
  });
}

export type PairedPeer = {
  peerId: string;
  deviceName: string;
  pairedAtUnixMs: number;
  bandwidthQuotaMbps: number;
  isActive: boolean;
};

export type PeerShareStatus = {
  emergencyStopActive: boolean;
  activePairingCode: string | null;
  trustedPeers: PairedPeer[];
};

export async function getPeerShareStatus(): Promise<PeerShareStatus> {
  return invokeNative<PeerShareStatus>("get_peer_share_status");
}

export async function generatePeerPairingCode(ttlSeconds?: number): Promise<string> {
  return invokeNative<string>("generate_peer_pairing_code", { ttlSeconds });
}

export async function revokePeer(peerId: string): Promise<void> {
  return invokeNative<void>("revoke_peer", { peerId });
}

export async function setPeerEmergencyStop(stop: boolean): Promise<boolean> {
  return invokeNative<boolean>("set_peer_emergency_stop", { stop });
}

export type SystemProxyStatus = {
  applied: boolean;
  systemProxyEnabled: boolean;
  hasPendingBackup: boolean;
};

export type UserPreferences = {
  showAdvancedTools: boolean;
  language: "en" | "hi" | string;
};

export async function getSystemProxyStatus(): Promise<SystemProxyStatus> {
  return invokeNative<SystemProxyStatus>("get_system_proxy_status");
}

export async function setSystemProxyEnabled(enabled: boolean): Promise<SystemProxyStatus> {
  return invokeNative<SystemProxyStatus>("set_system_proxy_enabled", { enabled });
}

export async function getWindowsAutostart(): Promise<boolean> {
  return invokeNative<boolean>("get_windows_autostart");
}

export async function setWindowsAutostart(enabled: boolean): Promise<boolean> {
  return invokeNative<boolean>("set_windows_autostart", { enabled });
}

export async function getUserPreferences(): Promise<UserPreferences> {
  return invokeNative<UserPreferences>("get_user_preferences");
}

export async function setUserPreferences(preferences: UserPreferences): Promise<UserPreferences> {
  return invokeNative<UserPreferences>("set_user_preferences", { preferences });
}

export type AffinityMode = "off" | "smart" | "strict";

export type ReliabilitySettings = {
  safeSitesWifiOnly: boolean;
  customBypassDomains: string[];
  defaultBypassDomains: string[];
  affinityMode: AffinityMode;
  affinitySmartMaxFlows: number;
  affinityWindowSecs: number;
  phoneDailyLimitMib: number;
  phoneMonthlyLimitMib: number;
};

export type UpdateReliabilitySettingsRequest = {
  safeSitesWifiOnly: boolean;
  customBypassDomains: string[];
  affinityMode?: AffinityMode;
  affinitySmartMaxFlows?: number;
  affinityWindowSecs: number;
  phoneDailyLimitMib: number;
  phoneMonthlyLimitMib: number;
};

export type PersistedPhoneUsage = {
  dayKey: string;
  dailyBytes: number;
  monthKey: string;
  monthlyBytes: number;
};

export async function getReliabilitySettings(): Promise<ReliabilitySettings> {
  return invokeNative<ReliabilitySettings>("get_reliability_settings");
}

export async function setReliabilitySettings(
  settings: UpdateReliabilitySettingsRequest,
): Promise<ReliabilitySettings> {
  return invokeNative<ReliabilitySettings>("set_reliability_settings", { settings });
}

export async function resetPhoneDataUsage(
  resetDaily: boolean,
  resetMonthly: boolean,
): Promise<PersistedPhoneUsage> {
  return invokeNative<PersistedPhoneUsage>("reset_phone_data_usage", {
    resetDaily,
    resetMonthly,
  });
}

// =========================================================================
// NM-08.X1: Intelligent Multi-Link Download Manager Contracts
// =========================================================================

export type DownloadStatus =
  | "probing"
  | "queued"
  | "downloading"
  | "paused"
  | "waiting_for_network"
  | "waiting_for_budget"
  | "verifying"
  | "completed"
  | "failed"
  | "cancelled";

export type SegmentState = "pending" | "active" | "completed" | "failed";

export type LinkPolicy = "balanced" | "max_speed" | "save_phone_data";

export type DownloadProbeResult = {
  urlRedacted: string;
  finalUrlRedacted: string;
  fileName: string;
  fileExt: string | null;
  contentLength: number | null;
  rangeSupported: boolean;
  etag: string | null;
  lastModified: string | null;
  contentType: string | null;
  estimatedSegments: number;
  requiresOver1gbConfirm: boolean;
};

export type DownloadSegmentRecord = {
  downloadId: string;
  segmentIndex: number;
  startByte: number;
  endByte: number | null;
  downloadedBytes: number;
  state: SegmentState;
  assignedAdapter: string | null;
  retryCount: number;
  lastError: string | null;
  updatedAt: string;
};

export type DownloadRecord = {
  id: string;
  urlRedacted: string;
  finalUrlRedacted: string | null;
  fileName: string;
  fileExt: string | null;
  destDir: string;
  destPath: string;
  partPath: string;
  expectedSha256: string | null;
  verifiedSha256: string | null;
  totalBytes: number | null;
  downloadedBytes: number;
  wifiBytes: number;
  phoneBytes: number;
  wifiBps: number;
  phoneBps: number;
  activeWifiConnections: number;
  activePhoneConnections: number;
  rangeSupported: boolean;
  etag: string | null;
  lastModified: string | null;
  contentType: string | null;
  status: DownloadStatus;
  linkPolicy: LinkPolicy;
  segmentSizeBytes: number;
  maxConnectionsPerLink: number;
  speedLimitBps: number;
  allowPhoneOver1gb: boolean;
  errorCode: string | null;
  errorMessage: string | null;
  speedBps: number;
  etaSeconds: number | null;
  progressPct: number;
  segmentsTotal: number;
  segmentsCompleted: number;
  createdAt: string;
  startedAt: string | null;
  completedAt: string | null;
  updatedAt: string;
};

export type DownloadSpeedSample = {
  sampledAt: string;
  totalBps: number;
  wifiBps: number;
  phoneBps: number;
};

export type DownloadEventLog = {
  eventType: string;
  message: string;
  metadataJson: string | null;
  createdAt: string;
};

export type DownloadDetail = {
  download: DownloadRecord;
  segments: DownloadSegmentRecord[];
  recentSamples: DownloadSpeedSample[];
  recentEvents: DownloadEventLog[];
};

export type PhoneBudgetState = {
  dailyUsedBytes: number;
  monthlyUsedBytes: number;
  reservedBytes: number;
  dailyLimitMib: number;
  monthlyLimitMib: number;
  usagePct: number;
  warn80: boolean;
  blocked100: boolean;
  remainingBytes: number | null;
};

export type DownloadSummary = {
  activeCount: number;
  queuedCount: number;
  pausedCount: number;
  completedCount: number;
  failedCount: number;
  totalSpeedBps: number;
  wifiSpeedBps: number;
  phoneSpeedBps: number;
  primaryActiveFile: string | null;
  primaryActiveProgressPct: number | null;
  phoneBudget: PhoneBudgetState;
};

export type DownloadSettings = {
  defaultDir: string;
  defaultConnectionsPerLink: number;
  globalMaxConcurrentConnections: number;
  maxConcurrentDownloads: number;
  segmentSizeBytes: number;
  defaultLinkPolicy: LinkPolicy;
  speedLimitBps: number;
  phoneOver1gbConfirm: boolean;
  updatedAt: string;
};

export type UpdateDownloadSettingsRequest = {
  defaultDir?: string;
  defaultConnectionsPerLink?: number;
  globalMaxConcurrentConnections?: number;
  maxConcurrentDownloads?: number;
  segmentSizeBytes?: number;
  defaultLinkPolicy?: LinkPolicy;
  speedLimitBps?: number;
  phoneOver1gbConfirm?: boolean;
};

export type AddDownloadRequest = {
  url: string;
  destDir?: string;
  fileName?: string;
  expectedSha256?: string;
  linkPolicy?: LinkPolicy;
  connectionsPerLink?: number;
  segmentSizeBytes?: number;
  speedLimitBps?: number;
  allowPhoneOver1gb?: boolean;
  allowHtml?: boolean;
  startImmediately?: boolean;
};

export type IntegrityVerificationResult = {
  downloadId: string;
  computedSha256: string;
  expectedSha256: string | null;
  matched: boolean | null;
};

export async function probeDownloadUrl(
  url: string,
  allowHtml = false,
): Promise<DownloadProbeResult> {
  return invokeNative<DownloadProbeResult>("probe_download_url", {
    url,
    ...(allowHtml ? { allowHtml: true } : {}),
  });
}

export async function addDownload(request: AddDownloadRequest): Promise<DownloadRecord> {
  return invokeNative<DownloadRecord>("add_download", { request });
}

export async function listDownloads(filter?: {
  status?: string;
  search?: string;
}): Promise<DownloadRecord[]> {
  return invokeNative<DownloadRecord[]>("list_downloads", { filter: filter ?? null });
}

export async function getDownloadDetail(downloadId: string): Promise<DownloadDetail> {
  return invokeNative<DownloadDetail>("get_download_detail", { downloadId });
}

export async function getDownloadSummary(): Promise<DownloadSummary> {
  return invokeNative<DownloadSummary>("get_download_summary");
}

export async function pauseDownload(downloadId: string): Promise<DownloadRecord> {
  return invokeNative<DownloadRecord>("pause_download", { downloadId });
}

export async function resumeDownload(downloadId: string): Promise<DownloadRecord> {
  return invokeNative<DownloadRecord>("resume_download", { downloadId });
}

export async function cancelDownload(
  downloadId: string,
  deletePartial = false,
): Promise<DownloadRecord> {
  return invokeNative<DownloadRecord>("cancel_download", { downloadId, deletePartial });
}

export async function retryDownload(downloadId: string): Promise<DownloadRecord> {
  return invokeNative<DownloadRecord>("retry_download", { downloadId });
}

export async function removeDownloadRecord(
  downloadId: string,
  deleteFiles = false,
): Promise<boolean> {
  return invokeNative<boolean>("remove_download_record", { downloadId, deleteFiles });
}

export async function pauseAllDownloads(): Promise<DownloadRecord[]> {
  return invokeNative<DownloadRecord[]>("pause_all_downloads");
}

export async function resumeAllDownloads(): Promise<DownloadRecord[]> {
  return invokeNative<DownloadRecord[]>("resume_all_downloads");
}

export async function clearCompletedDownloads(): Promise<number> {
  return invokeNative<number>("clear_completed_downloads");
}

export async function setDownloadSpeedLimit(
  downloadId: string,
  bytesPerSec: number,
): Promise<DownloadRecord> {
  return invokeNative<DownloadRecord>("set_download_speed_limit", { downloadId, bytesPerSec });
}

export async function setDownloadLinkPolicy(
  downloadId: string,
  policy: LinkPolicy,
): Promise<DownloadRecord> {
  return invokeNative<DownloadRecord>("set_download_link_policy", { downloadId, policy });
}

export async function getDownloadSettings(): Promise<DownloadSettings> {
  return invokeNative<DownloadSettings>("get_download_settings");
}

export async function updateDownloadSettings(
  settings: UpdateDownloadSettingsRequest,
): Promise<DownloadSettings> {
  return invokeNative<DownloadSettings>("update_download_settings", { settings });
}

export async function verifyDownloadChecksum(
  downloadId: string,
  expectedSha256?: string,
): Promise<IntegrityVerificationResult> {
  return invokeNative<IntegrityVerificationResult>("verify_download_checksum", {
    downloadId,
    expectedSha256: expectedSha256 ?? null,
  });
}

export async function openDownloadFolder(downloadId: string): Promise<void> {
  return invokeNative<void>("open_download_folder", { downloadId });
}

export async function openDownloadFile(downloadId: string): Promise<void> {
  return invokeNative<void>("open_download_file", { downloadId });
}

export type WindowsWifiPolicyStatus = {
  minimizeConnectionsEnabled: boolean | null;
  policySource: string | null;
  hint: string;
};

export async function getWindowsWifiPolicyStatus(): Promise<WindowsWifiPolicyStatus> {
  return invokeNative<WindowsWifiPolicyStatus>("get_windows_wifi_policy_status");
}

export async function clearBoostPause(): Promise<void> {
  return invokeNative<void>("clear_boost_pause");
}

export async function setInterfaceMeteredOverride(
  interfaceId: string,
  isMetered: boolean | null,
): Promise<BackendInterface[]> {
  return invokeNative<BackendInterface[]>("set_interface_metered_override", {
    interfaceId,
    isMetered,
  });
}

export async function getSelectedLinks(): Promise<SelectedLinks> {
  return invokeNative<SelectedLinks>("get_selected_links");
}

export async function setSelectedLinks(
  primaryInterfaceId: string | null,
  secondaryInterfaceId: string | null,
): Promise<SelectedLinks> {
  return invokeNative<SelectedLinks>("set_selected_links", {
    primaryInterfaceId,
    secondaryInterfaceId,
  });
}

export async function checkConnectionIndependence(
  interfaceIds?: string[],
): Promise<ConnectionIndependenceResult> {
  return invokeNative<ConnectionIndependenceResult>("check_connection_independence", {
    interfaceIds: interfaceIds ?? null,
  });
}

