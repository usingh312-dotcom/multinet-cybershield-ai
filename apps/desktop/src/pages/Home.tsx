import { useCallback, useEffect, useRef, useState } from "react";
import {
  getDownloadSummary,
  getLocalProxyStatus,
  getReliabilitySettings,
  getSelectedLinks,
  getSystemProxyStatus,
  getTrafficHistory,
  getTrafficSnapshot,
  listNetworkInterfaces,
  listWanPaths,
  setReliabilitySettings,
  setSelectedLinks,
  startLocalProxy,
  stopLocalProxy,
  type BackendInterface,
  type BackendTrafficSample,
  type BackendTrafficSnapshot,
  type BackendWanPath,
  type DownloadSummary,
  type LocalProxyTelemetry,
  type ReliabilitySettings,
  type SelectedLinks,
  type SystemProxyStatus,
} from "../api";
import { AddSecondConnectionModal } from "../components/AddSecondConnectionModal";
import {
  getConnectionFriendlyName,
  pickTwoBoostLinks,
} from "../lib/connectionLabels";
import {
  FEATURE_DOWNLOAD_MANAGER,
  buildHomeConnectionLinks,
  isBoostTrafficRecent,
  mergeSparklineSamples,
  readRememberedPhoneLimitChoice,
  resolveHomeBoostStatus,
  saveRememberedPhoneLimitChoice,
  shouldPromptPhoneLimitOnBoostOn,
  updateLastBoostTrafficAt,
  type SparklinePoint,
} from "../lib/homeStatus";
import { cn } from "../lib/cn";
import { useAppStore } from "../store/appStore";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import { useDownloadsStore } from "../store/downloadsStore";
import { useNativeRuntime } from "../store/systemStore";

function formatMegabytes(mib: number): string {
  if (mib >= 1024) {
    return `${(mib / 1024).toFixed(1)} GB`;
  }
  return `${Math.round(mib)} MB`;
}

function SpeedSparkline({ points }: { points: SparklinePoint[] }) {
  const width = 240;
  const height = 40;
  const padY = 4;
  const maxMbps = Math.max(
    1,
    ...points.map((p) => p.mbps),
  );
  const minX = points[0]?.timestampMs ?? 0;
  const spanX = Math.max(1, (points[points.length - 1]?.timestampMs ?? minX) - minX);

  const coords = points.map((p, idx) => {
    const x =
      points.length === 1
        ? width / 2
        : ((p.timestampMs - minX) / spanX) * width;
    const normalized = Math.max(0, Math.min(1, p.mbps / maxMbps));
    const y = height - padY - normalized * (height - padY * 2);
    return { x: Number.isFinite(x) ? x : idx * (width / Math.max(1, points.length - 1)), y };
  });

  const linePath = coords
    .map((pt, i) => `${i === 0 ? "M" : "L"}${pt.x.toFixed(1)},${pt.y.toFixed(1)}`)
    .join(" ");
  const areaPath = `${linePath} L${coords[coords.length - 1].x.toFixed(1)},${height} L${coords[0].x.toFixed(1)},${height} Z`;

  return (
    <div className="space-y-1">
      <svg
        viewBox={`0 0 ${width} ${height}`}
        preserveAspectRatio="none"
        role="img"
        aria-label="Live speed over the last 60 seconds"
        className="h-10 w-full overflow-visible"
      >
        <defs>
          <linearGradient id="homeSpeedSparkFill" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="#2563EB" stopOpacity="0.24" />
            <stop offset="100%" stopColor="#2563EB" stopOpacity="0.02" />
          </linearGradient>
        </defs>
        <path d={areaPath} fill="url(#homeSpeedSparkFill)" />
        <path
          d={linePath}
          fill="none"
          stroke="#2563EB"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      </svg>
      <div className="flex items-center justify-between text-xs text-slate-500 tabular-nums">
        <span>Last 60 seconds</span>
        <span>Peak (last 60 s) {maxMbps.toFixed(1)} Mbps</span>
      </div>
    </div>
  );
}

export default function HomePage() {
  const { isTauri: nativeRuntime } = useNativeRuntime();
  const setActive = useAppStore((s) => s.setActive);
  const syncUsageProfile = useDiagnosticsStore((s) => s.syncUsageProfile);

  const [interfaces, setInterfaces] = useState<BackendInterface[]>([]);
  const [wanPaths, setWanPaths] = useState<BackendWanPath[]>([]);
  const [selectedLinks, setSelectedLinksState] = useState<SelectedLinks | null>(null);
  const [showAddConnectionModal, setShowAddConnectionModal] = useState(false);
  const [selectingLinksBusy, setSelectingLinksBusy] = useState(false);
  const [proxyStatus, setProxyStatus] = useState<LocalProxyTelemetry | null>(null);
  const [snapshot, setSnapshot] = useState<BackendTrafficSnapshot | null>(null);
  const [backendHistory, setBackendHistory] = useState<BackendTrafficSample[]>([]);
  const [liveSparkPoints, setLiveSparkPoints] = useState<SparklinePoint[]>([]);
  const [systemProxyStatus, setSystemProxyStatus] = useState<SystemProxyStatus | null>(null);
  const [reliability, setReliability] = useState<ReliabilitySettings | null>(null);
  const [downloadSummary, setDownloadSummary] = useState<DownloadSummary | null>(null);
  const [initialLoading, setInitialLoading] = useState<boolean>(nativeRuntime);
  const [lastBoostTrafficAtMs, setLastBoostTrafficAtMs] = useState<number | null>(null);
  const [showPhoneLimitPrompt, setShowPhoneLimitPrompt] = useState(false);
  const [customModeOpen, setCustomModeOpen] = useState(false);
  const [customLimitGb, setCustomLimitGb] = useState("3");
  const [customLimitError, setCustomLimitError] = useState<string | null>(null);
  const [toggling, setToggling] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const prevProxyRef = useRef<LocalProxyTelemetry | null>(null);
  const lastBoostTrafficAtRef = useRef<number | null>(null);

  const refreshHome = useCallback(async () => {
    if (!nativeRuntime) {
      setInitialLoading(false);
      return;
    }

    const nowMs = Date.now();
    const [ifRes, wanRes, proxyRes, snapRes, histRes, sysRes, relRes, dlRes, selRes] = await Promise.allSettled([
      listNetworkInterfaces(),
      listWanPaths(),
      getLocalProxyStatus(),
      getTrafficSnapshot(),
      getTrafficHistory(null, 60),
      getSystemProxyStatus(),
      getReliabilitySettings(),
      getDownloadSummary(),
      getSelectedLinks(),
    ]);

    if (ifRes.status === "fulfilled" && Array.isArray(ifRes.value)) {
      setInterfaces(ifRes.value);
    }

    if (wanRes.status === "fulfilled" && Array.isArray(wanRes.value)) {
      setWanPaths(wanRes.value);
    }

    if (proxyRes.status === "fulfilled") {
      const nextProxy = proxyRes.value ?? null;
      const nextTrafficTs = updateLastBoostTrafficAt(
        prevProxyRef.current,
        nextProxy,
        nowMs,
        lastBoostTrafficAtRef.current,
      );
      prevProxyRef.current = nextProxy;
      lastBoostTrafficAtRef.current = nextTrafficTs;
      setLastBoostTrafficAtMs(nextTrafficTs);
      setProxyStatus(nextProxy);
      if (nextProxy) {
        syncUsageProfile(nextProxy.usageProfile);
      }
      setErrorMsg(null);
    } else {
      setErrorMsg(
        proxyRes.reason instanceof Error
          ? proxyRes.reason.message
          : "Could not check Boost status.",
      );
    }

    if (snapRes.status === "fulfilled" && snapRes.value) {
      const snap = snapRes.value;
      setSnapshot(snap);
      if (snap.physicalRxBps !== null || snap.physicalTxBps !== null) {
        const mbps = ((snap.physicalRxBps ?? 0) + (snap.physicalTxBps ?? 0)) / 1_000_000;
        setLiveSparkPoints((prev) => [
          ...prev.filter((p) => nowMs - p.timestampMs <= 60_000),
          { timestampMs: nowMs, mbps },
        ].slice(-60));
      }
    }

    if (histRes.status === "fulfilled" && Array.isArray(histRes.value)) {
      setBackendHistory(histRes.value);
    }

    if (sysRes.status === "fulfilled" && sysRes.value) {
      setSystemProxyStatus(sysRes.value);
    }

    if (relRes.status === "fulfilled" && relRes.value) {
      setReliability(relRes.value);
    }

    if (dlRes.status === "fulfilled" && dlRes.value) {
      setDownloadSummary(dlRes.value);
      useDownloadsStore.setState({ summary: dlRes.value });
    }

    if (selRes.status === "fulfilled" && selRes.value) {
      setSelectedLinksState(selRes.value);
    }

    setInitialLoading(false);
  }, [nativeRuntime, syncUsageProfile]);

  useEffect(() => {
    void refreshHome();
    if (!nativeRuntime) return;
    const id = window.setInterval(() => {
      void refreshHome();
    }, 2000);
    return () => window.clearInterval(id);
  }, [nativeRuntime, refreshHome]);

  const linkPair = pickTwoBoostLinks(interfaces, selectedLinks);
  const linkViews = buildHomeConnectionLinks(
    interfaces,
    nativeRuntime ? snapshot : null,
    nativeRuntime ? wanPaths : [],
    selectedLinks,
  );
  const usableAdapters = linkPair.usable;

  const handleSelectedPairChange = async (primaryId: string, secondaryId: string) => {
    if (!nativeRuntime || selectingLinksBusy || !primaryId || !secondaryId || primaryId === secondaryId) {
      return;
    }
    setSelectingLinksBusy(true);
    try {
      const saved = await setSelectedLinks(primaryId, secondaryId);
      setSelectedLinksState(saved);
    } catch {
      // Ignore transient error silently; user can retry.
    } finally {
      setSelectingLinksBusy(false);
    }
  };
  const wifiLink = linkViews[0];
  const phoneLink = linkViews[1];
  const connectedLinksCount = linkViews.filter((l) => l.connected).length;
  const hasTwoLinks = connectedLinksCount >= 2;
  const isRunning = Boolean(proxyStatus?.isRunning);

  const nowMs = Date.now();
  const hasRecentBoostTraffic = isBoostTrafficRecent(
    lastBoostTrafficAtMs,
    nowMs,
    proxyStatus?.activeFlowsCount ?? 0,
  );

  const statusVisual = resolveHomeBoostStatus({
    errorMsg,
    hasTwoLinks,
    isRunning,
    hasRecentBoostTraffic,
    wifiBps: wifiLink.liveBps,
    secondLinkBps: phoneLink.liveBps,
    systemProxyApplied: systemProxyStatus ? systemProxyStatus.applied : null,
  });

  const liveSpeedMbps =
    nativeRuntime && snapshot && (snapshot.physicalRxBps !== null || snapshot.physicalTxBps !== null)
      ? (((snapshot.physicalRxBps ?? 0) + (snapshot.physicalTxBps ?? 0)) / 1_000_000).toFixed(1)
      : null;

  const sparklinePoints = nativeRuntime
    ? mergeSparklineSamples(backendHistory, liveSparkPoints, nowMs)
    : [];

  const perLinkSplitItems = linkViews
    .filter((link) => link.connected && link.liveMbpsText !== null)
    .map((link) => `${link.label} ${link.liveMbpsText}`);
  const perLinkSplitText = perLinkSplitItems.length > 0 ? perLinkSplitItems.join(" · ") : null;

  const phoneDailyLimitMib = reliability?.phoneDailyLimitMib ?? 0;
  const phoneDailyUsedBytes = proxyStatus?.phoneDailyUsedBytes;
  const showPhoneDataCard =
    nativeRuntime &&
    reliability !== null &&
    phoneDailyLimitMib > 0 &&
    typeof phoneDailyUsedBytes === "number";
  const showSetLimitLink =
    nativeRuntime &&
    reliability !== null &&
    phoneDailyLimitMib <= 0;

  const phoneDailyUsedMib =
    typeof phoneDailyUsedBytes === "number" ? phoneDailyUsedBytes / 1_048_576 : 0;
  const phoneDailyPct =
    phoneDailyLimitMib > 0
      ? Math.min(100, Math.max(0, Math.round((phoneDailyUsedMib / phoneDailyLimitMib) * 100)))
      : 0;

  const startBoostNow = async () => {
    setToggling(true);
    setErrorMsg(null);
    try {
      await startLocalProxy();
      prevProxyRef.current = null;
      lastBoostTrafficAtRef.current = null;
      setLastBoostTrafficAtMs(null);
      await refreshHome();
    } catch (err) {
      setErrorMsg(
        err instanceof Error ? err.message : "Could not change Boost state.",
      );
    } finally {
      setToggling(false);
    }
  };

  const handleToggleBoost = async () => {
    if (!nativeRuntime || toggling) return;
    if (isRunning) {
      setToggling(true);
      setErrorMsg(null);
      try {
        await stopLocalProxy();
        prevProxyRef.current = null;
        lastBoostTrafficAtRef.current = null;
        setLastBoostTrafficAtMs(null);
        await refreshHome();
      } catch (err) {
        setErrorMsg(
          err instanceof Error ? err.message : "Could not change Boost state.",
        );
      } finally {
        setToggling(false);
      }
      return;
    }

    if (
      shouldPromptPhoneLimitOnBoostOn({
        hasPhoneLink: phoneLink.isPhoneLink,
        reliability,
        rememberedChoice: readRememberedPhoneLimitChoice(),
      })
    ) {
      setCustomModeOpen(false);
      setCustomLimitError(null);
      setShowPhoneLimitPrompt(true);
      return;
    }

    await startBoostNow();
  };

  const handlePhoneLimitDecision = async (dailyMib: number | null) => {
    if (!nativeRuntime || toggling) return;
    setErrorMsg(null);
    setCustomLimitError(null);
    if (dailyMib === null) {
      saveRememberedPhoneLimitChoice("no-limit");
      setShowPhoneLimitPrompt(false);
      await startBoostNow();
      return;
    }

    if (!reliability) return;
    setToggling(true);
    try {
      const updated = await setReliabilitySettings({
        safeSitesWifiOnly: reliability.safeSitesWifiOnly,
        customBypassDomains: reliability.customBypassDomains,
        affinityMode: reliability.affinityMode,
        affinitySmartMaxFlows: reliability.affinitySmartMaxFlows,
        affinityWindowSecs: reliability.affinityWindowSecs,
        phoneDailyLimitMib: dailyMib,
        phoneMonthlyLimitMib: reliability.phoneMonthlyLimitMib,
      });
      setReliability(updated);
      saveRememberedPhoneLimitChoice(`limit:${dailyMib}`);
      setShowPhoneLimitPrompt(false);
      await startLocalProxy();
      prevProxyRef.current = null;
      lastBoostTrafficAtRef.current = null;
      setLastBoostTrafficAtMs(null);
      await refreshHome();
    } catch (err) {
      setErrorMsg(
        err instanceof Error ? err.message : "Could not save phone data limit.",
      );
    } finally {
      setToggling(false);
    }
  };

  const handleSaveCustomLimit = async () => {
    const parsedGb = Number(customLimitGb);
    if (!Number.isFinite(parsedGb) || parsedGb < 0.1 || parsedGb > 1000) {
      setCustomLimitError("Enter a limit between 0.1 GB and 1000 GB.");
      return;
    }
    const mib = Math.max(100, Math.round(parsedGb * 1024));
    await handlePhoneLimitDecision(mib);
  };

  return (
    <div className="mx-auto w-full max-w-[1200px] space-y-5 p-5 md:px-7 md:py-5 text-base text-slate-800">
      {/* Main Status Card */}
      <section
        aria-label="Boost status"
        className={cn(
          "rounded-3xl border p-5 md:px-7 md:py-5 shadow-sm transition-colors",
          initialLoading ? "border-slate-200 bg-white" : statusVisual.cardClass,
        )}
      >
        {initialLoading ? (
          <div className="flex animate-pulse flex-col gap-5 md:flex-row md:items-center md:justify-between">
            <div className="space-y-3">
              <div className="h-6 w-28 rounded-full bg-slate-200" />
              <div className="h-8 w-80 max-w-full rounded-lg bg-slate-200" />
              <div className="h-4 w-64 max-w-full rounded bg-slate-100" />
            </div>
            <div className="flex flex-col items-end gap-3">
              <div className="h-14 w-[210px] rounded-2xl bg-slate-200" />
              <div className="h-4 w-24 rounded bg-slate-100" />
            </div>
          </div>
        ) : (
          <div className="flex flex-col gap-6 md:flex-row md:items-center md:justify-between">
            <div className="space-y-3">
              <span
                className={cn(
                  "inline-flex items-center rounded-full px-3 py-1 text-sm font-semibold",
                  statusVisual.pillClass,
                )}
              >
                {statusVisual.pillText}
              </span>
              <h1 className="text-2xl font-bold tracking-tight text-slate-900">
                {statusVisual.headline}
              </h1>
              {statusVisual.showSystemProxyHint && (
                <p className="text-sm font-medium text-blue-800">
                  Turn on &apos;Apply to my PC&apos; in Boost to send apps through Boost
                </p>
              )}
              {isRunning && proxyStatus?.boostPaused && (
                <div className="rounded-2xl border border-amber-200 bg-amber-50 px-4 py-2.5 text-sm font-medium text-amber-900">
                  {proxyStatus.boostPauseReason ?? "Boost paused: no gain right now"}
                  {proxyStatus.boostPauseRetryInSecs
                    ? ` · Retrying automatically in ${proxyStatus.boostPauseRetryInSecs}s`
                    : ""}
                </div>
              )}
              {proxyStatus?.phoneBlocked100 ? (
                <div className="rounded-2xl border border-amber-200 bg-amber-50 px-4 py-2.5 text-sm font-medium text-amber-900">
                  Phone data limit reached (100%). Using Wi-Fi only to protect your phone plan.
                </div>
              ) : proxyStatus?.phoneWarn80 ? (
                <div className="rounded-2xl border border-amber-200 bg-amber-50 px-4 py-2.5 text-sm text-amber-900">
                  Phone data usage is at {Math.round(proxyStatus.phoneUsagePct ?? 80)}% of your limit.
                </div>
              ) : null}
              {!nativeRuntime && (
                <p className="text-base text-slate-600">
                  Open the desktop app to connect your networks and turn on Boost.
                </p>
              )}
            </div>

            <div className="flex shrink-0 flex-col items-stretch gap-3 sm:items-end">
              <button
                type="button"
                disabled={!nativeRuntime || toggling || (!isRunning && !hasTwoLinks)}
                onClick={() => void handleToggleBoost()}
                className={cn(
                  "min-w-[210px] rounded-2xl px-7 py-4 text-lg font-semibold shadow-sm transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-55",
                  isRunning
                    ? "border border-slate-300 bg-white text-slate-900 hover:bg-slate-50"
                    : "bg-blue-600 bg-gradient-to-r from-blue-600 to-sky-500 text-white hover:bg-blue-700",
                )}
              >
                {toggling
                  ? isRunning
                    ? "Turning Boost OFF…"
                    : "Turning Boost ON…"
                  : isRunning
                    ? "Turn Boost OFF"
                    : "Turn Boost ON"}
              </button>

              <button
                type="button"
                onClick={() => setActive("boost")}
                className="text-sm font-medium text-blue-700 underline-offset-4 hover:underline"
              >
                Test my speed
              </button>
            </div>
          </div>
        )}
      </section>

      {showPhoneLimitPrompt && (
        <section
          role="dialog"
          aria-label="Set a daily phone data limit"
          className="rounded-2xl border border-blue-200 bg-blue-50/90 p-5 shadow-sm space-y-3"
        >
          <div className="flex flex-wrap items-start justify-between gap-3">
            <div className="space-y-1">
              <h2 className="text-base font-bold text-slate-900">
                Set a daily phone data limit
              </h2>
              <p className="text-sm text-slate-700">
                Your phone connection is ready. Pick a daily limit before turning Boost on, or choose No limit explicitly.
              </p>
            </div>
            <button
              type="button"
              disabled={toggling}
              onClick={() => setShowPhoneLimitPrompt(false)}
              className="rounded-xl border border-slate-300 bg-white px-3 py-1.5 text-xs font-semibold text-slate-700 hover:bg-slate-50"
            >
              Cancel
            </button>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            {[
              { label: "1 GB", mib: 1024 },
              { label: "2 GB", mib: 2048 },
              { label: "5 GB", mib: 5120 },
            ].map((preset) => (
              <button
                key={preset.label}
                type="button"
                disabled={toggling}
                onClick={() => void handlePhoneLimitDecision(preset.mib)}
                className="rounded-xl bg-blue-600 px-4 py-2 text-sm font-semibold text-white shadow-sm hover:bg-blue-700 disabled:opacity-60"
              >
                {preset.label}
              </button>
            ))}
            <button
              type="button"
              disabled={toggling}
              onClick={() => {
                setCustomModeOpen((v) => !v);
                setCustomLimitError(null);
              }}
              className="rounded-xl border border-blue-300 bg-white px-4 py-2 text-sm font-semibold text-blue-700 hover:bg-blue-50 disabled:opacity-60"
            >
              Custom
            </button>
            <button
              type="button"
              disabled={toggling}
              onClick={() => void handlePhoneLimitDecision(null)}
              className="rounded-xl border border-slate-300 bg-white px-4 py-2 text-sm font-semibold text-slate-700 hover:bg-slate-100 disabled:opacity-60"
            >
              No limit
            </button>
          </div>

          {customModeOpen && (
            <div className="flex flex-wrap items-center gap-2 pt-1">
              <label htmlFor="custom-phone-limit-gb" className="text-sm font-medium text-slate-700">
                Daily limit (GB):
              </label>
              <input
                id="custom-phone-limit-gb"
                type="number"
                min={0.1}
                max={1000}
                step={0.5}
                value={customLimitGb}
                onChange={(e) => setCustomLimitGb(e.target.value)}
                className="w-28 rounded-xl border border-slate-300 bg-white px-3 py-1.5 text-sm font-medium text-slate-900 tabular-nums"
              />
              <button
                type="button"
                disabled={toggling}
                onClick={() => void handleSaveCustomLimit()}
                className="rounded-xl bg-blue-600 px-4 py-1.5 text-sm font-semibold text-white hover:bg-blue-700 disabled:opacity-60"
              >
                Save &amp; turn Boost ON
              </button>
              {customLimitError && (
                <span className="text-xs font-medium text-red-700">{customLimitError}</span>
              )}
            </div>
          )}
        </section>
      )}

      {/* Top Row: 3 Equal-Height Cards */}
      <section
        aria-label="Overview cards"
        className="grid grid-cols-1 gap-5 sm:grid-cols-2 min-[1000px]:grid-cols-3"
      >
        {/* Card 1: Connections */}
        <div className="flex min-h-[212px] flex-col justify-between rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
          <div>
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
                Connections
              </h2>
              {!initialLoading && nativeRuntime && (
                <span className="rounded-full bg-slate-100 px-2.5 py-0.5 text-xs font-medium text-slate-600 tabular-nums">
                  {connectedLinksCount} of 2 ready
                </span>
              )}
            </div>

            {initialLoading ? (
              <div className="mt-5 animate-pulse space-y-4">
                <div className="space-y-2">
                  <div className="h-5 w-44 rounded bg-slate-200" />
                  <div className="h-1.5 w-full rounded-full bg-slate-100" />
                </div>
                <div className="space-y-2">
                  <div className="h-5 w-48 rounded bg-slate-200" />
                  <div className="h-1.5 w-full rounded-full bg-slate-100" />
                </div>
              </div>
            ) : (
              <ul className="mt-4 space-y-3.5">
                {linkViews.map((item) => (
                  <li key={item.id} className="space-y-1.5">
                    <div className="flex items-center justify-between gap-2 text-sm font-semibold text-slate-900">
                      <span className="flex min-w-0 items-center gap-2">
                        <span
                          aria-hidden="true"
                          className={cn(
                            "h-2.5 w-2.5 shrink-0 rounded-full",
                            item.connected ? "bg-emerald-500" : "bg-slate-300",
                          )}
                        />
                        <span className="truncate">{item.statusText}</span>
                        {item.connected && item.isPhoneLink && (
                          <span className="shrink-0 rounded-full bg-amber-100 px-2 py-0.5 text-[11px] font-medium text-amber-800">
                            Limited
                          </span>
                        )}
                      </span>
                      {item.liveMbpsText !== null && (
                        <span className="shrink-0 whitespace-nowrap text-sm font-semibold text-slate-700 tabular-nums">
                          {item.liveMbpsText}
                        </span>
                      )}
                    </div>
                    {(item.usageSharePct !== null || item.latencyMs !== null) && (
                      <div className="flex items-center justify-between gap-2 pl-5 text-xs text-slate-500 tabular-nums">
                        {item.latencyMs !== null ? (
                          <span>Latency {item.latencyMs} ms</span>
                        ) : (
                          <span />
                        )}
                        {item.usageSharePct !== null && (
                          <span>{item.usageSharePct}% share of traffic</span>
                        )}
                      </div>
                    )}
                    {item.helperText && (
                      <p className="pl-5 text-xs leading-relaxed text-slate-500">
                        {item.helperText}
                      </p>
                    )}
                  </li>
                ))}
              </ul>
            )}

            {usableAdapters.length > 2 && linkPair.primary && linkPair.secondary && (
              <div className="mt-3 rounded-xl border border-slate-200 bg-slate-50 p-3 space-y-2">
                <div className="text-xs font-semibold text-slate-700">
                  Choose which 2 connections Boost uses
                </div>
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
                  <label className="text-xs text-slate-600">
                    Primary connection
                    <select
                      aria-label="Primary connection"
                      value={linkPair.primary.id}
                      disabled={selectingLinksBusy}
                      onChange={(e) => {
                        const nextP = e.target.value;
                        const nextS =
                          nextP === linkPair.secondary?.id
                            ? usableAdapters.find((u) => u.id !== nextP)?.id ?? ""
                            : linkPair.secondary?.id ?? "";
                        void handleSelectedPairChange(nextP, nextS);
                      }}
                      className="mt-1 w-full rounded-lg border border-slate-300 bg-white px-2 py-1 text-xs font-medium text-slate-900"
                    >
                      {usableAdapters.map((a) => (
                        <option key={a.id} value={a.id}>
                          {getConnectionFriendlyName(a)} ({a.name})
                        </option>
                      ))}
                    </select>
                  </label>
                  <label className="text-xs text-slate-600">
                    Second connection
                    <select
                      aria-label="Second connection"
                      value={linkPair.secondary.id}
                      disabled={selectingLinksBusy}
                      onChange={(e) => {
                        const nextS = e.target.value;
                        const nextP =
                          nextS === linkPair.primary?.id
                            ? usableAdapters.find((u) => u.id !== nextS)?.id ?? ""
                            : linkPair.primary?.id ?? "";
                        void handleSelectedPairChange(nextP, nextS);
                      }}
                      className="mt-1 w-full rounded-lg border border-slate-300 bg-white px-2 py-1 text-xs font-medium text-slate-900"
                    >
                      {usableAdapters.map((a) => (
                        <option key={a.id} value={a.id}>
                          {getConnectionFriendlyName(a)} ({a.name})
                        </option>
                      ))}
                    </select>
                  </label>
                </div>
              </div>
            )}
          </div>

          <div className="mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-slate-100 pt-3 text-xs text-slate-500">
            <span>
              {hasTwoLinks
                ? "Both connections can share downloads when Boost is on."
                : "Connect two networks together to combine speeds."}
            </span>
            <button
              type="button"
              onClick={() => setShowAddConnectionModal(true)}
              className="font-semibold text-blue-700 hover:underline"
            >
              Add a second connection
            </button>
          </div>
        </div>

        {/* Card 2: Speed now */}
        <div className="flex min-h-[212px] flex-col justify-between rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
          <div>
            <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
              Speed now
            </h2>

            {initialLoading ? (
              <div className="mt-5 animate-pulse space-y-3">
                <div className="h-9 w-32 rounded-lg bg-slate-200" />
                <div className="h-4 w-48 rounded bg-slate-100" />
                <div className="mt-4 h-10 w-full rounded bg-slate-100" />
              </div>
            ) : (
              <>
                <div className="mt-4 flex items-baseline gap-2">
                  <span className="text-3xl font-bold tabular-nums text-slate-900">
                    {liveSpeedMbps ?? "—"}
                  </span>
                  <span className="text-base font-medium text-slate-500">Mbps</span>
                </div>
                {perLinkSplitText && (
                  <p className="mt-1.5 text-xs font-medium text-slate-600 tabular-nums">
                    {perLinkSplitText}
                  </p>
                )}
              </>
            )}
          </div>

          <div className="mt-4 min-h-[48px] flex flex-col justify-end">
            {initialLoading ? (
              <div className="h-3 w-36 animate-pulse rounded bg-slate-100" />
            ) : sparklinePoints.length >= 2 ? (
              <SpeedSparkline points={sparklinePoints} />
            ) : (
              <p className="border-t border-slate-100 pt-3 text-xs text-slate-500">
                {liveSpeedMbps !== null
                  ? "Live activity across your active connections."
                  : "Live speed appears when the desktop app is active."}
              </p>
            )}
          </div>
        </div>

        {/* Card 3: Protection */}
        <div className="flex min-h-[212px] flex-col justify-between rounded-2xl border border-slate-200 bg-white p-5 shadow-sm sm:col-span-2 min-[1000px]:col-span-1">
          <div>
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
                Protection
              </h2>
              <span className="rounded-full bg-slate-100 px-2.5 py-0.5 text-xs font-medium text-slate-600">
                Coming soon
              </span>
            </div>

            <ul className="mt-4 space-y-2.5 text-sm">
              {["DNS protection", "Phishing protection", "Firewall"].map((feature) => (
                <li
                  key={feature}
                  className="flex items-center justify-between rounded-xl border border-slate-100 bg-slate-50/80 px-3 py-2 text-slate-700"
                >
                  <span className="flex items-center gap-2 font-medium">
                    <span
                      aria-hidden="true"
                      className="h-2 w-2 shrink-0 rounded-full bg-slate-300"
                    />
                    {feature}
                  </span>
                  <span className="text-xs text-slate-500">Coming soon</span>
                </li>
              ))}
            </ul>
          </div>

          <p className="mt-4 border-t border-slate-100 pt-3 text-xs text-slate-500">
            Extra safety tools are not active in this build yet.
          </p>
        </div>
      </section>

      {/* Bottom Row: Phone data today, Downloads (flag/coming soon), Quick actions */}
      <section
        aria-label="Daily tools and usage"
        className={cn(
          "grid grid-cols-1 gap-5",
          showPhoneDataCard
            ? "sm:grid-cols-2 min-[1000px]:grid-cols-3"
            : "md:grid-cols-2",
        )}
      >
        {showPhoneDataCard && (
          <div className="flex min-h-[156px] flex-col justify-between rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
            <div>
              <div className="flex items-center justify-between gap-2">
                <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
                  Phone data today
                </h2>
                <span className="text-xs font-semibold text-slate-600 tabular-nums">
                  {phoneDailyPct}%
                </span>
              </div>

              <div className="mt-3 flex items-baseline gap-1.5 text-slate-900 tabular-nums">
                <span className="text-2xl font-bold">
                  {formatMegabytes(phoneDailyUsedMib)}
                </span>
                <span className="text-sm text-slate-500">
                  / {formatMegabytes(phoneDailyLimitMib)}
                </span>
              </div>

              <div
                aria-hidden="true"
                className="mt-3 h-2 w-full overflow-hidden rounded-full bg-slate-100"
              >
                <div
                  className={cn(
                    "h-full rounded-full transition-[width] duration-300",
                    phoneDailyPct >= 80 ? "bg-amber-500" : "bg-emerald-500",
                  )}
                  style={{ width: `${phoneDailyPct}%` }}
                />
              </div>
            </div>

            <div className="mt-4 flex items-center justify-between gap-2 border-t border-slate-100 pt-3 text-xs text-slate-500">
              <span>Stops phone use at 100%</span>
              <button
                type="button"
                onClick={() => setActive("settings")}
                className="font-semibold text-blue-700 hover:underline"
              >
                Adjust limit
              </button>
            </div>
          </div>
        )}

        {/* Downloads Card */}
        <div className="flex min-h-[156px] flex-col justify-between rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
          <div>
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
                Downloads
              </h2>
              {FEATURE_DOWNLOAD_MANAGER && downloadSummary && downloadSummary.activeCount > 0 ? (
                <span className="rounded-full bg-blue-100 px-2.5 py-0.5 text-xs font-semibold text-blue-800 tabular-nums">
                  {(downloadSummary.totalSpeedBps / 1_000_000).toFixed(1)} Mbps
                </span>
              ) : !FEATURE_DOWNLOAD_MANAGER ? (
                <span className="rounded-full bg-slate-100 px-2.5 py-0.5 text-xs font-medium text-slate-600">
                  Coming soon
                </span>
              ) : null}
            </div>

            {FEATURE_DOWNLOAD_MANAGER ? (
              downloadSummary && downloadSummary.activeCount > 0 ? (
                <div className="mt-3 space-y-2">
                  <div className="flex items-center justify-between gap-2 text-sm font-semibold text-slate-900">
                    <span className="truncate">
                      {downloadSummary.primaryActiveFile ?? `${downloadSummary.activeCount} active`}
                    </span>
                    <span className="shrink-0 tabular-nums text-xs text-slate-600">
                      {(downloadSummary.primaryActiveProgressPct ?? 0).toFixed(0)}%
                    </span>
                  </div>
                  <div className="h-1.5 w-full overflow-hidden rounded-full bg-slate-100">
                    <div
                      className="h-full rounded-full bg-blue-600"
                      style={{ width: `${Math.min(100, downloadSummary.primaryActiveProgressPct ?? 0)}%` }}
                    />
                  </div>
                  <p className="text-xs text-slate-500 tabular-nums">
                    {downloadSummary.activeCount} active · {downloadSummary.queuedCount} queued ·{" "}
                    {downloadSummary.completedCount} completed
                  </p>
                </div>
              ) : (
                <div className="mt-3">
                  <p className="text-base font-medium text-slate-800">No active downloads</p>
                  <p className="mt-1 text-sm text-slate-500 tabular-nums">
                    {downloadSummary && (downloadSummary.queuedCount > 0 || downloadSummary.completedCount > 0)
                      ? `${downloadSummary.queuedCount} queued · ${downloadSummary.completedCount} completed`
                      : "Split large files across your connections and resume anytime."}
                  </p>
                </div>
              )
            ) : (
              <>
                <p className="mt-3 text-base font-medium text-slate-800">
                  Built-in download queue is coming soon
                </p>
                <p className="mt-1 text-sm text-slate-500">
                  Pause, resume, and split large downloads cleanly across your links.
                </p>
              </>
            )}
          </div>

          <div className="mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-slate-100 pt-3">
            <button
              type="button"
              onClick={() => {
                useDownloadsStore.getState().setAddModalOpen(true);
                setActive("downloads");
              }}
              className="rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-semibold text-white hover:bg-blue-700"
            >
              Add download
            </button>
            <button
              type="button"
              onClick={() => setActive("downloads")}
              className="text-xs font-semibold text-blue-700 hover:underline"
            >
              Open Downloads →
            </button>
          </div>
        </div>

        {/* Quick Actions Card */}
        <div className="flex min-h-[156px] flex-col justify-between rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
          <div>
            <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
              Quick actions
            </h2>
            <div className="mt-3 grid grid-cols-1 gap-2 sm:grid-cols-3">
              <button
                type="button"
                onClick={() => setActive("boost")}
                className="rounded-xl border border-slate-200 bg-slate-50 px-3.5 py-2.5 text-left transition hover:border-blue-300 hover:bg-blue-50/70 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                <div className="text-sm font-semibold text-slate-900">Test my speed</div>
                <div className="text-xs text-slate-500">Compare single vs. Boost</div>
              </button>
              <button
                type="button"
                onClick={() => setActive("boost")}
                className="rounded-xl border border-slate-200 bg-slate-50 px-3.5 py-2.5 text-left transition hover:border-blue-300 hover:bg-blue-50/70 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                <div className="text-sm font-semibold text-slate-900">Open Boost settings</div>
                <div className="text-xs text-slate-500">Downloads, Video &amp; PC</div>
              </button>
              <button
                type="button"
                onClick={() => setActive("settings")}
                className="rounded-xl border border-slate-200 bg-slate-50 px-3.5 py-2.5 text-left transition hover:border-blue-300 hover:bg-blue-50/70 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500"
              >
                <div className="text-sm font-semibold text-slate-900">Open Settings</div>
                <div className="text-xs text-slate-500">Startup &amp; phone limits</div>
              </button>
            </div>
          </div>

          <div className="mt-4 flex flex-wrap items-center justify-between gap-2 border-t border-slate-100 pt-3 text-xs text-slate-500">
            <span>{showSetLimitLink ? "No daily phone data limit is set." : "Shortcuts for common tasks"}</span>
            {showSetLimitLink && (
              <button
                type="button"
                onClick={() => setActive("settings")}
                className="font-semibold text-blue-700 hover:underline"
              >
                Set a limit
              </button>
            )}
          </div>
        </div>
      </section>

      <AddSecondConnectionModal
        open={showAddConnectionModal}
        onClose={() => setShowAddConnectionModal(false)}
        nativeRuntime={nativeRuntime}
        interfaces={interfaces}
        onInterfacesUpdated={setInterfaces}
      />
    </div>
  );
}
