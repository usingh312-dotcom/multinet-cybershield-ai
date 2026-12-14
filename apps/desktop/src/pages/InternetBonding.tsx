import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { PageContainer } from "../components/ui/structure";
import { Badge, Button, IntegrationNotice } from "../components/ui/controls";
import { type StatusVariation } from "../components/ui/feedback";
import { useNativeRuntime } from "../store/systemStore";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import {
  formatUsageProfileLabel,
  getBondingStatus,
  getLocalProxyStatus,
  getSpeedTestHistory,
  listNetworkInterfaces,
  listWanPaths,
  runModeAComparisonTest,
  runModeASustainedTest,
  setBondingStrategy,
  setWanPathExcluded,
  startBonding,
  startLocalProxy,
  stopBonding,
  stopLocalProxy,
  testWanPaths,
  type BackendBondingStatus,
  type BackendFailoverEvent,
  type BackendInterface,
  type BackendSpeedTestHistoryEntry,
  type BackendWanPath,
  type LocalProxyTelemetry,
  type ModeAComparisonReport,
  type ModeASustainedReport,
  type UsageProfile,
  type WanPathTestResult,
  type WanPathTestStatus,
} from "../api";
import { cn } from "../lib/cn";
import { normalizeUiError } from "../lib/errorUtils";
import {
  IconAlert,
  IconBonding,
  IconCheck,
  IconLock,
  IconShield,
  IconWifi,
} from "../components/ui/icons";

export type ThroughputPoint = {
  timestamp: number;
  mbps: number;
};

export function formatStrategyLabel(strategy: string): string {
  const norm = strategy.toUpperCase().replace(/[\s_-]+/g, "");
  switch (norm) {
    case "WEIGHTEDAGGREGATION":
      return "WEIGHTED AGGREGATION";
    case "FAILOVER":
      return "FAILOVER";
    case "LATENCYOPTIMIZED":
      return "LATENCY OPTIMIZED";
    case "COSTAWARE":
      return "COST AWARE";
    default:
      return strategy;
  }
}

type SparklineProps = {
  active?: boolean;
  history: ThroughputPoint[];
  currentSpeedMbps: number;
};

export function Sparkline({ active = false, history, currentSpeedMbps }: SparklineProps) {
  const ref = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const canvas = ref.current;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    const resize = () => {
      const dpr = window.devicePixelRatio || 1;
      canvas.width = canvas.clientWidth * dpr;
      canvas.height = canvas.clientHeight * dpr;
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    };
    resize();
    window.addEventListener("resize", resize);

    const w = canvas.clientWidth;
    const h = canvas.clientHeight;
    ctx.clearRect(0, 0, w, h);

    if (!active || history.length === 0) {
      ctx.beginPath();
      ctx.moveTo(0, h * 0.78);
      ctx.lineTo(w, h * 0.78);
      ctx.strokeStyle = "rgba(100, 116, 139, 0.42)";
      ctx.lineWidth = 1.5;
      ctx.setLineDash([4, 4]);
      ctx.stroke();
      ctx.setLineDash([]);
      return () => {
        window.removeEventListener("resize", resize);
      };
    }

    const maxVal = Math.max(10, Math.max(...history.map((p) => p.mbps)) * 1.15);
    const n = Math.max(history.length, 2);
    const pts: Array<[number, number]> = history.map((pt, i) => {
      const x = (i / (n - 1)) * w;
      const normalizedY = Math.min(1, Math.max(0, pt.mbps / maxVal));
      const y = h * 0.85 - normalizedY * (h * 0.72);
      return [x, y];
    });

    const traceSmoothCurve = () => {
      ctx.moveTo(pts[0][0], pts[0][1]);
      for (let i = 0; i < pts.length - 1; i++) {
        const xc = (pts[i][0] + pts[i + 1][0]) / 2;
        const yc = (pts[i][1] + pts[i + 1][1]) / 2;
        ctx.quadraticCurveTo(pts[i][0], pts[i][1], xc, yc);
      }
      ctx.lineTo(pts[pts.length - 1][0], pts[pts.length - 1][1]);
    };

    ctx.beginPath();
    traceSmoothCurve();
    ctx.lineTo(pts[pts.length - 1][0], h);
    ctx.lineTo(pts[0][0], h);
    ctx.closePath();
    const fill = ctx.createLinearGradient(0, 0, w, h);
    fill.addColorStop(0, "rgba(14, 165, 233, 0.22)");
    fill.addColorStop(0.55, "rgba(56, 189, 248, 0.14)");
    fill.addColorStop(1, "rgba(139, 92, 246, 0.16)");
    ctx.fillStyle = fill;
    ctx.fill();

    ctx.beginPath();
    traceSmoothCurve();
    const stroke = ctx.createLinearGradient(0, 0, w, 0);
    stroke.addColorStop(0, "#0EA5E9");
    stroke.addColorStop(0.5, "#06B6D4");
    stroke.addColorStop(1, "#8B5CF6");
    ctx.strokeStyle = stroke;
    ctx.lineWidth = 2.25;
    ctx.stroke();

    const lastPt = pts[pts.length - 1];
    ctx.beginPath();
    ctx.arc(lastPt[0], lastPt[1], 3.5, 0, 2 * Math.PI);
    ctx.fillStyle = "#10B981";
    ctx.shadowColor = "rgba(16, 185, 129, 0.45)";
    ctx.shadowBlur = 5;
    ctx.fill();
    ctx.shadowBlur = 0;

    return () => {
      window.removeEventListener("resize", resize);
    };
  }, [active, history]);

  return (
    <div className="flex w-full flex-col items-end">
      <canvas
        ref={ref}
        className="h-14 w-full max-w-full"
        role="img"
        aria-label={
          active
            ? `Real-time throughput history: ${currentSpeedMbps.toFixed(1)} Mbps current (${history.length} samples)`
            : "Throughput graph idle: no active tunnel traffic"
        }
      />
      <span className="mt-0.5 text-[10px] font-mono text-ink-muted">
        {active ? "Live telemetry · 2s rolling window" : "Baseline idle · no simulated traffic"}
      </span>
    </div>
  );
}

type ConnectivityState = {
  status: WanPathTestStatus | "not_tested" | "testing";
  rttMs: number | null;
  reason: string | null;
  target: string | null;
  testedAtMs: number | null;
  localIp: string | null;
  ipUnicastIfVerified: boolean;
};

type DiscoveredAdapter = {
  interfaceId: string;
  pathId: string;
  interfaceName: string;
  interfaceIndex: number;
  kind: string;
  localIp: string | null;
  gatewayIp: string | null;
  macAddress: string | null;
  mtu: number | null;
  negotiatedLinkRateBps: number | null;
  linkState: "connected" | "disconnected" | "unavailable";
  wanPath: BackendWanPath | null;
};

function isPhysicalDiscoveryCandidate(iface: BackendInterface): boolean {
  const desc = (iface.description || "").toLowerCase();
  const name = (iface.name || "").toLowerCase();
  const kind = (iface.kind || "").toLowerCase();
  if (!iface.isPhysical) return false;
  if (kind === "loopback" || kind === "tunnel" || kind === "ppp" || kind === "virtual") return false;
  if (
    desc.includes("virtual") ||
    desc.includes("loopback") ||
    desc.includes("wi-fi direct") ||
    desc.includes("wintun") ||
    desc.includes("hyper-v") ||
    desc.includes("bluetooth") ||
    name.includes("loopback") ||
    name.includes("bluetooth")
  ) {
    return false;
  }
  return true;
}

function getValidIpv4(addresses: string[]): string | null {
  return addresses.find((ip) => !ip.startsWith("127.") && !ip.startsWith("169.254.")) ?? null;
}

function isValidEndpoint(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed) return false;
  const ipv4Match = /^(\d{1,3}\.){3}\d{1,3}:(\d{1,5})$/.exec(trimmed);
  if (ipv4Match) {
    const octets = trimmed.split(":")[0].split(".").map(Number);
    const port = Number(ipv4Match[2]);
    return octets.every((n) => n >= 0 && n <= 255) && port >= 1 && port <= 65535;
  }
  const ipv6Match = /^\[([0-9a-fA-F:]+)\]:(\d{1,5})$/.exec(trimmed);
  if (ipv6Match) {
    const port = Number(ipv6Match[2]);
    return port >= 1 && port <= 65535;
  }
  return false;
}

function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  }
  if (bytes >= 1024) {
    return `${(bytes / 1024).toFixed(1)} KB`;
  }
  return `${bytes} B`;
}

function formatSpeedTestTimestamp(raw: string): string | null {
  const ms = Date.parse(raw);
  if (!raw || Number.isNaN(ms)) return null;
  return new Date(ms).toLocaleString([], {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function findConfirmedSpeedTest(
  adapterId: string,
  history: BackendSpeedTestHistoryEntry[]
): { downloadMbps: number; timestampLabel: string } | null {
  // Only show a historical speed test when the row confirms the exact adapterId
  // and carries a valid completion timestamp; ambiguous IP-only rows stay hidden.
  for (const entry of history) {
    if (!entry.interfaceId || entry.interfaceId !== adapterId) continue;
    if (!(entry.downloadMbps > 0)) continue;
    const tsLabel = formatSpeedTestTimestamp(entry.completedAt);
    if (!tsLabel) continue;
    return {
      downloadMbps: entry.downloadMbps,
      timestampLabel: tsLabel,
    };
  }
  return null;
}

function deriveAdapterTestState(
  adapter: DiscoveredAdapter,
  recorded: ConnectivityState | undefined
): ConnectivityState {
  if (recorded?.status === "testing") {
    return recorded;
  }

  if (adapter.linkState === "disconnected") {
    return {
      status: "unavailable",
      rttMs: null,
      reason: "Adapter disconnected.",
      target: recorded?.target ?? null,
      testedAtMs: recorded?.testedAtMs ?? null,
      localIp: adapter.localIp,
      ipUnicastIfVerified: false,
    };
  }

  if (adapter.linkState === "unavailable" || !adapter.localIp) {
    return {
      status: "unavailable",
      rttMs: null,
      reason: !adapter.localIp ? "No IPv4 address assigned." : "Adapter state unavailable.",
      target: recorded?.target ?? null,
      testedAtMs: recorded?.testedAtMs ?? null,
      localIp: adapter.localIp,
      ipUnicastIfVerified: false,
    };
  }

  if (recorded && recorded.status !== "unavailable") {
    if (recorded.localIp && adapter.localIp && recorded.localIp !== adapter.localIp) {
      return {
        status: "not_tested",
        rttMs: null,
        reason: null,
        target: null,
        testedAtMs: null,
        localIp: adapter.localIp,
        ipUnicastIfVerified: false,
      };
    }
    return recorded;
  }

  return {
    status: "not_tested",
    rttMs: null,
    reason: null,
    target: null,
    testedAtMs: null,
    localIp: adapter.localIp,
    ipUnicastIfVerified: false,
  };
}

function connectivityBadgeProps(status: ConnectivityState["status"]): {
  label: string;
  tone: "ok" | "warn" | "danger" | "accent" | "neutral";
  dotClass: string;
} {
  switch (status) {
    case "passed":
      return { label: "Passed", tone: "ok", dotClass: "bg-status-ok" };
    case "testing":
      return { label: "Testing…", tone: "accent", dotClass: "bg-accent-cyan animate-pulse" };
    case "failed":
      return { label: "Failed", tone: "danger", dotClass: "bg-status-danger" };
    case "unavailable":
      return { label: "Unavailable", tone: "warn", dotClass: "bg-status-warn" };
    default:
      return { label: "Not tested", tone: "neutral", dotClass: "bg-status-idle" };
  }
}

const DEFAULT_TEST_TARGET = "1.1.1.1:53";
const STALE_TELEMETRY_THRESHOLD_MS = 10_000;

export default function InternetBondingPage() {
  const { isTauri: nativeRuntime, previewMessage } = useNativeRuntime();
  const usageProfile = useDiagnosticsStore((s) => s.usageProfile);
  const usageProfileSaving = useDiagnosticsStore((s) => s.usageProfileSaving);
  const updateUsageProfile = useDiagnosticsStore((s) => s.updateUsageProfile);
  const syncUsageProfile = useDiagnosticsStore((s) => s.syncUsageProfile);

  const [bondingMode, setBondingMode] = useState<"DIRECT_PROXY" | "RELAY_TUNNEL">("DIRECT_PROXY");

  // Runtime state
  const [bondingStatus, setBondingStatus] = useState<BackendBondingStatus | null>(null);
  const [wanPaths, setWanPaths] = useState<BackendWanPath[]>([]);
  const [discoveredInterfaces, setDiscoveredInterfaces] = useState<BackendInterface[] | null>(null);
  const [speedHistory, setSpeedHistory] = useState<BackendSpeedTestHistoryEntry[]>([]);
  const [proxyTelemetry, setProxyTelemetry] = useState<LocalProxyTelemetry | null>(null);

  // Explicit error & freshness tracking
  const [proxyError, setProxyError] = useState<string | null>(null);
  const [discoveryError, setDiscoveryError] = useState<string | null>(null);
  const [bondingError, setBondingError] = useState<string | null>(null);
  const [lastUpdatedMs, setLastUpdatedMs] = useState<number | null>(null);
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  // Interactive UI controls (Setup collapsed by default)
  const [refreshing, setRefreshing] = useState(false);
  const [proxyLoading, setProxyLoading] = useState(false);
  const [bondingLoading, setBondingLoading] = useState(false);
  const [testingAll, setTestingAll] = useState(false);
  const [testTarget, setTestTarget] = useState(DEFAULT_TEST_TARGET);
  const [pathTests, setPathTests] = useState<Record<string, ConnectivityState>>({});
  const [showSetup, setShowSetup] = useState(false);
  const [comparisonRunning, setComparisonRunning] = useState(false);
  const [comparisonReport, setComparisonReport] = useState<ModeAComparisonReport | null>(null);
  const [comparisonError, setComparisonError] = useState<string | null>(null);
  const [sustainedRunning, setSustainedRunning] = useState(false);
  const [sustainedReport, setSustainedReport] = useState<ModeASustainedReport | null>(null);
  const [sustainedError, setSustainedError] = useState<string | null>(null);

  // Mode B relay config
  const [relayEndpoint, setRelayEndpoint] = useState("");
  const [showRelayConfig, setShowRelayConfig] = useState(false);
  const [strategy, setStrategy] = useState("WEIGHTED_AGGREGATION");
  const [excluded, setExcluded] = useState<Set<string>>(new Set());
  const [manualEvent, setManualEvent] = useState<BackendFailoverEvent | null>(null);
  const [throughputHistory, setThroughputHistory] = useState<ThroughputPoint[]>([]);
  const [proxyThroughputHistory, setProxyThroughputHistory] = useState<ThroughputPoint[]>([]);
  const [liveProxyRates, setLiveProxyRates] = useState<{ rxMbps: number; txMbps: number }>({
    rxMbps: 0,
    txMbps: 0,
  });

  // Session-only retained totals (wiped whenever proxy stops or counters reset)
  const [retainedSessionTotals, setRetainedSessionTotals] = useState<{
    totalFlows: number;
    socks5Flows: number;
    httpConnectFlows: number;
    totalTxBytes: number;
    totalRxBytes: number;
  } | null>(null);

  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [toast, setToast] = useState<string | null>(null);

  const lastBytesRef = useRef<{ tx: number; rx: number; time: number } | null>(null);
  const lastProxyTotalsRef = useRef<{ tx: number; rx: number; flows: number; time: number } | null>(null);
  const relayInputRef = useRef<HTMLInputElement>(null);

  const clearProxySessionSamples = useCallback(() => {
    setRetainedSessionTotals(null);
    setProxyThroughputHistory([]);
    setLiveProxyRates({ rxMbps: 0, txMbps: 0 });
    lastProxyTotalsRef.current = null;
  }, []);

  const refreshData = useCallback(async () => {
    if (!nativeRuntime) return;
    setRefreshing(true);
    try {
      const [statusRes, pathsRes, proxyRes, ifacesRes, speedRes] = await Promise.allSettled([
        getBondingStatus(),
        listWanPaths(),
        getLocalProxyStatus(),
        listNetworkInterfaces(),
        getSpeedTestHistory(),
      ]);

      const tickNow = Date.now();
      setNowMs(tickNow);
      let anySuccess = false;

      if (statusRes.status === "fulfilled") {
        anySuccess = true;
        const status = statusRes.value;
        setBondingStatus(status);
        setBondingError(null);
        if (status.strategy) {
          setStrategy(status.strategy.toUpperCase());
        }
        if (status.relayEndpoint && status.state !== "IDLE" && status.state !== "DISCONNECTED") {
          setRelayEndpoint((prev) => prev || status.relayEndpoint || "");
        }

        let liveMbps = (status.aggregatedThroughputBps || 0) / 1_000_000;
        if (status.state === "CONNECTED" && lastBytesRef.current) {
          const dt = (tickNow - lastBytesRef.current.time) / 1000;
          if (dt >= 0.5) {
            const dTx = status.totalTxBytes - lastBytesRef.current.tx;
            const dRx = status.totalRxBytes - lastBytesRef.current.rx;
            if (dTx >= 0 && dRx >= 0) {
              const deltaMbps = ((dTx + dRx) * 8) / (dt * 1_000_000);
              if (liveMbps === 0 && deltaMbps > 0) {
                liveMbps = deltaMbps;
              }
            }
          }
        }
        lastBytesRef.current = { tx: status.totalTxBytes, rx: status.totalRxBytes, time: tickNow };

        if (status.state === "CONNECTED") {
          setThroughputHistory((prev) => [...prev, { timestamp: tickNow, mbps: liveMbps }].slice(-30));
        } else {
          setThroughputHistory([]);
        }
      } else {
        setBondingError(normalizeUiError(statusRes.reason, "bonding").message);
      }

      if (pathsRes.status === "fulfilled") {
        anySuccess = true;
        setWanPaths(pathsRes.value);
        if (ifacesRes.status === "rejected") {
          setDiscoveryError(null);
        }
      } else {
        setDiscoveryError(normalizeUiError(pathsRes.reason, "bonding").message);
      }

      if (ifacesRes.status === "fulfilled") {
        anySuccess = true;
        setDiscoveredInterfaces(ifacesRes.value);
        setDiscoveryError(null);
      } else if (pathsRes.status === "rejected") {
        setDiscoveredInterfaces(null);
        setDiscoveryError(normalizeUiError(ifacesRes.reason, "network").message);
      }

      if (proxyRes.status === "fulfilled") {
        anySuccess = true;
        const proxy = proxyRes.value;
        setProxyTelemetry(proxy);
        setProxyError(null);
        syncUsageProfile(proxy.usageProfile);

        if (!proxy.isRunning) {
          clearProxySessionSamples();
        } else {
          // Detect a fresh proxy session / counter reset and discard stale prior-session samples
          const counterReset = Boolean(
            lastProxyTotalsRef.current &&
              (proxy.totalFlowsCount < lastProxyTotalsRef.current.flows ||
                proxy.totalRxBytes < lastProxyTotalsRef.current.rx ||
                proxy.totalTxBytes < lastProxyTotalsRef.current.tx)
          );
          if (counterReset) {
            clearProxySessionSamples();
          }

          const observedNow =
            proxy.totalFlowsCount > 0 || proxy.totalTxBytes > 0 || proxy.totalRxBytes > 0;
          if (observedNow) {
            setRetainedSessionTotals((prev) => ({
              totalFlows: counterReset
                ? proxy.totalFlowsCount
                : Math.max(prev?.totalFlows ?? 0, proxy.totalFlowsCount),
              socks5Flows: counterReset
                ? proxy.socks5FlowsCount
                : Math.max(prev?.socks5Flows ?? 0, proxy.socks5FlowsCount),
              httpConnectFlows: counterReset
                ? proxy.httpConnectFlowsCount
                : Math.max(prev?.httpConnectFlows ?? 0, proxy.httpConnectFlowsCount),
              totalTxBytes: counterReset
                ? proxy.totalTxBytes
                : Math.max(prev?.totalTxBytes ?? 0, proxy.totalTxBytes),
              totalRxBytes: counterReset
                ? proxy.totalRxBytes
                : Math.max(prev?.totalRxBytes ?? 0, proxy.totalRxBytes),
            }));
          }

          let rxMbps = 0;
          let txMbps = 0;
          if (!counterReset && lastProxyTotalsRef.current) {
            const dt = (tickNow - lastProxyTotalsRef.current.time) / 1000;
            if (dt >= 0.4) {
              const dRx = proxy.totalRxBytes - lastProxyTotalsRef.current.rx;
              const dTx = proxy.totalTxBytes - lastProxyTotalsRef.current.tx;
              if (dRx > 0) rxMbps = (dRx * 8) / (dt * 1_000_000);
              if (dTx > 0) txMbps = (dTx * 8) / (dt * 1_000_000);
            }
          }
          lastProxyTotalsRef.current = {
            tx: proxy.totalTxBytes,
            rx: proxy.totalRxBytes,
            flows: proxy.totalFlowsCount,
            time: tickNow,
          };
          setLiveProxyRates({ rxMbps, txMbps });
          if (observedNow && (rxMbps + txMbps > 0 || proxy.activeFlowsCount > 0)) {
            setProxyThroughputHistory((prev) =>
              [...prev, { timestamp: tickNow, mbps: rxMbps + txMbps }].slice(-30)
            );
          } else if (!observedNow) {
            setProxyThroughputHistory([]);
          }
        }
      } else {
        setProxyError(normalizeUiError(proxyRes.reason, "bonding").message);
      }

      if (speedRes.status === "fulfilled") {
        setSpeedHistory(speedRes.value);
      }

      if (anySuccess) {
        setLastUpdatedMs(tickNow);
      }
    } finally {
      setRefreshing(false);
    }
  }, [clearProxySessionSamples, nativeRuntime, syncUsageProfile]);

  useEffect(() => {
    void refreshData();
    const interval = window.setInterval(() => {
      void refreshData();
    }, 2000);
    return () => window.clearInterval(interval);
  }, [refreshData]);

  useEffect(() => {
    if (!toast) return;
    const timer = window.setTimeout(() => setToast(null), 3200);
    return () => window.clearTimeout(timer);
  }, [toast]);

  useEffect(() => {
    if (!copiedKey) return;
    const timer = window.setTimeout(() => setCopiedKey(null), 2000);
    return () => window.clearTimeout(timer);
  }, [copiedKey]);

  const adapters = useMemo<DiscoveredAdapter[]>(() => {
    const pathByInterfaceId = new Map<string, BackendWanPath>();
    for (const p of wanPaths) {
      pathByInterfaceId.set(p.interfaceId, p);
    }

    if (discoveredInterfaces && discoveredInterfaces.length > 0) {
      const physical = discoveredInterfaces.filter(isPhysicalDiscoveryCandidate);
      return physical
        .map((iface) => {
          const matchedPath = pathByInterfaceId.get(iface.id) ?? null;
          const localIp = matchedPath?.localIp ?? getValidIpv4(iface.ipv4Addresses);
          const linkState: DiscoveredAdapter["linkState"] = iface.isUp ? "connected" : "disconnected";
          return {
            interfaceId: iface.id,
            pathId: matchedPath?.pathId ?? `iface-${iface.interfaceIndex}`,
            interfaceName: iface.name,
            interfaceIndex: iface.interfaceIndex,
            kind: iface.kind,
            localIp,
            gatewayIp: matchedPath?.gatewayIp ?? iface.gateways?.[0] ?? null,
            macAddress: iface.macAddress ?? matchedPath?.macAddress ?? null,
            mtu: iface.mtu ?? matchedPath?.mtu ?? null,
            negotiatedLinkRateBps:
              typeof iface.linkSpeedBps === "number" && iface.linkSpeedBps > 0
                ? iface.linkSpeedBps
                : null,
            linkState,
            wanPath: matchedPath,
          };
        })
        .sort((a, b) => a.interfaceName.localeCompare(b.interfaceName));
    }

    return wanPaths
      .map((p) => {
        const linkState: DiscoveredAdapter["linkState"] =
          p.physicalLink === "UP"
            ? "connected"
            : p.physicalLink === "DOWN"
              ? "disconnected"
              : "unavailable";
        return {
          interfaceId: p.interfaceId,
          pathId: p.pathId,
          interfaceName: p.interfaceName,
          interfaceIndex: p.interfaceIndex,
          kind: p.kind,
          localIp: p.localIp || null,
          gatewayIp: p.gatewayIp,
          macAddress: p.macAddress,
          mtu: p.mtu || null,
          negotiatedLinkRateBps:
            typeof p.estimatedBandwidthBps === "number" && p.estimatedBandwidthBps > 0
              ? p.estimatedBandwidthBps
              : null,
          linkState,
          wanPath: p,
        };
      })
      .sort((a, b) => a.interfaceName.localeCompare(b.interfaceName));
  }, [discoveredInterfaces, wanPaths]);

  // Clear stale reachability results whenever an adapter disconnects, reconnects, or changes IP
  useEffect(() => {
    setPathTests((prev) => {
      let changed = false;
      const next: Record<string, ConnectivityState> = { ...prev };
      const byId = new Map(adapters.map((a) => [a.interfaceId, a]));

      for (const [ifaceId, testState] of Object.entries(prev)) {
        const adapter = byId.get(ifaceId);
        if (!adapter) {
          delete next[ifaceId];
          changed = true;
          continue;
        }
        if (testState.status === "testing") continue;

        if (adapter.linkState !== "connected") {
          if (testState.status === "passed" || testState.status === "failed") {
            next[ifaceId] = {
              status: "unavailable",
              rttMs: null,
              reason: "Adapter disconnected.",
              target: testState.target,
              testedAtMs: testState.testedAtMs,
              localIp: adapter.localIp,
              ipUnicastIfVerified: false,
            };
            changed = true;
          }
        } else if (
          testState.status === "unavailable" ||
          (testState.localIp && adapter.localIp && testState.localIp !== adapter.localIp)
        ) {
          // Adapter reconnected or IP changed -> reset to Not tested
          delete next[ifaceId];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [adapters]);

  const adapterStates = useMemo(
    () =>
      adapters.map((adapter) => ({
        adapter,
        testState: deriveAdapterTestState(adapter, pathTests[adapter.interfaceId]),
      })),
    [adapters, pathTests]
  );

  const connectedAdapters = useMemo(
    () => adapterStates.filter(({ adapter }) => adapter.linkState === "connected"),
    [adapterStates]
  );

  const connectedCount = connectedAdapters.length;
  const isAnyAdapterTesting =
    testingAll || adapterStates.some(({ testState }) => testState.status === "testing");
  const passedConnectedCount = connectedAdapters.filter(
    ({ testState }) => testState.status === "passed"
  ).length;
  const failedConnectedCount = connectedAdapters.filter(
    ({ testState }) => testState.status === "failed"
  ).length;
  const notTestedConnectedCount = connectedAdapters.filter(
    ({ testState }) => testState.status === "not_tested"
  ).length;

  const connectionsSummaryText = useMemo(() => {
    if (discoveryError) return "Adapter state unavailable";
    if (adapters.length === 0) return "0 adapters detected · Connection needed";
    if (connectedCount === 0) return `0 of ${adapters.length} connected · Connection needed`;
    if (isAnyAdapterTesting) return `${connectedCount} of ${adapters.length} connected · Testing reachability…`;
    if (failedConnectedCount > 0 && passedConnectedCount > 0) {
      return `${connectedCount} of ${adapters.length} connected · ${passedConnectedCount} passed, ${failedConnectedCount} failed`;
    }
    if (failedConnectedCount > 0 && notTestedConnectedCount > 0) {
      return `${connectedCount} of ${adapters.length} connected · ${failedConnectedCount} failed · Test pending`;
    }
    if (failedConnectedCount > 0) {
      return `${connectedCount} of ${adapters.length} connected · ${failedConnectedCount} failed`;
    }
    if (notTestedConnectedCount > 0) {
      return `${connectedCount} of ${adapters.length} connected · Test pending`;
    }
    if (passedConnectedCount === 1) {
      return `1 of ${adapters.length} connected · Reached target (single link)`;
    }
    return `${connectedCount} of ${adapters.length} connected · ${passedConnectedCount} reached target`;
  }, [
    adapters.length,
    connectedCount,
    discoveryError,
    failedConnectedCount,
    isAnyAdapterTesting,
    notTestedConnectedCount,
    passedConnectedCount,
  ]);

  const isTelemetryStale = Boolean(
    nativeRuntime && lastUpdatedMs !== null && nowMs - lastUpdatedMs > STALE_TELEMETRY_THRESHOLD_MS
  );

  const liveEndpoint = proxyTelemetry?.listenAddr || "127.0.0.1:10808";
  const socks5Endpoint = liveEndpoint;
  const httpEndpoint = `http://${liveEndpoint}`;
  const psCommand = `curl.exe --socks5-hostname ${socks5Endpoint} https://speed.cloudflare.com/__down?bytes=64`;
  const cmdCommand = `curl.exe -x ${httpEndpoint} https://speed.cloudflare.com/__down?bytes=64`;

  const handleCopy = async (key: string, value: string, label: string) => {
    try {
      if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
        await navigator.clipboard.writeText(value);
      } else {
        throw new Error("Clipboard API unavailable");
      }
      setCopiedKey(key);
      setToast(`Copied ${label} (${value})`);
    } catch {
      setToast(`Could not access clipboard automatically — copy manually: ${value}`);
    }
  };

  const handleToggleProxy = async () => {
    if (!nativeRuntime) {
      setToast(previewMessage);
      return;
    }
    setProxyLoading(true);
    setProxyError(null);
    try {
      if (proxyTelemetry?.isRunning) {
        await stopLocalProxy();
        clearProxySessionSamples();
        setToast("Local proxy stopped.");
      } else {
        clearProxySessionSamples();
        const res = await startLocalProxy(10808);
        setProxyTelemetry(res);
        setToast(`Local proxy listening on ${res.listenAddr}`);
      }
      await refreshData();
    } catch (error: unknown) {
      const msg = normalizeUiError(error, "bonding").message;
      setProxyError(msg);
      setToast(`Proxy action failed: ${msg}`);
    } finally {
      setProxyLoading(false);
    }
  };

  const handleSelectUsageProfile = async (nextProfile: UsageProfile) => {
    if (!nativeRuntime) {
      setToast(previewMessage);
      return;
    }
    if (nextProfile === usageProfile || usageProfileSaving) {
      return;
    }
    const saved = await updateUsageProfile(nextProfile);
    if (saved) {
      setToast(
        proxyTelemetry?.isRunning
          ? `Usage profile set to ${formatUsageProfileLabel(saved)} — applies to new connections.`
          : `Usage profile saved: ${formatUsageProfileLabel(saved)}.`
      );
      await refreshData();
    } else {
      const storeErr = useDiagnosticsStore.getState().usageProfileError;
      setToast(`Failed to update usage profile${storeErr ? `: ${storeErr.reason}` : "."}`);
    }
  };

  const handleRunModeAComparison = async () => {
    if (!nativeRuntime) {
      setToast(previewMessage);
      return;
    }
    setComparisonRunning(true);
    setComparisonError(null);
    try {
      const report = await runModeAComparisonTest({
        repeats: 3,
        sustainedRequests: 24,
        sustainedBytesPerRequest: 256 * 1024,
        sustainedConcurrency: 8,
        bytesPerStream: 2 * 1024 * 1024,
        streamsPerStage: 4,
        runFourRequestRegression: true,
        usageProfile,
      });
      setComparisonReport(report);
      setToast(`Mode A speed test complete: ${report.verdictLabel}`);
    } catch (error: unknown) {
      const msg = normalizeUiError(error, "bonding").message;
      setComparisonError(msg);
      setToast(`Mode A speed test failed: ${msg}`);
    } finally {
      setComparisonRunning(false);
    }
  };

  const handleRunModeASustained = async () => {
    if (!nativeRuntime) {
      setToast(previewMessage);
      return;
    }
    setSustainedRunning(true);
    setSustainedError(null);
    try {
      const report = await runModeASustainedTest({
        durationSecs: 30,
        repeats: 3,
        concurrency: 8,
        bytesPerRequest: 512 * 1024,
        maxRequestsPerTrial: 600,
      });
      setSustainedReport(report);
      setToast(`30s sustained Mode A test complete: ${report.adaptive.medianMbps.toFixed(1)} Mbps median`);
    } catch (error: unknown) {
      const msg = normalizeUiError(error, "bonding").message;
      setSustainedError(msg);
      setToast(`30s sustained test failed: ${msg}`);
    } finally {
      setSustainedRunning(false);
    }
  };

  const handleTestWanPaths = async (targetInterfaceIds?: string[]) => {
    if (!nativeRuntime) {
      setToast(previewMessage);
      return;
    }
    if (isAnyAdapterTesting) {
      return;
    }
    const trimmedTarget = testTarget.trim();
    if (!isValidEndpoint(trimmedTarget)) {
      const msg = "Invalid connectivity probe target: enter IP:port (e.g. 1.1.1.1:53).";
      setToast(msg);
      setPathTests((prev) => {
        const next = { ...prev };
        for (const a of adapters) {
          if (!targetInterfaceIds || targetInterfaceIds.includes(a.interfaceId)) {
            next[a.interfaceId] = {
              status: "unavailable",
              rttMs: null,
              reason: msg,
              target: trimmedTarget || null,
              testedAtMs: Date.now(),
              localIp: a.localIp,
              ipUnicastIfVerified: false,
            };
          }
        }
        return next;
      });
      return;
    }

    const idsToTest = targetInterfaceIds ?? adapters.map((a) => a.interfaceId);
    if (idsToTest.length === 0) {
      setToast("No physical adapters discovered to test.");
      return;
    }

    if (!targetInterfaceIds) setTestingAll(true);
    setPathTests((prev) => {
      const next = { ...prev };
      for (const id of idsToTest) {
        const adapter = adapters.find((a) => a.interfaceId === id);
        if (!adapter || adapter.linkState !== "connected" || !adapter.localIp) {
          next[id] = {
            status: "unavailable",
            rttMs: null,
            reason:
              adapter?.linkState === "disconnected"
                ? "Adapter disconnected."
                : "No IPv4 address assigned.",
            target: trimmedTarget,
            testedAtMs: Date.now(),
            localIp: adapter?.localIp ?? null,
            ipUnicastIfVerified: false,
          };
          continue;
        }
        next[id] = {
          status: "testing",
          rttMs: null,
          reason: null,
          target: trimmedTarget,
          testedAtMs: null,
          localIp: adapter.localIp,
          ipUnicastIfVerified: false,
        };
      }
      return next;
    });

    try {
      const results: WanPathTestResult[] = await testWanPaths({
        target: trimmedTarget,
        interfaceIds: targetInterfaceIds,
        timeoutMs: 2000,
      });

      setPathTests((prev) => {
        const next = { ...prev };
        for (const res of results) {
          next[res.interfaceId] = {
            status: res.status,
            rttMs: res.rttMs,
            reason: res.reason,
            target: res.target,
            testedAtMs: res.testedAtMs,
            localIp: res.localIp,
            ipUnicastIfVerified: res.ipUnicastIfVerified,
          };
        }
        return next;
      });

      const passed = results.filter((r) => r.status === "passed").length;
      const failed = results.filter((r) => r.status === "failed").length;
      setToast(
        `Connection test finished: ${passed} passed${failed > 0 ? `, ${failed} failed` : ""} (${results.length} checked).`
      );
      await refreshData();
    } catch (error: unknown) {
      const msg = normalizeUiError(error, "bonding").message;
      setPathTests((prev) => {
        const next = { ...prev };
        for (const id of idsToTest) {
          const adapter = adapters.find((a) => a.interfaceId === id);
          next[id] = {
            status: adapter?.linkState === "connected" ? "failed" : "unavailable",
            rttMs: null,
            reason: adapter?.linkState === "connected" ? msg : "Adapter disconnected.",
            target: trimmedTarget,
            testedAtMs: Date.now(),
            localIp: adapter?.localIp ?? null,
            ipUnicastIfVerified: false,
          };
        }
        return next;
      });
      setToast(`Connection test failed: ${msg}`);
    } finally {
      if (!targetInterfaceIds) setTestingAll(false);
    }
  };

  // Mode B derived states
  const isRelayConfigured = isValidEndpoint(relayEndpoint);
  const isConnected = bondingStatus?.state === "CONNECTED";
  const isConnecting =
    bondingStatus?.state === "CONNECTING" ||
    bondingStatus?.state === "AUTHENTICATING" ||
    bondingStatus?.state === "DISCOVERING";
  const isDegraded = bondingStatus?.state === "DEGRADED" || bondingStatus?.state === "FAILING_OVER";
  const isRelayError = bondingStatus?.state === "ERROR" || Boolean(bondingError);

  const handlePrimaryModeBAction = async () => {
    if (!nativeRuntime) {
      setToast(previewMessage);
      return;
    }
    if (!isRelayConfigured) {
      setShowRelayConfig(true);
      window.setTimeout(() => relayInputRef.current?.focus(), 0);
      setToast("Enter a valid MultiNet relay IP:port before connecting.");
      return;
    }

    const selectedPaths = wanPaths.map((p) => p.pathId).filter((id) => !excluded.has(id));
    if (strategy === "WEIGHTED_AGGREGATION" && selectedPaths.length < 2) {
      setToast("Weighted aggregation requires at least 2 active physical connections, or switch strategy to Failover.");
      return;
    }

    setBondingLoading(true);
    setBondingError(null);
    try {
      const status = await startBonding({
        relayEndpoint: relayEndpoint.trim(),
        strategy,
        selectedPaths,
      });
      setBondingStatus(status);
      setToast(`Connecting to relay ${relayEndpoint.trim()}…`);
      await refreshData();
    } catch (error: unknown) {
      const msg = normalizeUiError(error, "bonding").message;
      setBondingError(msg);
      setToast(`Relay connection error: ${msg}`);
    } finally {
      setBondingLoading(false);
    }
  };

  const handleStopBonding = async () => {
    if (!nativeRuntime) return;
    setBondingLoading(true);
    try {
      const status = await stopBonding();
      setBondingStatus(status);
      setBondingError(null);
      setToast("Relay session disconnected.");
      await refreshData();
    } catch (error: unknown) {
      const msg = normalizeUiError(error, "bonding").message;
      setBondingError(msg);
      setToast(`Failed to disconnect relay: ${msg}`);
    } finally {
      setBondingLoading(false);
    }
  };

  const handleStrategyChange = async (newStrategy: string) => {
    setStrategy(newStrategy);
    if (nativeRuntime) {
      try {
        await setBondingStrategy(newStrategy);
        setToast(`Scheduling strategy set to ${formatStrategyLabel(newStrategy)}.`);
      } catch (error: unknown) {
        const msg = normalizeUiError(error, "bonding").message;
        setToast(`Failed to set strategy: ${msg}`);
      }
    }
  };

  const toggleExclude = async (pathId: string, name: string) => {
    const isNowExcluded = !excluded.has(pathId);
    setExcluded((prev) => {
      const next = new Set(prev);
      if (next.has(pathId)) next.delete(pathId);
      else next.add(pathId);
      return next;
    });

    setManualEvent({
      timestampMs: Date.now(),
      fromState: isNowExcluded ? "ACTIVE" : "STANDBY",
      toState: isNowExcluded ? "STANDBY" : "ACTIVE",
      triggerPathId: pathId,
      reason: isNowExcluded
        ? `Manual policy change: ${name} excluded`
        : `Manual policy change: ${name} included`,
    });

    try {
      const updatedStatus = await setWanPathExcluded(pathId, isNowExcluded);
      setBondingStatus(updatedStatus);
      const updatedPaths = await listWanPaths();
      setWanPaths(updatedPaths);
      setToast(`${name} ${isNowExcluded ? "excluded from" : "included in"} relay pool.`);
    } catch (error: unknown) {
      setToast(`Failed to update adapter policy: ${normalizeUiError(error, "bonding").message}`);
    }
  };

  const totalSpeedMbps = useMemo(() => {
    if (!bondingStatus || !isConnected) return 0;
    return bondingStatus.aggregatedThroughputBps / 1_000_000;
  }, [bondingStatus, isConnected]);

  const activeSubflowCount = useMemo(() => {
    if (!isConnected) return 0;
    return wanPaths.filter(
      (p) => !excluded.has(p.pathId) && (p.bondingState === "ACTIVE" || p.state === "healthy" || p.state === "connected")
    ).length;
  }, [isConnected, wanPaths, excluded]);

  const isBonded = useMemo(() => {
    if (!isConnected) return false;
    if ((bondingStatus?.authenticatedPathsCount ?? 0) < 2) return false;
    if (activeSubflowCount < 2) return false;
    const participatingPaths = wanPaths.filter((p) => {
      if (excluded.has(p.pathId)) return false;
      const isActive = p.bondingState === "ACTIVE" || p.state === "healthy" || p.state === "connected";
      return isActive && p.authenticated && p.txBytes > 0 && p.lastHealthCheckMs > 0;
    });
    return participatingPaths.length >= 2;
  }, [isConnected, bondingStatus, activeSubflowCount, wanPaths, excluded]);

  // App traffic derived states
  const proxyStatusInfo: { label: string; variation: StatusVariation } = !nativeRuntime
    ? { label: "Unavailable (preview)", variation: "idle" }
    : proxyError
      ? { label: "Error", variation: "danger" }
      : proxyLoading
        ? { label: proxyTelemetry?.isRunning ? "Stopping…" : "Starting…", variation: "warn" }
        : proxyTelemetry?.isRunning
          ? { label: "Running", variation: "ok" }
          : { label: "Stopped", variation: "idle" };

  const hasValidProxyTelemetry = Boolean(nativeRuntime && proxyTelemetry && !proxyError);
  const proxyRunning = Boolean(hasValidProxyTelemetry && proxyTelemetry?.isRunning);

  const activeProxyFlows = proxyTelemetry?.activeFlowsCount ?? 0;
  const sessionTotalFlows = proxyRunning
    ? Math.max(proxyTelemetry?.totalFlowsCount ?? 0, retainedSessionTotals?.totalFlows ?? 0)
    : 0;
  const sessionSocks5Flows = proxyRunning
    ? Math.max(proxyTelemetry?.socks5FlowsCount ?? 0, retainedSessionTotals?.socks5Flows ?? 0)
    : 0;
  const sessionHttpFlows = proxyRunning
    ? Math.max(proxyTelemetry?.httpConnectFlowsCount ?? 0, retainedSessionTotals?.httpConnectFlows ?? 0)
    : 0;
  const sessionTxBytes = proxyRunning
    ? Math.max(proxyTelemetry?.totalTxBytes ?? 0, retainedSessionTotals?.totalTxBytes ?? 0)
    : 0;
  const sessionRxBytes = proxyRunning
    ? Math.max(proxyTelemetry?.totalRxBytes ?? 0, retainedSessionTotals?.totalRxBytes ?? 0)
    : 0;
  const sessionTotalBytes = sessionTxBytes + sessionRxBytes;

  const appTrafficPhase:
    | "unavailable"
    | "error"
    | "stopped"
    | "running_zero"
    | "running_active"
    | "running_idle" = !nativeRuntime
    ? "unavailable"
    : proxyError
      ? "error"
      : !proxyRunning
        ? "stopped"
        : activeProxyFlows > 0
          ? "running_active"
          : sessionTotalFlows > 0 || sessionTotalBytes > 0
            ? "running_idle"
            : "running_zero";

  // Adapters with real observed proxy traffic in the current running session
  const linksWithSessionTraffic = useMemo(() => {
    if (!proxyRunning || !proxyTelemetry) return [];
    return adapters.filter((a) => {
      const flows = proxyTelemetry.perPathTotalFlows?.[a.pathId] ?? 0;
      const bytes =
        (proxyTelemetry.perPathTxBytes?.[a.pathId] ?? 0) +
        (proxyTelemetry.perPathRxBytes?.[a.pathId] ?? 0);
      return flows > 0 || bytes > 0;
    });
  }, [adapters, proxyRunning, proxyTelemetry]);

  const pathAvailabilityMessage = useMemo(() => {
    if (connectedCount === 0) {
      return "No connected adapters available. Connect Wi-Fi, Ethernet, or USB tethering.";
    }
    if (linksWithSessionTraffic.length >= 2) {
      return `Traffic observed on ${linksWithSessionTraffic.length} links this session (${linksWithSessionTraffic.map((a) => a.interfaceName).join(", ")}).`;
    }
    if (connectedCount === 1) {
      return `Single-link availability (${connectedAdapters[0].adapter.interfaceName}): failover and multi-link distribution need a second connected link.`;
    }
    if (linksWithSessionTraffic.length === 1) {
      return `${connectedCount} links connected; current-session proxy traffic observed only on ${linksWithSessionTraffic[0].interfaceName}.`;
    }
    return `${connectedCount} connected links eligible — new connections distribute across links once app traffic starts.`;
  }, [connectedAdapters, connectedCount, linksWithSessionTraffic]);

  // Single primary action state machine for Local load balancing
  const localPrimaryAction: "none" | "refresh" | "test" | "start_proxy" | "setup_app" = useMemo(() => {
    if (!nativeRuntime || bondingMode !== "DIRECT_PROXY") return "none";
    if (!proxyRunning) {
      if (connectedCount === 0) return "refresh";
      if (passedConnectedCount > 0) return "start_proxy";
      return "test";
    }
    if (appTrafficPhase === "running_zero") return "setup_app";
    return "none";
  }, [
    appTrafficPhase,
    bondingMode,
    connectedCount,
    nativeRuntime,
    passedConnectedCount,
    proxyRunning,
  ]);

  const hasTestedAnyConnected = passedConnectedCount > 0 || failedConnectedCount > 0;
  const testActionLabel = isAnyAdapterTesting
    ? "Testing…"
    : hasTestedAnyConnected
      ? "Retest connections"
      : "Test connections";

  const canStartProxy = nativeRuntime && !proxyLoading && (connectedCount > 0 || Boolean(proxyTelemetry?.isRunning));

  const modeBStatusInfo: { label: string; variation: StatusVariation } = !nativeRuntime
    ? { label: "Unavailable", variation: "idle" }
    : isRelayError
      ? { label: "Failed", variation: "danger" }
      : isConnected
        ? { label: isBonded ? "Multi-WAN Bonded" : "Single-WAN Tunnel", variation: "ok" }
        : isConnecting || bondingLoading
          ? { label: "Connecting…", variation: "warn" }
          : isDegraded
            ? { label: "Degraded", variation: "warn" }
            : isRelayConfigured
              ? { label: "Ready", variation: "idle" }
              : { label: "Not configured", variation: "idle" };

  const proxyLiveThroughputMbps = liveProxyRates.rxMbps + liveProxyRates.txMbps;

  return (
    <PageContainer className="gap-3.5 px-5 py-4 pb-8">
      {/* Header + Visually Distinct Mode Switch */}
      <section className="rounded-2xl border border-charcoal-600 bg-surface px-4 py-3 shadow-panel">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-2">
              <h1 className="text-xl font-bold tracking-tight text-ink-primary">Internet Bonding</h1>
              <Badge
                tone={
                  bondingMode === "DIRECT_PROXY"
                    ? proxyRunning
                      ? "ok"
                      : proxyError
                        ? "danger"
                        : "neutral"
                    : modeBStatusInfo.variation === "ok"
                      ? "ok"
                      : modeBStatusInfo.variation === "danger"
                        ? "danger"
                        : modeBStatusInfo.variation === "warn"
                          ? "warn"
                          : "neutral"
                }
                className="rounded-full"
              >
                {bondingMode === "DIRECT_PROXY"
                  ? `Local load balancing · ${proxyStatusInfo.label}`
                  : `Relay bonding · ${modeBStatusInfo.label}`}
              </Badge>
            </div>
            <p className="mt-1 text-xs text-ink-secondary">
              {bondingMode === "DIRECT_PROXY"
                ? "Local load balancing distributes new app connections across eligible links; a single connection uses one link."
                : "Relay bonding tunnels traffic through a remote MultiNet relay server for packet-level aggregation."}
            </p>
          </div>

          {/* Segmented Mode Switch (styled distinctly from CTA buttons) */}
          <div
            className="inline-flex shrink-0 items-center rounded-xl border border-charcoal-600 bg-charcoal-800 p-1"
            role="group"
            aria-label="Bonding mode selector"
          >
            <button
              type="button"
              aria-pressed={bondingMode === "DIRECT_PROXY"}
              onClick={() => setBondingMode("DIRECT_PROXY")}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-blue",
                bondingMode === "DIRECT_PROXY"
                  ? "border border-charcoal-600 bg-surface font-semibold text-ink-primary shadow-sm"
                  : "border border-transparent font-medium text-ink-secondary hover:text-ink-primary"
              )}
            >
              <IconBonding size={13} />
              <span>Local load balancing</span>
            </button>
            <button
              type="button"
              aria-pressed={bondingMode === "RELAY_TUNNEL"}
              onClick={() => setBondingMode("RELAY_TUNNEL")}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-lg px-3 py-1.5 text-xs transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-blue",
                bondingMode === "RELAY_TUNNEL"
                  ? "border border-charcoal-600 bg-surface font-semibold text-ink-primary shadow-sm"
                  : "border border-transparent font-medium text-ink-secondary hover:text-ink-primary"
              )}
            >
              <IconShield size={13} />
              <span>Relay bonding</span>
            </button>
          </div>
        </div>

        {/* Runtime Notice / Telemetry Freshness Alert */}
        {!nativeRuntime ? (
          <div className="mt-2.5">
            <IntegrationNotice>{previewMessage}</IntegrationNotice>
          </div>
        ) : (discoveryError || isTelemetryStale) && bondingMode === "DIRECT_PROXY" ? (
          <div className="mt-2.5 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-status-danger/35 bg-status-danger/10 px-3 py-2 text-xs text-ink-primary">
            <div className="flex items-center gap-2">
              <IconAlert size={14} className="shrink-0 text-status-danger" />
              <span>
                <strong className="font-semibold text-status-danger">Telemetry attention:</strong>{" "}
                {discoveryError || "Telemetry snapshot is stale (no fresh update for over 10s)."}
              </span>
            </div>
            <Button size="sm" onClick={() => void refreshData()} disabled={refreshing}>
              Retry refresh
            </Button>
          </div>
        ) : null}
      </section>

      {/* Section 1: Connections (Directly below header) */}
      <section aria-label="Connections">
        <div className="rounded-2xl border border-charcoal-600 bg-surface shadow-panel overflow-hidden">
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-charcoal-600/80 px-4 py-2.5">
            <div className="flex flex-wrap items-center gap-2.5">
              <h2 className="text-sm font-semibold text-ink-primary">Connections</h2>
              <span className="text-xs text-ink-secondary">{connectionsSummaryText}</span>
            </div>

            <div className="flex flex-wrap items-center gap-2">
              <Button
                variant={localPrimaryAction === "refresh" ? "primary" : "secondary"}
                size="sm"
                onClick={() => void refreshData()}
                disabled={!nativeRuntime || refreshing}
              >
                {refreshing ? "Refreshing…" : "Refresh adapters"}
              </Button>
              <Button
                variant={localPrimaryAction === "test" ? "primary" : "secondary"}
                size="sm"
                onClick={() => void handleTestWanPaths()}
                disabled={!nativeRuntime || isAnyAdapterTesting || connectedCount === 0}
                disabledReason={
                  !nativeRuntime
                    ? previewMessage
                    : connectedCount === 0
                      ? "Connect at least one network adapter before testing."
                      : "Reachability test in progress."
                }
              >
                {testActionLabel}
              </Button>
            </div>
          </div>

          {adapters.length === 0 ? (
            <div className="px-4 py-5 text-center">
              <p className="text-sm font-medium text-ink-primary">
                {nativeRuntime ? "No physical network adapters detected." : "Adapter discovery unavailable in browser preview."}
              </p>
              <p className="mt-1 text-xs text-ink-secondary">
                A connected adapter is needed to test Internet reachability or start the proxy. Connect Wi-Fi, Ethernet, or USB tethering, then click Refresh adapters.
              </p>
            </div>
          ) : (
            <div className="divide-y divide-charcoal-600/75">
              {adapterStates.map(({ adapter, testState }) => {
                const pid = adapter.pathId;
                const connBadge = connectivityBadgeProps(testState.status);
                const isExcluded = excluded.has(pid);
                const confirmedSpeedTest = findConfirmedSpeedTest(adapter.interfaceId, speedHistory);

                return (
                  <div
                    key={adapter.interfaceId}
                    data-adapter-id={adapter.interfaceId}
                    className={cn(
                      "px-4 py-2.5 transition",
                      adapter.linkState === "connected" ? "bg-surface" : "bg-charcoal-800/55"
                    )}
                  >
                    <div className="flex flex-wrap items-center justify-between gap-3">
                      {/* Fact 1: Adapter name + physical link status + negotiated link speed */}
                      <div className="flex min-w-[220px] items-center gap-2.5">
                        <span
                          aria-hidden="true"
                          className={cn(
                            "flex h-8 w-8 shrink-0 items-center justify-center rounded-lg border",
                            adapter.linkState === "connected"
                              ? "border-accent-cyan/30 bg-accent-cyan/10 text-accent-cyan"
                              : "border-charcoal-600 bg-charcoal-800 text-ink-muted"
                          )}
                        >
                          {adapter.kind === "wifi" ? <IconWifi size={15} /> : <IconBonding size={15} />}
                        </span>
                        <div className="min-w-0">
                          <div className="truncate text-sm font-semibold text-ink-primary">
                            {adapter.interfaceName}
                          </div>
                          <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
                            <span
                              className={cn(
                                "inline-flex items-center gap-1 font-medium",
                                adapter.linkState === "connected"
                                  ? "text-status-ok"
                                  : adapter.linkState === "disconnected"
                                    ? "text-status-danger"
                                    : "text-ink-muted"
                              )}
                            >
                              <span
                                aria-hidden="true"
                                className={cn(
                                  "h-1.5 w-1.5 rounded-full",
                                  adapter.linkState === "connected"
                                    ? "bg-status-ok"
                                    : adapter.linkState === "disconnected"
                                      ? "bg-status-danger"
                                      : "bg-status-idle"
                                )}
                              />
                              {adapter.linkState === "connected"
                                ? "Connected"
                                : adapter.linkState === "disconnected"
                                  ? "Disconnected"
                                  : "Unavailable"}
                            </span>
                            <span aria-hidden="true" className="text-ink-muted">·</span>
                            <span
                              className="cursor-help text-ink-secondary underline decoration-dotted decoration-ink-muted/60 underline-offset-2"
                              title="Negotiated local adapter hardware link rate with your router or USB device — not actual Internet speed."
                            >
                              Link rate (hardware):
                            </span>
                            <span className="font-mono font-medium text-ink-primary">
                              {adapter.negotiatedLinkRateBps !== null
                                ? `${(adapter.negotiatedLinkRateBps / 1_000_000).toFixed(0)} Mbps`
                                : "Unavailable"}
                            </span>
                            <span className="text-[10px] text-ink-muted">(local link, not Internet speed)</span>
                            {confirmedSpeedTest && (
                              <>
                                <span aria-hidden="true" className="text-ink-muted">·</span>
                                <span className="text-ink-secondary">
                                  Last speed test:{" "}
                                  <span className="font-mono font-medium text-ink-primary">
                                    {confirmedSpeedTest.downloadMbps.toFixed(1)} Mbps
                                  </span>{" "}
                                  ({confirmedSpeedTest.timestampLabel})
                                </span>
                              </>
                            )}
                          </div>
                        </div>
                      </div>

                      {/* Fact 2: Independent Internet reachability test result */}
                      <div className="flex flex-wrap items-center gap-3">
                        <div className="flex flex-col items-start sm:items-end">
                          <div className="flex items-center gap-1.5">
                            <span className="text-[11px] text-ink-secondary">Internet test:</span>
                            <Badge tone={connBadge.tone} className="rounded-full">
                              <span aria-hidden="true" className={cn("h-1.5 w-1.5 rounded-full", connBadge.dotClass)} />
                              <span>
                                {connBadge.label}
                                {testState.status === "passed" && testState.rttMs !== null
                                  ? ` (${testState.rttMs.toFixed(0)} ms)`
                                  : ""}
                              </span>
                            </Badge>
                          </div>

                          {testState.status === "passed" && (
                            <span className="mt-0.5 text-[11px] text-status-ok">
                              Reached {testState.target || testTarget.trim()}
                            </span>
                          )}
                          {testState.status === "failed" && testState.reason && (
                            <span
                              className="mt-0.5 max-w-xs truncate text-[11px] text-status-danger"
                              title={testState.reason}
                            >
                              {testState.reason}
                            </span>
                          )}
                          {testState.status === "unavailable" && testState.reason && (
                            <span
                              className="mt-0.5 max-w-xs truncate text-[11px] text-status-warn"
                              title={testState.reason}
                            >
                              {testState.reason}
                            </span>
                          )}
                        </div>

                        {bondingMode === "RELAY_TUNNEL" && (
                          <Button
                            size="sm"
                            variant="secondary"
                            onClick={() => void toggleExclude(pid, adapter.interfaceName)}
                          >
                            {isExcluded ? "Include" : "Exclude"}
                          </Button>
                        )}
                      </div>
                    </div>

                    {/* Collapsed Advanced details per adapter */}
                    <details className="mt-1.5">
                      <summary className="inline-flex cursor-pointer select-none items-center gap-1 text-[11px] font-medium text-ink-secondary hover:text-ink-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-blue">
                        Advanced details
                      </summary>
                      <div className="mt-1.5 flex flex-wrap items-center justify-between gap-3 rounded-xl border border-charcoal-600 bg-charcoal-800/60 px-3 py-2 font-mono text-[11px] text-ink-secondary">
                        <div className="grid gap-x-5 gap-y-1 sm:grid-cols-2 lg:grid-cols-3">
                          <div>IP: <span className="text-ink-primary">{adapter.localIp || "None"}</span></div>
                          <div>Gateway: <span className="text-ink-primary">{adapter.gatewayIp || "None"}</span></div>
                          <div>Interface index: <span className="text-ink-primary">#{adapter.interfaceIndex}</span></div>
                          <div className="truncate">Adapter ID: <span className="text-ink-primary">{adapter.interfaceId}</span></div>
                          <div>MAC / MTU: <span className="text-ink-primary">{adapter.macAddress || "—"} · {adapter.mtu ?? "—"}</span></div>
                          <div>
                            Socket binding: <span className="text-ink-primary">Win32 IP_UNICAST_IF</span>
                            {testState.status === "passed" && testState.ipUnicastIfVerified ? " (verified)" : ""}
                          </div>
                        </div>
                        <Button
                          size="sm"
                          variant="secondary"
                          onClick={() => void handleTestWanPaths([adapter.interfaceId])}
                          disabled={
                            !nativeRuntime ||
                            isAnyAdapterTesting ||
                            adapter.linkState !== "connected" ||
                            !adapter.localIp
                          }
                        >
                          {testState.status === "testing" ? "Testing…" : "Test adapter"}
                        </Button>
                      </div>
                    </details>
                  </div>
                );
              })}
            </div>
          )}

          {failedConnectedCount > 0 && !isAnyAdapterTesting && (
            <div className="border-t border-charcoal-600/75 bg-status-warn/10 px-4 py-2 text-xs text-ink-secondary">
              Reachability check did not complete on {failedConnectedCount} connected adapter
              {failedConnectedCount === 1 ? "" : "s"}. Physical link status and Start proxy remain available independently.
            </div>
          )}
        </div>
      </section>

      {/* Section 2A: App traffic (Local load balancing) */}
      {bondingMode === "DIRECT_PROXY" && (
        <section aria-label="App traffic">
          <div className="rounded-2xl border border-charcoal-600 bg-surface p-4 shadow-panel">
            {/* Compact Status & Actions Header */}
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-2">
                  <h2 className="text-sm font-semibold text-ink-primary">App traffic</h2>
                  <Badge
                    tone={
                      appTrafficPhase === "running_active"
                        ? "ok"
                        : appTrafficPhase === "running_idle" || appTrafficPhase === "running_zero"
                          ? "accent"
                          : appTrafficPhase === "error"
                            ? "danger"
                            : "neutral"
                    }
                    className="rounded-full"
                  >
                    {appTrafficPhase === "running_active"
                      ? `Proxy running · ${activeProxyFlows} active`
                      : appTrafficPhase === "running_idle"
                        ? "Proxy running · Idle"
                        : appTrafficPhase === "running_zero"
                          ? "Proxy running · Waiting for app traffic"
                          : appTrafficPhase === "error"
                            ? "Proxy error"
                            : appTrafficPhase === "stopped"
                              ? "Proxy stopped"
                              : "Unavailable"}
                  </Badge>
                </div>

                <p className="mt-1 text-xs text-ink-secondary">
                  {appTrafficPhase === "stopped" &&
                    (connectedCount === 0
                      ? "Proxy stopped. Connect at least one network adapter above before starting local load balancing."
                      : passedConnectedCount > 0
                        ? "Proxy stopped. Connected link verified — start the local proxy so apps can use it."
                        : "Proxy stopped. Test your connections or start the proxy to listen on the local endpoint.")}
                  {appTrafficPhase === "running_zero" &&
                    `Waiting for app traffic on ${liveEndpoint}. A proxy-capable app must use this local endpoint before traffic appears here.`}
                  {appTrafficPhase === "running_active" &&
                    `Live proxy traffic active: ${activeProxyFlows} active connection${activeProxyFlows === 1 ? "" : "s"} (${sessionTotalFlows} session total · ${formatBytes(sessionTotalBytes)} transferred).`}
                  {appTrafficPhase === "running_idle" &&
                    `Waiting for app traffic. Retained session totals: ${sessionTotalFlows} flow${sessionTotalFlows === 1 ? "" : "s"} (${sessionSocks5Flows} SOCKS5 · ${sessionHttpFlows} HTTP CONNECT · ${formatBytes(sessionRxBytes)} down · ${formatBytes(sessionTxBytes)} up).`}
                  {appTrafficPhase === "error" && (proxyError || "Local proxy failed to start or report status.")}
                  {appTrafficPhase === "unavailable" && "Native desktop runtime required to run the local proxy."}
                </p>

                {proxyRunning && (
                  <p className="mt-1 text-[11px] text-ink-muted">{pathAvailabilityMessage}</p>
                )}
              </div>

              <div className="flex flex-wrap items-center gap-2 shrink-0">
                {!proxyRunning ? (
                  <Button
                    size="sm"
                    variant={localPrimaryAction === "start_proxy" ? "primary" : "secondary"}
                    onClick={() => void handleToggleProxy()}
                    disabled={!canStartProxy}
                    disabledReason={
                      !nativeRuntime
                        ? previewMessage
                        : connectedCount === 0
                          ? "Connect at least one network adapter first."
                          : "Starting proxy…"
                    }
                  >
                    {proxyLoading ? "Starting proxy…" : "Start proxy"}
                  </Button>
                ) : (
                  <>
                    <Button
                      size="sm"
                      variant={localPrimaryAction === "setup_app" ? "primary" : "secondary"}
                      aria-expanded={showSetup}
                      onClick={() => setShowSetup((v) => !v)}
                    >
                      {showSetup ? "Hide setup" : "Set up an app"}
                    </Button>
                    <Button
                      size="sm"
                      variant="secondary"
                      onClick={() => void handleToggleProxy()}
                      disabled={!nativeRuntime || proxyLoading}
                    >
                      {proxyLoading ? "Stopping proxy…" : "Stop proxy"}
                    </Button>
                  </>
                )}
              </div>
            </div>

            {/* Mode A Usage Profile Selector (Download / Streaming) */}
            <div className="mt-3 rounded-xl border border-charcoal-600/80 bg-field/40 p-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="text-xs font-semibold text-ink-primary">Usage profile</div>
                <Badge tone={usageProfile === "streaming" ? "accent" : "neutral"}>
                  Active: {formatUsageProfileLabel(usageProfile)}
                </Badge>
              </div>
              <div
                role="radiogroup"
                aria-label="Usage profile"
                className="mt-2 grid gap-2 sm:grid-cols-2"
              >
                {(
                  [
                    {
                      id: "download" as const,
                      label: "Download",
                      helper: "Best speed for downloads and large files.",
                    },
                    {
                      id: "streaming" as const,
                      label: "Streaming",
                      helper: "Smoother video and calls, may reduce peak speed.",
                    },
                  ] as const
                ).map((option) => {
                  const selected = usageProfile === option.id;
                  return (
                    <button
                      key={option.id}
                      type="button"
                      role="radio"
                      aria-checked={selected}
                      disabled={!nativeRuntime || usageProfileSaving}
                      onClick={() => void handleSelectUsageProfile(option.id)}
                      className={cn(
                        "rounded-lg border px-3 py-2 text-left transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-cyan/60 disabled:cursor-not-allowed disabled:opacity-60",
                        selected
                          ? "border-accent-blue bg-accent-blue/15 text-ink-primary shadow-sm"
                          : "border-charcoal-600 bg-surface text-ink-secondary hover:border-charcoal-500 hover:text-ink-primary"
                      )}
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-xs font-semibold">{option.label}</span>
                        {selected && (
                          <span className="text-[10px] font-medium text-accent-cyan">Selected</span>
                        )}
                      </div>
                      <p className="mt-0.5 text-[11px] text-ink-secondary">{option.helper}</p>
                    </button>
                  );
                })}
              </div>
              <p className="mt-2 text-[11px] text-ink-muted">
                Single-file downloads use one connection and run at the speed of one link; speed gain applies to multiple connections.
              </p>
              <p className="mt-1 text-[11px] text-ink-muted">
                Games usually ignore local proxy settings and keep using your normal OS route directly (no gaming boost claim).
              </p>
              {proxyTelemetry && (proxyTelemetry.boostPaused || proxyTelemetry.phoneBlocked100 || proxyTelemetry.phoneWarn80 || (proxyTelemetry.bypassRoutedFlows ?? 0) > 0 || (proxyTelemetry.activeAffinityDomains ?? 0) > 0) && (
                <div className="mt-2 flex flex-wrap items-center gap-2 border-t border-charcoal-600/60 pt-2 text-[11px] text-ink-secondary">
                  {proxyTelemetry.boostPaused && (
                    <Badge tone="warn">
                      {proxyTelemetry.boostPauseReason ?? "Boost paused: no gain right now"}
                    </Badge>
                  )}
                  {proxyTelemetry.phoneBlocked100 ? (
                    <Badge tone="warn">Phone data 100% cap reached (Wi-Fi only)</Badge>
                  ) : proxyTelemetry.phoneWarn80 ? (
                    <Badge tone="warn">
                      Phone data {Math.round(proxyTelemetry.phoneUsagePct ?? 80)}% of limit
                    </Badge>
                  ) : null}
                  <span>Affinity domains: {proxyTelemetry.activeAffinityDomains ?? 0}</span>
                  <span>· Safe-site Wi-Fi flows: {proxyTelemetry.bypassRoutedFlows ?? 0}</span>
                  <span>· Recent error rate: {(proxyTelemetry.recentErrorRatePct ?? 0).toFixed(1)}%</span>
                </div>
              )}
            </div>

            {/* Live Throughput, Download/Upload, and Chart ONLY when session traffic has been observed */}
            {(appTrafficPhase === "running_active" || appTrafficPhase === "running_idle") && (
              <div className="mt-3 grid items-center gap-4 border-t border-charcoal-600/80 pt-3 md:grid-cols-[116px_1fr]">
                <div className="relative mx-auto flex h-24 w-24 items-center justify-center">
                  <svg viewBox="0 0 120 120" className="h-full w-full -rotate-90" aria-hidden="true">
                    <defs>
                      <linearGradient id="compactRingGrad" x1="0%" y1="0%" x2="100%" y2="100%">
                        <stop offset="0%" stopColor="#10B981" />
                        <stop offset="55%" stopColor="#0EA5E9" />
                        <stop offset="100%" stopColor="#2563EB" />
                      </linearGradient>
                    </defs>
                    <circle cx="60" cy="60" r="50" stroke="currentColor" className="text-charcoal-600" strokeWidth="8" fill="none" />
                    <circle
                      cx="60"
                      cy="60"
                      r="50"
                      stroke="url(#compactRingGrad)"
                      strokeWidth="8"
                      strokeLinecap="round"
                      fill="none"
                    />
                  </svg>
                  <div className="absolute inset-0 flex flex-col items-center justify-center text-center px-2">
                    <IconShield size={15} className="text-accent-blue" />
                    <span className="mt-0.5 text-[11px] font-semibold text-ink-primary leading-tight">
                      {activeProxyFlows > 0 ? "Routing" : "Idle"}
                    </span>
                    <span className="text-[10px] text-ink-muted">{activeProxyFlows} active</span>
                  </div>
                </div>

                <div className="flex min-w-0 flex-col gap-2">
                  <div className="flex flex-wrap items-center justify-between gap-3">
                    <div>
                      <div className="flex flex-wrap items-center gap-1.5 text-[11px] font-medium text-ink-secondary">
                        <span>Live proxy throughput</span>
                        <span className="text-[10px] font-normal text-ink-muted">
                          (real-time {liveEndpoint} app traffic)
                        </span>
                      </div>
                      <div className="flex items-baseline gap-1.5">
                        <span className="font-mono tabular-nums text-2xl font-bold text-ink-primary">
                          {proxyLiveThroughputMbps.toFixed(1)}
                        </span>
                        <span className="text-sm font-semibold text-ink-secondary">Mbps</span>
                      </div>
                      <div className="text-[11px] text-ink-muted font-mono">
                        {sessionTotalFlows} session total ({sessionSocks5Flows} SOCKS5 · {sessionHttpFlows} HTTP CONNECT)
                      </div>
                    </div>

                    <div className="flex flex-wrap items-center gap-2.5">
                      <div className="rounded-xl border border-status-ok/30 bg-status-ok/10 px-3 py-1.5">
                        <div className="text-[10px] font-semibold uppercase text-status-ok">Download</div>
                        <div className="font-mono tabular-nums text-xs font-bold text-ink-primary">
                          {liveProxyRates.rxMbps.toFixed(1)} Mbps
                        </div>
                        <div className="font-mono text-[10px] text-ink-secondary">
                          {formatBytes(sessionRxBytes)} session
                        </div>
                      </div>

                      <div className="rounded-xl border border-accent-indigo/30 bg-accent-indigo/10 px-3 py-1.5">
                        <div className="text-[10px] font-semibold uppercase text-accent-indigo">Upload</div>
                        <div className="font-mono tabular-nums text-xs font-bold text-ink-primary">
                          {liveProxyRates.txMbps.toFixed(1)} Mbps
                        </div>
                        <div className="font-mono text-[10px] text-ink-secondary">
                          {formatBytes(sessionTxBytes)} session
                        </div>
                      </div>
                    </div>
                  </div>

                  <Sparkline
                    active={proxyThroughputHistory.length > 0}
                    history={proxyThroughputHistory}
                    currentSpeedMbps={proxyLiveThroughputMbps}
                  />
                </div>
              </div>
            )}

            {/* Collapsible Setup Details Panel (collapsed by default) */}
            {showSetup && proxyRunning && (
              <div className="mt-4 space-y-3 border-t border-charcoal-600/80 pt-3">
                <div className="grid gap-3 md:grid-cols-2">
                  <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-charcoal-600 bg-charcoal-800/60 px-3.5 py-2.5">
                    <div className="min-w-0">
                      <div className="text-[11px] font-semibold uppercase tracking-wider text-ink-secondary">
                        SOCKS5 Protocol (TCP / HTTP / HTTPS)
                      </div>
                      <code className="mt-0.5 block font-mono text-xs font-semibold text-accent-cyan break-all">
                        {socks5Endpoint}
                      </code>
                    </div>
                    <Button
                      size="sm"
                      variant="secondary"
                      aria-label="Copy SOCKS5 endpoint"
                      onClick={() => void handleCopy("socks5", socks5Endpoint, "SOCKS5 endpoint")}
                      icon={copiedKey === "socks5" ? <IconCheck size={12} className="text-status-ok" /> : undefined}
                    >
                      {copiedKey === "socks5" ? "Copied" : "Copy SOCKS5"}
                    </Button>
                  </div>

                  <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-charcoal-600 bg-charcoal-800/60 px-3.5 py-2.5">
                    <div className="min-w-0">
                      <div className="text-[11px] font-semibold uppercase tracking-wider text-ink-secondary">
                        HTTP CONNECT Protocol (HTTPS tunneling)
                      </div>
                      <code className="mt-0.5 block font-mono text-xs font-semibold text-accent-cyan break-all">
                        {httpEndpoint}
                      </code>
                    </div>
                    <Button
                      size="sm"
                      variant="secondary"
                      aria-label="Copy HTTP CONNECT endpoint"
                      onClick={() => void handleCopy("http", httpEndpoint, "HTTP CONNECT endpoint")}
                      icon={copiedKey === "http" ? <IconCheck size={12} className="text-status-ok" /> : undefined}
                    >
                      {copiedKey === "http" ? "Copied" : "Copy HTTP CONNECT"}
                    </Button>
                  </div>
                </div>

                <div className="grid gap-3 lg:grid-cols-2">
                  <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/45 p-3">
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-xs font-semibold text-ink-primary">Windows PowerShell (SOCKS5)</span>
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label="Copy PowerShell command"
                        onClick={() => void handleCopy("ps", psCommand, "PowerShell command")}
                      >
                        {copiedKey === "ps" ? "Copied" : "Copy"}
                      </Button>
                    </div>
                    <code className="mt-1 block overflow-x-auto whitespace-pre-wrap break-all font-mono text-[11px] text-status-ok">
                      {psCommand}
                    </code>
                  </div>

                  <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/45 p-3">
                    <div className="flex items-center justify-between gap-2">
                      <span className="text-xs font-semibold text-ink-primary">Windows CMD (HTTP CONNECT)</span>
                      <Button
                        size="sm"
                        variant="ghost"
                        aria-label="Copy CMD command"
                        onClick={() => void handleCopy("cmd", cmdCommand, "CMD command")}
                      >
                        {copiedKey === "cmd" ? "Copied" : "Copy"}
                      </Button>
                    </div>
                    <code className="mt-1 block overflow-x-auto whitespace-pre-wrap break-all font-mono text-[11px] text-accent-cyan">
                      {cmdCommand}
                    </code>
                  </div>
                </div>

                {/* Advanced details (probe target + failover diagnostics) */}
                <details className="rounded-xl border border-charcoal-600 bg-charcoal-800/40 px-3.5 py-2.5">
                  <summary className="cursor-pointer select-none text-xs font-semibold text-ink-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-blue">
                    Advanced details
                  </summary>
                  <div className="mt-3 space-y-3 text-xs text-ink-secondary">
                    <div className="flex flex-wrap items-center justify-between gap-3">
                      <label htmlFor="wan-test-target" className="text-xs font-medium text-ink-primary">
                        Connectivity probe target (IP:port):
                      </label>
                      <input
                        id="wan-test-target"
                        type="text"
                        value={testTarget}
                        onChange={(e) => setTestTarget(e.target.value)}
                        placeholder="1.1.1.1:53"
                        className="h-8 w-44 rounded-lg border border-charcoal-600 bg-field px-2.5 font-mono text-xs text-ink-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-blue"
                      />
                    </div>

                    <div className="grid gap-2 sm:grid-cols-4 text-center">
                      <div className="rounded-lg border border-charcoal-600 bg-surface p-2">
                        <div className="text-[10px] uppercase text-ink-muted">Failovers</div>
                        <div className="font-mono text-sm font-bold text-ink-primary">
                          {hasValidProxyTelemetry ? proxyTelemetry!.failoverEventsCount : "—"}
                        </div>
                      </div>
                      <div className="rounded-lg border border-charcoal-600 bg-surface p-2">
                        <div className="text-[10px] uppercase text-ink-muted">p50 switch</div>
                        <div className="font-mono text-sm font-bold text-accent-cyan">
                          {hasValidProxyTelemetry ? `${proxyTelemetry!.p50FailoverLatencyMs.toFixed(1)} ms` : "—"}
                        </div>
                      </div>
                      <div className="rounded-lg border border-charcoal-600 bg-surface p-2">
                        <div className="text-[10px] uppercase text-ink-muted">p95 switch</div>
                        <div className="font-mono text-sm font-bold text-status-ok">
                          {hasValidProxyTelemetry ? `${proxyTelemetry!.p95FailoverLatencyMs.toFixed(1)} ms` : "—"}
                        </div>
                      </div>
                      <div className="rounded-lg border border-charcoal-600 bg-surface p-2">
                        <div className="text-[10px] uppercase text-ink-muted">p99 switch</div>
                        <div className="font-mono text-sm font-bold text-ink-primary">
                          {hasValidProxyTelemetry ? `${proxyTelemetry!.p99FailoverLatencyMs.toFixed(1)} ms` : "—"}
                        </div>
                      </div>
                    </div>

                    {proxyTelemetry?.lastFailoverEvent && (
                      <div className="rounded-lg border border-status-ok/30 bg-status-ok/10 p-2.5 text-[11px]">
                        <strong className="text-ink-primary">Last failover:</strong>{" "}
                        {proxyTelemetry.lastFailoverEvent.failedAdapterName} &rarr;{" "}
                        {proxyTelemetry.lastFailoverEvent.fallbackAdapterName} (
                        {proxyTelemetry.lastFailoverEvent.detectionLatencyMs.toFixed(1)} ms) —{" "}
                        <span className="font-mono">{proxyTelemetry.lastFailoverEvent.reason}</span>
                      </div>
                    )}
                  </div>
                </details>
              </div>
            )}
          </div>
        </section>
      )}

      {/* Section 2A-2: Mode A Speed Comparison (Single-link vs Both together + per-adapter test traffic) */}
      {bondingMode === "DIRECT_PROXY" && (
        <section aria-label="Mode A speed comparison">
          <div className="rounded-2xl border border-charcoal-600 bg-surface p-4 shadow-panel">
            <div className="flex flex-wrap items-start justify-between gap-3">
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-2">
                  <h2 className="text-sm font-semibold text-ink-primary">Mode A speed comparison</h2>
                  <Badge tone={(comparisonReport?.usageProfile ?? usageProfile) === "streaming" ? "accent" : "neutral"} className="rounded-full">
                    Profile: {formatUsageProfileLabel(comparisonReport?.usageProfile ?? usageProfile)}
                  </Badge>
                  <Badge
                    tone={
                      comparisonRunning
                        ? "warn"
                        : comparisonError || comparisonReport?.status === "failed" || comparisonReport?.isSlowerThanBestSingle
                          ? "danger"
                          : comparisonReport?.status === "partial" ||
                              comparisonReport?.status === "single_link_only" ||
                              (comparisonReport?.speedGainPct !== null &&
                                comparisonReport?.speedGainPct !== undefined &&
                                comparisonReport.speedGainPct < 5)
                            ? "warn"
                            : comparisonReport?.status === "passed"
                              ? "ok"
                              : "neutral"
                    }
                    className="rounded-full"
                  >
                    {comparisonRunning
                      ? "Running 3-stage test…"
                      : comparisonError
                        ? "Test failed"
                        : comparisonReport
                          ? comparisonReport.verdictLabel
                          : "Not tested"}
                  </Badge>
                </div>
                <p className="mt-1 text-xs text-ink-secondary">
                  One test measures each connected adapter separately and both together via Mode A HTTP CONNECT, reporting actual Mbps and per-adapter traffic for the test.
                </p>
              </div>

              <div className="flex flex-wrap items-center gap-2 shrink-0">
                <Button
                  size="sm"
                  variant={comparisonReport ? "secondary" : "primary"}
                  onClick={() => void handleRunModeAComparison()}
                  disabled={!nativeRuntime || comparisonRunning || sustainedRunning || connectedCount === 0}
                  disabledReason={
                    !nativeRuntime
                      ? previewMessage
                      : connectedCount === 0
                        ? "Connect Wi-Fi or USB tethering before running the speed comparison."
                        : "A Mode A benchmark is already running."
                  }
                >
                  {comparisonRunning
                    ? "Measuring links…"
                    : comparisonReport
                      ? "Rerun Mode A speed test"
                      : "Run Mode A speed test"}
                </Button>
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() => void handleRunModeASustained()}
                  disabled={!nativeRuntime || sustainedRunning || comparisonRunning || connectedCount < 2}
                  disabledReason={
                    !nativeRuntime
                      ? previewMessage
                      : connectedCount < 2
                        ? "Connect both Wi-Fi and USB tethering to run the 30s sustained benchmark."
                        : "A Mode A benchmark is already running."
                  }
                >
                  {sustainedRunning
                    ? "Running 30s sustained…"
                    : sustainedReport
                      ? "Rerun 30s sustained test"
                      : "Run 30s sustained test"}
                </Button>
              </div>
            </div>

            {comparisonRunning && (
              <div className="mt-3 rounded-xl border border-accent-blue/30 bg-accent-blue/10 px-3.5 py-2.5 text-xs text-ink-primary">
                Running short benchmark: 3 repeated trials per condition (24 concurrent requests × 256 KB, plus 4×2 MB regression check) across each adapter, legacy Round-Robin, and adaptive Mode A…
              </div>
            )}

            {sustainedRunning && (
              <div className="mt-3 rounded-xl border border-accent-blue/30 bg-accent-blue/10 px-3.5 py-2.5 text-xs text-ink-primary">
                Running 30-second sustained throughput benchmark: 3 interleaved Adaptive Mode A and Pinned Simultaneous trial pairs (8 parallel streams, 512 KB verified chunks)…
              </div>
            )}

            {comparisonError && (
              <div className="mt-3 rounded-xl border border-status-danger/35 bg-status-danger/10 px-3.5 py-2.5 text-xs text-ink-primary">
                <strong className="font-semibold text-status-danger">Speed comparison error:</strong>{" "}
                {comparisonError}
              </div>
            )}

            {sustainedError && (
              <div className="mt-3 rounded-xl border border-status-danger/35 bg-status-danger/10 px-3.5 py-2.5 text-xs text-ink-primary">
                <strong className="font-semibold text-status-danger">30s sustained test error:</strong>{" "}
                {sustainedError}
              </div>
            )}

            {comparisonReport && (
              <div className="mt-3 space-y-3 border-t border-charcoal-600/80 pt-3">
                <div className="text-[11px] font-semibold uppercase tracking-wide text-ink-muted">
                  Short benchmark ({comparisonReport.sustainedRequests}×{formatBytes(comparisonReport.sustainedBytesPerRequest)} + {comparisonReport.streamsPerStage}×{formatBytes(comparisonReport.bytesPerStream)})
                </div>
                {/* Honest verdict + Estimated sum + Before vs After summary */}
                <div
                  className={cn(
                    "rounded-xl border px-3.5 py-2.5 text-xs",
                    comparisonReport.status === "failed" || comparisonReport.isSlowerThanBestSingle
                      ? "border-status-danger/35 bg-status-danger/10 text-ink-primary"
                      : comparisonReport.status === "partial" ||
                          comparisonReport.status === "single_link_only" ||
                          (comparisonReport.combinedMbps !== null && comparisonReport.combinedMbps < 5) ||
                          (comparisonReport.speedGainPct !== null && comparisonReport.speedGainPct < 5)
                        ? "border-status-warn/35 bg-status-warn/10 text-ink-primary"
                        : "border-status-ok/35 bg-status-ok/10 text-ink-primary"
                  )}
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="font-semibold">{comparisonReport.verdictLabel}</span>
                    <div className="flex flex-wrap items-center gap-3 font-mono text-[11px] font-semibold">
                      {comparisonReport.estimatedSumMbps !== null && (
                        <span className="text-ink-secondary">
                          Estimated sum: {comparisonReport.estimatedSumMbps.toFixed(1)} Mbps
                        </span>
                      )}
                      {comparisonReport.pinnedSimultaneousMbps !== null && (
                        <span className="text-ink-secondary">
                          Pinned simultaneous: {comparisonReport.pinnedSimultaneousMbps.toFixed(1)} Mbps
                        </span>
                      )}
                      {comparisonReport.fasterSingleMbps !== null &&
                        comparisonReport.combinedMbps !== null &&
                        comparisonReport.speedGainPct !== null &&
                        comparisonReport.speedDeltaMbps !== null && (
                          <span>
                            Net gain vs {comparisonReport.fasterSingleLabel}:{" "}
                            {comparisonReport.speedDeltaMbps >= 0 ? "+" : ""}
                            {comparisonReport.speedDeltaMbps.toFixed(1)} Mbps (
                            {comparisonReport.speedGainPct >= 0 ? "+" : ""}
                            {comparisonReport.speedGainPct.toFixed(1)}%)
                          </span>
                        )}
                    </div>
                  </div>
                  <p className="mt-0.5 text-ink-secondary">{comparisonReport.verdictDetail}</p>
                </div>

                {comparisonReport.egressIpAmbiguous && comparisonReport.egressIpWarning && (
                  <div className="rounded-xl border border-status-warn/40 bg-status-warn/10 px-3.5 py-2 text-xs text-ink-primary">
                    <strong className="font-semibold text-status-warn">Path attribution notice:</strong>{" "}
                    {comparisonReport.egressIpWarning}
                  </div>
                )}

                {/* Measured Speed Stages Grid (Single-link speeds + Combined Dual-WAN) */}
                <div className="grid gap-3 md:grid-cols-3">
                  {comparisonReport.stages.map((stage) => {
                    const isSlowerCombined =
                      stage.kind === "combined" && comparisonReport.isSlowerThanBestSingle;
                    const tone: StatusVariation =
                      stage.status === "failed" || isSlowerCombined
                        ? "danger"
                        : stage.status === "partial" || stage.isSlow
                          ? "warn"
                          : "ok";
                    const badgeLabel =
                      stage.status === "failed"
                        ? "Failed"
                        : stage.status === "partial"
                          ? "Partial"
                          : isSlowerCombined
                            ? "Slower than best link"
                            : stage.isSlow
                              ? "Slow (< 5 Mbps)"
                              : stage.kind === "single"
                                ? "Single-link speed"
                                : "Combined dual";

                    return (
                      <div
                        key={stage.id}
                        className="rounded-xl border border-charcoal-600 bg-charcoal-800/50 p-3"
                      >
                        <div className="flex items-start justify-between gap-2">
                          <div className="min-w-0">
                            <div className="truncate text-xs font-semibold text-ink-primary">
                              {stage.label}
                            </div>
                            <div className="text-[10px] text-ink-muted">
                              {stage.kind === "single"
                                ? `Single-link speed · median of ${stage.repeats}`
                                : `Combined dual (Adaptive Mode A) · median trial #${(stage.medianTrialIndex ?? 0) + 1} of ${stage.repeats}`}
                            </div>
                          </div>
                          <Badge tone={tone} className="rounded-full shrink-0">
                            {badgeLabel}
                          </Badge>
                        </div>

                        <div className="mt-2 flex items-baseline gap-1.5">
                          <span className="font-mono tabular-nums text-xl font-bold text-ink-primary">
                            {stage.mbps.toFixed(1)}
                          </span>
                          <span className="text-xs font-semibold text-ink-secondary">Mbps</span>
                          {stage.repeats > 1 && (
                            <span className="ml-1 font-mono text-[10px] text-ink-muted">
                              ({stage.minMbps.toFixed(1)}–{stage.maxMbps.toFixed(1)})
                            </span>
                          )}
                        </div>

                        <div className="mt-1.5 space-y-0.5 font-mono text-[10px] text-ink-secondary">
                          {stage.trialMbps.length > 1 && (
                            <div className="text-ink-muted">
                              Trials:{" "}
                              {stage.trialMbps.map((m) => m.toFixed(1)).join(" / ")} Mbps
                            </div>
                          )}
                          <div>
                            Verified payload: {formatBytes(stage.bytesDownloaded)} ·{" "}
                            {(stage.elapsedMs / 1000).toFixed(2)}s avg
                          </div>
                          <div>
                            Requests: {stage.succeededRequests}/{stage.totalRequests} OK
                            {stage.failedRequests > 0 || stage.incompleteRequests > 0
                              ? ` (${stage.failedRequests} failed, ${stage.incompleteRequests} incomplete)`
                              : ""}
                            {stage.observedEgressIps.length > 0
                              ? ` · IP: ${stage.observedEgressIps.join(", ")}`
                              : ""}
                          </div>
                          {stage.kind === "combined" && stage.perAdapterTraffic.length > 0 && (
                            <div className="pt-1 text-ink-muted">
                              All-trial split:{" "}
                              {stage.perAdapterTraffic
                                .map((t) => `${t.interfaceName} ${t.flows}f (${t.sharePct.toFixed(0)}%)`)
                                .join(" · ")}
                            </div>
                          )}
                        </div>

                        {stage.error && (
                          <div className="mt-1.5 text-[11px] text-status-danger">{stage.error}</div>
                        )}
                      </div>
                    );
                  })}
                </div>

                {/* Dual-Run Per-Adapter Contribution (same median trial basis so contributions sum to combined Mbps) */}
                {comparisonReport.dualRunPerAdapterTraffic.length > 0 && (() => {
                  const combinedStage = comparisonReport.stages.find((s) => s.kind === "combined");
                  const medianIdx = combinedStage?.medianTrialIndex ?? 0;
                  const medianTrial = combinedStage?.trials?.[medianIdx];
                  const contributionSumMbps = comparisonReport.dualRunPerAdapterTraffic.reduce(
                    (acc, r) => acc + r.contributionMbps,
                    0
                  );

                  return (
                    <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/40 p-3">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <div className="text-xs font-semibold text-ink-primary">
                          Dual-run downloaded payload &amp; contribution per adapter
                        </div>
                        <div className="font-mono text-[11px] font-semibold text-ink-primary">
                          {medianTrial
                            ? `${comparisonReport.dualRunPerAdapterTraffic.map((r) => `${r.interfaceName} ${r.contributionMbps.toFixed(1)} Mbps`).join(" + ")} = Combined ${contributionSumMbps.toFixed(1)} Mbps`
                            : "Scoped to dual-WAN Adaptive median trial"}
                        </div>
                      </div>
                      {medianTrial && (
                        <div className="mt-0.5 font-mono text-[10px] text-ink-muted">
                          Median trial #{medianTrial.trialIndex}: {formatBytes(medianTrial.verifiedPayloadBytes)} verified payload in {(medianTrial.sharedWallMs / 1000).toFixed(2)}s shared wall time (all-trial totals labeled separately above)
                        </div>
                      )}
                      <div className="mt-2 grid gap-2.5 sm:grid-cols-2">
                        {comparisonReport.dualRunPerAdapterTraffic.map((row) => (
                          <div
                            key={row.pathId}
                            className="rounded-lg border border-charcoal-600/80 bg-surface px-3 py-2"
                          >
                            <div className="flex items-center justify-between gap-2 text-xs">
                              <span className="font-semibold text-ink-primary">
                                {row.interfaceName}{" "}
                                <span className="font-mono text-[10px] font-normal text-ink-muted">
                                  ({row.localIp})
                                </span>
                              </span>
                              <span className="font-mono font-semibold text-accent-cyan">
                                Dual-link contribution: {row.contributionMbps.toFixed(1)} Mbps ({row.sharePct.toFixed(1)}%)
                              </span>
                            </div>
                            <div className="mt-1.5 h-1.5 w-full overflow-hidden rounded-full bg-charcoal-700">
                              <div
                                className="h-full rounded-full bg-accent-blue transition-all"
                                style={{ width: `${Math.min(100, Math.max(0, row.sharePct))}%` }}
                              />
                            </div>
                            <div className="mt-1.5 flex flex-wrap justify-between gap-2 font-mono text-[10px] text-ink-secondary">
                              <span>{row.flows} flows</span>
                              <span>
                                {formatBytes(row.attributedPayloadBytes)} payload ({formatBytes(row.rxBytes)} proxy rx)
                              </span>
                            </div>
                            {(row.activeTransferMs > 0 || row.idleGapMs > 0) && (
                              <div className="mt-1 flex flex-wrap justify-between gap-2 font-mono text-[10px] text-ink-muted">
                                <span>
                                  Active {(row.activeTransferMs / 1000).toFixed(2)}s · Idle {Math.round(row.idleGapMs)}ms (queued {Math.round(row.idleGapWhileQueuedMs)}ms)
                                </span>
                                <span>Connect avg {Math.round(row.avgConnectMs)}ms</span>
                              </div>
                            )}
                          </div>
                        ))}
                      </div>

                      {/* Individual Dual-WAN Trial Breakdown */}
                      {combinedStage?.trials && combinedStage.trials.length > 0 && (
                        <div className="mt-2.5 space-y-1 border-t border-charcoal-600/70 pt-2">
                          <div className="text-[10px] font-semibold uppercase tracking-wide text-ink-muted">
                            Individual dual-WAN trials (verified payload bits / shared wall time)
                          </div>
                          <div className="grid gap-1.5 sm:grid-cols-3">
                            {combinedStage.trials.map((trial, idx) => {
                              const isMedian = idx === combinedStage.medianTrialIndex;
                              const isSlowest =
                                idx === combinedStage.slowestTrialIndex &&
                                combinedStage.trials.length > 1 &&
                                !isMedian;
                              return (
                                <div
                                  key={trial.trialIndex}
                                  className={cn(
                                    "rounded-lg border px-2.5 py-1.5 font-mono text-[10px]",
                                    isMedian
                                      ? "border-accent-blue/50 bg-accent-blue/10 text-ink-primary"
                                      : "border-charcoal-600/70 bg-charcoal-900/40 text-ink-secondary"
                                  )}
                                >
                                  <div className="flex items-center justify-between gap-1 font-semibold">
                                    <span>
                                      Trial {trial.trialIndex}: {trial.mbps.toFixed(1)} Mbps
                                    </span>
                                    <span className="text-[9px] uppercase text-ink-muted">
                                      {isMedian ? "Median" : isSlowest ? "Slowest" : `${(trial.sharedWallMs / 1000).toFixed(2)}s`}
                                    </span>
                                  </div>
                                  <div className="mt-0.5 text-[10px] text-ink-muted">
                                    Wall {(trial.sharedWallMs / 1000).toFixed(2)}s · {trial.perAdapter.map((p) => `${p.interfaceName} ${p.contributionMbps.toFixed(1)} (${p.flows}f)`).join(" + ")}
                                  </div>
                                </div>
                              );
                            })}
                          </div>
                        </div>
                      )}
                    </div>
                  );
                })()}

                {/* Pinned Simultaneous Reference + Before (Round-Robin) vs After (Adaptive) + 4-Request Regression Check */}
                {(comparisonReport.pinnedSimultaneousStage ||
                  comparisonReport.legacyCombinedStage ||
                  comparisonReport.fourRequestBefore ||
                  comparisonReport.fourRequestAfter) && (
                  <div className="grid gap-2.5 sm:grid-cols-2 text-xs">
                    {comparisonReport.pinnedSimultaneousStage && (
                      <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/35 px-3 py-2 sm:col-span-2">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span className="font-semibold text-ink-primary">
                            Pinned simultaneous reference (independent worker pools, {comparisonReport.sustainedConcurrency} total streams)
                          </span>
                          <span className="font-mono text-[11px] font-semibold text-accent-cyan">
                            {comparisonReport.pinnedSimultaneousStage.mbps.toFixed(1)} Mbps median ({comparisonReport.pinnedSimultaneousStage.minMbps.toFixed(1)}–{comparisonReport.pinnedSimultaneousStage.maxMbps.toFixed(1)})
                          </span>
                        </div>
                        {comparisonReport.pinnedSimultaneousStage.medianTrialPerAdapterTraffic.length > 0 && (
                          <div className="mt-1 font-mono text-[10px] text-ink-secondary">
                            Median trial:{" "}
                            {comparisonReport.pinnedSimultaneousStage.medianTrialPerAdapterTraffic
                              .map((r) => `${r.interfaceName} ${r.contributionMbps.toFixed(1)} Mbps (${r.flows}f)`)
                              .join(" + ")}{" "}
                            = {comparisonReport.pinnedSimultaneousStage.mbps.toFixed(1)} Mbps
                          </div>
                        )}
                      </div>
                    )}
                    {comparisonReport.legacyCombinedStage && (
                      <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/35 px-3 py-2">
                        <div className="font-semibold text-ink-primary">
                          Scheduler before vs after ({comparisonReport.sustainedRequests}×{formatBytes(comparisonReport.sustainedBytesPerRequest)})
                        </div>
                        <div className="mt-1 font-mono text-[11px] text-ink-secondary">
                          Before (Round-Robin):{" "}
                          <span className="text-ink-primary font-semibold">
                            {comparisonReport.legacyCombinedStage.mbps.toFixed(1)} Mbps
                          </span>{" "}
                          &rarr; After (Adaptive):{" "}
                          <span className="text-ink-primary font-semibold">
                            {(comparisonReport.combinedMbps ?? 0).toFixed(1)} Mbps
                          </span>
                          {comparisonReport.beforeAfterGainPct !== null && (
                            <span
                              className={cn(
                                "ml-1.5 font-semibold",
                                comparisonReport.beforeAfterGainPct >= 0
                                  ? "text-status-ok"
                                  : "text-status-danger"
                              )}
                            >
                              ({comparisonReport.beforeAfterGainPct >= 0 ? "+" : ""}
                              {comparisonReport.beforeAfterGainPct.toFixed(1)}%)
                            </span>
                          )}
                        </div>
                      </div>
                    )}

                    {(comparisonReport.fourRequestBefore || comparisonReport.fourRequestAfter) && (
                      <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/35 px-3 py-2">
                        <div className="font-semibold text-ink-primary">
                          4-request regression check ({comparisonReport.streamsPerStage}×{formatBytes(comparisonReport.bytesPerStream)})
                        </div>
                        <div className="mt-1 font-mono text-[11px] text-ink-secondary">
                          Round-Robin:{" "}
                          <span className="text-ink-primary font-semibold">
                            {(comparisonReport.fourRequestBefore?.mbps ?? 0).toFixed(1)} Mbps
                          </span>{" "}
                          · Adaptive:{" "}
                          <span className="text-ink-primary font-semibold">
                            {(comparisonReport.fourRequestAfter?.mbps ?? 0).toFixed(1)} Mbps
                          </span>
                        </div>
                      </div>
                    )}
                  </div>
                )}
              </div>
            )}

            {/* Sustained 30-second throughput section (distinct from short benchmark) */}
            {sustainedReport && (() => {
              const medIdx = sustainedReport.adaptive.medianTrialIndex ?? 0;
              const medTrial = sustainedReport.adaptive.trials[medIdx];
              const medAdapters = sustainedReport.adaptive.medianTrialPerAdapter;
              const medSum = medAdapters.reduce((acc, r) => acc + r.contributionMbps, 0);
              return (
                <div className="mt-3 space-y-2.5 border-t border-charcoal-600/80 pt-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="text-[11px] font-semibold uppercase tracking-wide text-ink-muted">
                      Sustained throughput ({sustainedReport.durationSecs}s × {sustainedReport.repeats} trials · {sustainedReport.concurrency} streams)
                    </div>
                    <div className="font-mono text-[11px] font-semibold text-ink-primary">
                      {medAdapters.length > 0
                        ? `${medAdapters.map((r) => `${r.interfaceName} ${r.contributionMbps.toFixed(1)} Mbps`).join(" + ")} = Combined ${medSum.toFixed(1)} Mbps`
                        : `Combined ${sustainedReport.adaptive.medianMbps.toFixed(1)} Mbps`}
                    </div>
                  </div>

                  {sustainedReport.egressIpAmbiguous && sustainedReport.egressIpWarning && (
                    <div className="rounded-xl border border-status-warn/40 bg-status-warn/10 px-3.5 py-2 text-xs text-ink-primary">
                      <strong className="font-semibold text-status-warn">Sustained path notice:</strong>{" "}
                      {sustainedReport.egressIpWarning}
                    </div>
                  )}

                  <div className="grid gap-2.5 sm:grid-cols-2 text-xs">
                    <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/45 p-3">
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-semibold text-ink-primary">Adaptive Mode A ({sustainedReport.durationSecs}s avg)</span>
                        <Badge tone={sustainedReport.adaptive.medianMbps >= 50 ? "ok" : "warn"} className="rounded-full">
                          {sustainedReport.adaptive.medianMbps >= 50 ? "≥ 50 Mbps" : "Sustained"}
                        </Badge>
                      </div>
                      <div className="mt-1.5 flex items-baseline gap-1.5">
                        <span className="font-mono text-xl font-bold text-ink-primary">
                          {sustainedReport.adaptive.medianMbps.toFixed(1)}
                        </span>
                        <span className="text-xs font-semibold text-ink-secondary">Mbps</span>
                        <span className="ml-1 font-mono text-[10px] text-ink-muted">
                          ({sustainedReport.adaptive.minMbps.toFixed(1)}–{sustainedReport.adaptive.maxMbps.toFixed(1)})
                        </span>
                      </div>
                      <div className="mt-1 font-mono text-[10px] text-ink-secondary">
                        Median trial #{medTrial ? medTrial.trialIndex : 1}: {medTrial ? `${formatBytes(medTrial.verifiedWindowBytes)} in ${medTrial.durationSecs.toFixed(0)}s` : "—"} · 1s intervals ≥ 50 Mbps: {medTrial ? `${medTrial.secondsAtOrAbove50Mbps}/${medTrial.oneSecondMbps.length}` : "—"} (all trials: {sustainedReport.adaptive.totalSecondsAtOrAbove50Mbps}/{sustainedReport.adaptive.totalIntervals})
                      </div>
                    </div>

                    <div className="rounded-xl border border-charcoal-600 bg-charcoal-800/45 p-3">
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-semibold text-ink-primary">Pinned simultaneous ({sustainedReport.durationSecs}s ref)</span>
                        <Badge tone="neutral" className="rounded-full">Reference</Badge>
                      </div>
                      <div className="mt-1.5 flex items-baseline gap-1.5">
                        <span className="font-mono text-xl font-bold text-ink-primary">
                          {sustainedReport.pinnedSimultaneous.medianMbps.toFixed(1)}
                        </span>
                        <span className="text-xs font-semibold text-ink-secondary">Mbps</span>
                        <span className="ml-1 font-mono text-[10px] text-ink-muted">
                          ({sustainedReport.pinnedSimultaneous.minMbps.toFixed(1)}–{sustainedReport.pinnedSimultaneous.maxMbps.toFixed(1)})
                        </span>
                      </div>
                      <div className="mt-1 font-mono text-[10px] text-ink-secondary">
                        1s intervals ≥ 50 Mbps: {sustainedReport.pinnedSimultaneous.totalSecondsAtOrAbove50Mbps}/{sustainedReport.pinnedSimultaneous.totalIntervals} · USB/mobile data: {formatBytes(sustainedReport.totalMobileDataBytes)}
                      </div>
                    </div>
                  </div>

                  <div className="grid gap-1.5 sm:grid-cols-3 font-mono text-[10px]">
                    {sustainedReport.adaptive.trials.map((t, idx) => {
                      const refT = sustainedReport.pinnedSimultaneous.trials[idx];
                      return (
                        <div
                          key={t.trialIndex}
                          className={cn(
                            "rounded-lg border px-2.5 py-1.5",
                            idx === sustainedReport.adaptive.medianTrialIndex
                              ? "border-accent-blue/50 bg-accent-blue/10 text-ink-primary"
                              : "border-charcoal-600/70 bg-charcoal-900/40 text-ink-secondary"
                          )}
                        >
                          <div className="font-semibold">
                            Trial {t.trialIndex}: {t.mbps.toFixed(1)} Mbps ({t.secondsAtOrAbove50Mbps}/{t.oneSecondMbps.length}s ≥50)
                          </div>
                          <div className="text-ink-muted">
                            {t.perAdapter.map((p) => `${p.interfaceName} ${p.contributionMbps.toFixed(1)}`).join(" + ")} · Ref {refT ? `${refT.mbps.toFixed(1)}` : "—"} Mbps
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </div>
              );
            })()}
          </div>
        </section>
      )}

      {/* Section 2B: Relay bonding controls */}
      {bondingMode === "RELAY_TUNNEL" && (
        <section aria-label="Relay bonding">
          <div className="rounded-2xl border border-charcoal-600 bg-surface p-4 shadow-panel">
            <div className="flex flex-wrap items-start justify-between gap-3 border-b border-charcoal-600/80 pb-3">
              <div className="min-w-0 flex-1">
                <div className="flex flex-wrap items-center gap-2">
                  <h2 className="text-sm font-semibold text-ink-primary">Relay bonding</h2>
                  <Badge
                    tone={
                      modeBStatusInfo.variation === "ok"
                        ? "ok"
                        : modeBStatusInfo.variation === "danger"
                          ? "danger"
                          : modeBStatusInfo.variation === "warn"
                            ? "warn"
                            : "neutral"
                    }
                    className="rounded-full"
                  >
                    {modeBStatusInfo.label}
                  </Badge>
                </div>
                <p className="mt-1 text-xs text-ink-secondary">
                  {isConnected
                    ? `Connected to relay ${bondingStatus?.relayEndpoint || relayEndpoint} with ${activeSubflowCount} authenticated link${activeSubflowCount === 1 ? "" : "s"}.`
                    : isConnecting
                      ? `Negotiating authenticated session with ${relayEndpoint}…`
                      : isRelayError
                        ? bondingError || bondingStatus?.lastEvent?.reason || "Relay connection failed."
                        : !isRelayConfigured
                          ? "Relay endpoint not configured. Set a reachable relay IP:port before connecting."
                          : `Ready to connect to relay ${relayEndpoint.trim()}.`}
                </p>
              </div>

              <div className="flex flex-wrap items-center gap-2 shrink-0">
                {nativeRuntime && (
                  <select
                    aria-label="Relay scheduling strategy"
                    value={strategy}
                    onChange={(e) => void handleStrategyChange(e.target.value)}
                    className="h-8 rounded-lg border border-charcoal-600 bg-field px-2.5 text-xs font-mono text-ink-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-blue"
                  >
                    <option value="WEIGHTED_AGGREGATION">Weighted Aggregation</option>
                    <option value="FAILOVER">Failover Only</option>
                    <option value="LATENCY_OPTIMIZED">Latency Optimized</option>
                    <option value="COST_AWARE">Cost Aware</option>
                  </select>
                )}

                {nativeRuntime &&
                  (isConnected || isConnecting ? (
                    <Button variant="danger" size="sm" onClick={() => void handleStopBonding()} disabled={bondingLoading}>
                      {isConnecting ? "Cancel" : "Disconnect"}
                    </Button>
                  ) : !isRelayConfigured ? (
                    <Button
                      variant="primary"
                      size="sm"
                      onClick={() => {
                        setShowRelayConfig(true);
                        window.setTimeout(() => relayInputRef.current?.focus(), 0);
                      }}
                    >
                      Configure relay
                    </Button>
                  ) : (
                    <>
                      <Button
                        variant="primary"
                        size="sm"
                        onClick={() => void handlePrimaryModeBAction()}
                        disabled={bondingLoading}
                      >
                        {bondingLoading ? "Connecting…" : "Connect relay"}
                      </Button>
                      <Button
                        variant="secondary"
                        size="sm"
                        onClick={() => setShowRelayConfig((v) => !v)}
                      >
                        Configure relay
                      </Button>
                    </>
                  ))}
              </div>
            </div>

            {nativeRuntime && (showRelayConfig || !isRelayConfigured) && (
              <div className="mt-3 flex flex-wrap items-center gap-3 rounded-xl border border-charcoal-600 bg-charcoal-800/60 p-3 text-xs">
                <label htmlFor="relay-endpoint-input" className="font-mono font-medium text-ink-secondary whitespace-nowrap">
                  Relay Host:Port
                </label>
                <input
                  ref={relayInputRef}
                  id="relay-endpoint-input"
                  type="text"
                  value={relayEndpoint}
                  onChange={(e) => setRelayEndpoint(e.target.value)}
                  placeholder="e.g. 198.51.100.1:51820"
                  disabled={isConnected || isConnecting}
                  className="h-8 min-w-[220px] flex-1 rounded-lg border border-charcoal-600 bg-field px-2.5 font-mono text-xs text-ink-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-blue disabled:opacity-60"
                />
                {relayEndpoint.trim() !== "" && !isRelayConfigured && (
                  <span className="text-status-danger text-xs font-medium">Enter valid IP:port (1-65535)</span>
                )}
              </div>
            )}

            {isRelayError && (
              <div className="mt-3 rounded-xl border border-status-danger/35 bg-status-danger/10 px-3.5 py-2.5 text-xs text-ink-primary">
                <strong className="font-semibold text-status-danger">Relay failure:</strong>{" "}
                {bondingError || bondingStatus?.lastEvent?.reason || "Relay handshake timed out or unreachable."}
              </div>
            )}

            <div className="mt-3 grid items-center gap-4 md:grid-cols-[116px_1fr]">
              <div className="relative mx-auto flex h-24 w-24 items-center justify-center">
                <svg viewBox="0 0 120 120" className="h-full w-full -rotate-90" aria-hidden="true">
                  <circle cx="60" cy="60" r="50" stroke="currentColor" className="text-charcoal-600" strokeWidth="8" fill="none" />
                  <circle
                    cx="60"
                    cy="60"
                    r="50"
                    stroke={isRelayError ? "#DC2626" : isConnected ? "#10B981" : isConnecting ? "#D97706" : "currentColor"}
                    className={isConnected || isConnecting || isRelayError ? "" : "text-charcoal-600"}
                    strokeWidth="8"
                    strokeLinecap="round"
                    fill="none"
                  />
                </svg>
                <div className="absolute inset-0 flex flex-col items-center justify-center px-2 text-center">
                  <IconLock size={15} className={isConnected ? "text-status-ok" : "text-ink-muted"} />
                  <span className="mt-0.5 text-[11px] font-semibold text-ink-primary leading-tight">
                    {isConnected ? (isBonded ? "Bonded" : "1 Link") : isConnecting ? "Connecting" : "Standby"}
                  </span>
                  <span className="text-[10px] text-ink-muted">{activeSubflowCount} paths</span>
                </div>
              </div>

              <div className="flex min-w-0 flex-col gap-2">
                <div className="flex flex-wrap items-center justify-between gap-3">
                  <div>
                    <div className="text-[11px] font-medium text-ink-secondary">Relay tunnel throughput</div>
                    <div className="flex items-baseline gap-1.5">
                      <span className="font-mono tabular-nums text-2xl font-bold text-ink-primary">
                        {isConnected ? totalSpeedMbps.toFixed(1) : "0.0"}
                      </span>
                      <span className="text-sm font-semibold text-ink-secondary">Mbps</span>
                    </div>
                    <div className="text-[11px] text-ink-muted font-mono">
                      {isConnected
                        ? `${bondingStatus?.authenticatedPathsCount ?? 0} authenticated · uptime ${bondingStatus?.uptimeSeconds ?? 0}s`
                        : "No active relay session"}
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-2.5">
                    <div className="rounded-xl border border-status-ok/30 bg-status-ok/10 px-3 py-1.5">
                      <div className="text-[10px] font-semibold uppercase text-status-ok">Download</div>
                      <div className="font-mono tabular-nums text-xs font-bold text-ink-primary">
                        {formatBytes(isConnected ? (bondingStatus?.totalRxBytes ?? 0) : 0)}
                      </div>
                    </div>
                    <div className="rounded-xl border border-accent-indigo/30 bg-accent-indigo/10 px-3 py-1.5">
                      <div className="text-[10px] font-semibold uppercase text-accent-indigo">Upload</div>
                      <div className="font-mono tabular-nums text-xs font-bold text-ink-primary">
                        {formatBytes(isConnected ? (bondingStatus?.totalTxBytes ?? 0) : 0)}
                      </div>
                    </div>
                  </div>
                </div>

                <Sparkline
                  active={isConnected && totalSpeedMbps > 0}
                  history={throughputHistory}
                  currentSpeedMbps={totalSpeedMbps}
                />
              </div>
            </div>

            {(() => {
              const displayEvent =
                manualEvent &&
                (!bondingStatus?.lastEvent || manualEvent.timestampMs >= bondingStatus.lastEvent.timestampMs)
                  ? manualEvent
                  : bondingStatus?.lastEvent ?? null;
              if (!displayEvent) return null;
              return (
                <div className="mt-3 flex flex-wrap items-center justify-between gap-2 rounded-xl border border-charcoal-600 bg-charcoal-800/60 px-3 py-2 text-xs text-ink-secondary">
                  <span>
                    <strong className="text-ink-primary">Relay event:</strong> {displayEvent.fromState} &rarr;{" "}
                    {displayEvent.toState} ({displayEvent.reason})
                  </span>
                  <span className="font-mono text-[11px]">{new Date(displayEvent.timestampMs).toLocaleTimeString()}</span>
                </div>
              );
            })()}
          </div>
        </section>
      )}

      {/* Toast Feedback */}
      {toast && (
        <div
          role="status"
          aria-live="polite"
          className="fixed bottom-5 right-5 z-50 rounded-xl border border-charcoal-600 bg-surface px-4 py-2 text-xs font-medium text-ink-primary shadow-pop"
        >
          {toast}
        </div>
      )}
    </PageContainer>
  );
}
