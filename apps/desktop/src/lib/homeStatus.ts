import type {
  BackendInterface,
  BackendTrafficInterface,
  BackendTrafficSample,
  BackendTrafficSnapshot,
  BackendWanPath,
  LocalProxyTelemetry,
  MeteredSource,
  ReliabilitySettings,
  SelectedLinks,
} from "../api";
import {
  getConnectionFriendlyName,
  isMeteredConnection,
  pickTwoBoostLinks,
} from "./connectionLabels";

export const BOOST_TRAFFIC_ACTIVE_WINDOW_MS = 30_000;
export const MIN_LINK_ACTIVE_BPS = 50_000;
export const FEATURE_DOWNLOAD_MANAGER = true;
export const PHONE_LIMIT_PROMPT_STORAGE_KEY = "multinet.phoneLimitPromptChoice";

export type PhoneLimitPromptChoice = "no-limit" | `limit:${number}`;

export function readRememberedPhoneLimitChoice(): PhoneLimitPromptChoice | null {
  try {
    const raw = window.localStorage.getItem(PHONE_LIMIT_PROMPT_STORAGE_KEY);
    if (raw === "no-limit") return "no-limit";
    if (raw && raw.startsWith("limit:")) {
      const mib = Number(raw.slice("limit:".length));
      if (Number.isFinite(mib) && mib > 0) {
        return `limit:${Math.round(mib)}`;
      }
    }
    return null;
  } catch {
    return null;
  }
}

export function saveRememberedPhoneLimitChoice(choice: PhoneLimitPromptChoice): void {
  try {
    window.localStorage.setItem(PHONE_LIMIT_PROMPT_STORAGE_KEY, choice);
  } catch {
    // Ignore storage unavailability cleanly.
  }
}

export function shouldPromptPhoneLimitOnBoostOn(params: {
  hasPhoneLink: boolean;
  reliability: ReliabilitySettings | null;
  rememberedChoice: PhoneLimitPromptChoice | null;
}): boolean {
  if (!params.hasPhoneLink || !params.reliability) return false;
  if (params.reliability.phoneDailyLimitMib > 0) return false;
  return params.rememberedChoice === null;
}

export type HomeBoostTone = "error" | "neutral" | "ready" | "boosted";

export type HomeBoostStatusVisual = {
  tone: HomeBoostTone;
  cardClass: string;
  pillClass: string;
  pillText: string;
  headline: string;
  showSystemProxyHint: boolean;
};

export type HomeBoostStatusInput = {
  errorMsg: string | null;
  hasTwoLinks: boolean;
  isRunning: boolean;
  hasRecentBoostTraffic: boolean;
  wifiBps: number | null;
  secondLinkBps: number | null;
  systemProxyApplied: boolean | null;
};

export type HomeConnectionLinkView = {
  id: "wifi" | "phone-usb";
  interfaceId: string | null;
  label: string;
  statusText: string;
  helperText: string | null;
  connected: boolean;
  isPhoneLink: boolean;
  meteredSource: MeteredSource;
  osMetered: boolean | null;
  userMeteredOverride: boolean | null;
  liveBps: number | null;
  liveMbpsText: string | null;
  usageSharePct: number | null;
  latencyMs: number | null;
};

export type SparklinePoint = {
  timestampMs: number;
  mbps: number;
};

/**
 * Updates the monotonic wall-clock timestamp of the most recent Boost traffic activity.
 * Never counts historical bytes from before this session as live traffic unless flows are
 * actively open right now.
 */
export function updateLastBoostTrafficAt(
  prev: LocalProxyTelemetry | null,
  next: LocalProxyTelemetry | null,
  nowMs: number,
  lastActiveAtMs: number | null,
): number | null {
  if (!next || !next.isRunning) {
    return null;
  }

  if ((next.activeFlowsCount ?? 0) > 0) {
    return nowMs;
  }

  if (!prev || !prev.isRunning) {
    return null;
  }

  const nextBytes = (next.totalRxBytes ?? 0) + (next.totalTxBytes ?? 0);
  const prevBytes = (prev.totalRxBytes ?? 0) + (prev.totalTxBytes ?? 0);
  const flowsIncreased = (next.totalFlowsCount ?? 0) > (prev.totalFlowsCount ?? 0);
  if (nextBytes > prevBytes || flowsIncreased) {
    return nowMs;
  }

  return lastActiveAtMs;
}

export function isBoostTrafficRecent(
  lastActiveAtMs: number | null,
  nowMs: number,
  activeFlowsCount = 0,
): boolean {
  if (activeFlowsCount > 0) return true;
  if (lastActiveAtMs === null) return false;
  return nowMs - lastActiveAtMs <= BOOST_TRAFFIC_ACTIVE_WINDOW_MS;
}

/**
 * Resolves the honest Home screen banner state:
 * - Boost ON + no traffic in last 30s -> blue "Boost is ready. Waiting for app traffic."
 * - Boost ON + Boost path active OR both physical links actively flowing -> green "Your internet is boosted"
 * - Boost OFF + 2 links -> blue "Ready. Turn on Boost to use both connections"
 * - < 2 links -> grey "Connect a second network..."
 */
export function resolveHomeBoostStatus(input: HomeBoostStatusInput): HomeBoostStatusVisual {
  if (input.errorMsg) {
    return {
      tone: "error",
      cardClass: "border-red-200 bg-red-50/90 text-slate-900",
      pillClass: "bg-red-100 text-red-700",
      pillText: "Needs attention",
      headline: input.errorMsg,
      showSystemProxyHint: false,
    };
  }

  if (!input.hasTwoLinks) {
    return {
      tone: "neutral",
      cardClass: "border-slate-200 bg-slate-100/90 text-slate-900",
      pillClass: "bg-slate-200 text-slate-700",
      pillText: "Waiting for 2nd network",
      headline: "Connect a second network (like phone USB tethering) to boost your internet",
      showSystemProxyHint: false,
    };
  }

  if (!input.isRunning) {
    return {
      tone: "ready",
      cardClass: "border-blue-200 bg-blue-50/90 text-slate-900",
      pillClass: "bg-blue-600 text-white",
      pillText: "Ready",
      headline: "Ready. Turn on Boost to use both connections",
      showSystemProxyHint: false,
    };
  }

  const bothPhysicalFlowing =
    input.wifiBps !== null &&
    input.secondLinkBps !== null &&
    input.wifiBps >= MIN_LINK_ACTIVE_BPS &&
    input.secondLinkBps >= MIN_LINK_ACTIVE_BPS;

  if (input.hasRecentBoostTraffic || bothPhysicalFlowing) {
    return {
      tone: "boosted",
      cardClass: "border-emerald-200 bg-emerald-50/90 text-slate-900",
      pillClass: "bg-emerald-600 text-white",
      pillText: "Boost ON",
      headline: "Your internet is boosted",
      showSystemProxyHint: false,
    };
  }

  return {
    tone: "ready",
    cardClass: "border-blue-200 bg-blue-50/90 text-slate-900",
    pillClass: "bg-blue-600 text-white",
    pillText: "Boost ready",
    headline: "Boost is ready. Waiting for app traffic.",
    showSystemProxyHint: input.systemProxyApplied === false,
  };
}

function findTrafficForAdapter(
  iface: BackendInterface | undefined,
  trafficInterfaces: BackendTrafficInterface[],
): BackendTrafficInterface | undefined {
  if (!iface) return undefined;
  return (
    trafficInterfaces.find((entry) => entry.interfaceId === iface.id) ??
    trafficInterfaces.find((entry) => entry.interfaceIndex === iface.interfaceIndex)
  );
}

function entryTotalBps(entry: BackendTrafficInterface | undefined): number | null {
  if (!entry) return null;
  if (entry.rxBps === null && entry.txBps === null) return null;
  return (entry.rxBps ?? 0) + (entry.txBps ?? 0);
}

function findWanPathForAdapter(
  iface: BackendInterface | undefined,
  wanPaths: BackendWanPath[],
): BackendWanPath | undefined {
  if (!iface) return undefined;
  return (
    wanPaths.find((entry) => entry.interfaceId === iface.id) ??
    wanPaths.find((entry) => entry.interfaceIndex === iface.interfaceIndex)
  );
}

function probedLatencyMs(wanPath: BackendWanPath | undefined): number | null {
  if (!wanPath) return null;
  if (!wanPath.lastHealthCheckMs || wanPath.lastHealthCheckMs <= 0) return null;
  if (!Number.isFinite(wanPath.rttMs) || wanPath.rttMs <= 0) return null;
  return Math.round(wanPath.rttMs);
}

/**
 * Builds per-link connection rows backed strictly by existing adapter inventory, traffic snapshot,
 * and cached probe data. Hides per-link speeds, shares, or latencies whenever unavailable.
 */
export function buildHomeConnectionLinks(
  interfaces: BackendInterface[],
  snapshot: BackendTrafficSnapshot | null,
  wanPaths: BackendWanPath[] = [],
  selectedLinks?: SelectedLinks | null,
): HomeConnectionLinkView[] {
  const { primary, secondary } = pickTwoBoostLinks(interfaces, selectedLinks);
  const trafficInterfaces = snapshot?.interfaces ?? [];

  const primaryConnected = Boolean(primary);
  const secondaryConnected = Boolean(secondary);

  const primaryBps = primaryConnected ? entryTotalBps(findTrafficForAdapter(primary, trafficInterfaces)) : null;
  const secondaryBps = secondaryConnected ? entryTotalBps(findTrafficForAdapter(secondary, trafficInterfaces)) : null;
  const primaryLatencyMs = primaryConnected ? probedLatencyMs(findWanPathForAdapter(primary, wanPaths)) : null;
  const secondaryLatencyMs = secondaryConnected ? probedLatencyMs(findWanPathForAdapter(secondary, wanPaths)) : null;

  const snapshotPhysicalTotal =
    snapshot && (snapshot.physicalRxBps !== null || snapshot.physicalTxBps !== null)
      ? (snapshot.physicalRxBps ?? 0) + (snapshot.physicalTxBps ?? 0)
      : 0;
  const denominatorBps = Math.max(
    snapshotPhysicalTotal,
    (primaryBps ?? 0) + (secondaryBps ?? 0),
  );

  const sharePctFor = (bps: number | null): number | null => {
    if (bps === null) return null;
    if (denominatorBps <= MIN_LINK_ACTIVE_BPS || bps <= 0) return 0;
    return Math.min(100, Math.round((bps / denominatorBps) * 100));
  };

  const primaryLabel = primary ? getConnectionFriendlyName(primary) : "Wi-Fi";
  const secondaryLabel = secondary ? getConnectionFriendlyName(secondary) : "Second network";

  return [
    {
      id: "wifi",
      interfaceId: primary?.id ?? null,
      label: primaryLabel,
      statusText: primaryConnected ? `${primaryLabel} - connected` : "Wi-Fi - not connected",
      helperText: null,
      connected: primaryConnected,
      isPhoneLink: primary ? isMeteredConnection(primary) : false,
      meteredSource: primary?.meteredSource ?? "unknown",
      osMetered: primary?.osMetered ?? null,
      userMeteredOverride: primary?.userMeteredOverride ?? null,
      liveBps: primaryBps,
      liveMbpsText: primaryBps !== null ? `${(primaryBps / 1_000_000).toFixed(1)} Mbps` : null,
      usageSharePct: primaryConnected ? sharePctFor(primaryBps) : null,
      latencyMs: primaryLatencyMs,
    },
    {
      id: "phone-usb",
      interfaceId: secondary?.id ?? null,
      label: secondaryLabel,
      statusText: secondaryConnected
        ? `${secondaryLabel} - connected`
        : "Second network - not connected",
      helperText: secondaryConnected
        ? null
        : "Add a second connection (phone USB, hotspot, or second internet) to boost.",
      connected: secondaryConnected,
      isPhoneLink: secondary ? isMeteredConnection(secondary) : false,
      meteredSource: secondary?.meteredSource ?? "unknown",
      osMetered: secondary?.osMetered ?? null,
      userMeteredOverride: secondary?.userMeteredOverride ?? null,
      liveBps: secondaryBps,
      liveMbpsText: secondaryBps !== null ? `${(secondaryBps / 1_000_000).toFixed(1)} Mbps` : null,
      usageSharePct: secondaryConnected ? sharePctFor(secondaryBps) : null,
      latencyMs: secondaryLatencyMs,
    },
  ];
}

export function mergeSparklineSamples(
  backendHistory: BackendTrafficSample[],
  livePoints: SparklinePoint[],
  nowMs: number,
): SparklinePoint[] {
  const cutoffMs = nowMs - 60_000;
  const combined: SparklinePoint[] = [];

  for (const sample of backendHistory) {
    if (sample.rxRateBps === null && sample.txRateBps === null) continue;
    const ts = Date.parse(sample.sampledAt);
    if (!Number.isFinite(ts)) continue;
    combined.push({
      timestampMs: ts,
      mbps: ((sample.rxRateBps ?? 0) + (sample.txRateBps ?? 0)) / 1_000_000,
    });
  }

  for (const point of livePoints) {
    if (point.timestampMs < cutoffMs) continue;
    if (!combined.some((existing) => Math.abs(existing.timestampMs - point.timestampMs) < 900)) {
      combined.push(point);
    }
  }

  combined.sort((a, b) => a.timestampMs - b.timestampMs);
  return combined.slice(-60);
}
