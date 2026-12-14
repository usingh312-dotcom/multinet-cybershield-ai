import { useCallback, useEffect, useState } from "react";
import {
  getLocalProxyStatus,
  getTrafficSnapshot,
  listNetworkInterfaces,
  startLocalProxy,
  stopLocalProxy,
  type BackendInterface,
  type BackendTrafficSnapshot,
  type LocalProxyTelemetry,
} from "../api";
import { summarizeSimpleConnections } from "../lib/connectionLabels";
import { cn } from "../lib/cn";
import { useAppStore } from "../store/appStore";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import { useNativeRuntime } from "../store/systemStore";

export default function HomePage() {
  const { isTauri: nativeRuntime } = useNativeRuntime();
  const setActive = useAppStore((s) => s.setActive);
  const syncUsageProfile = useDiagnosticsStore((s) => s.syncUsageProfile);

  const [interfaces, setInterfaces] = useState<BackendInterface[]>([]);
  const [proxyStatus, setProxyStatus] = useState<LocalProxyTelemetry | null>(null);
  const [snapshot, setSnapshot] = useState<BackendTrafficSnapshot | null>(null);
  const [toggling, setToggling] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);

  const refreshHome = useCallback(async () => {
    if (!nativeRuntime) return;
    const [ifRes, proxyRes, snapRes] = await Promise.allSettled([
      listNetworkInterfaces(),
      getLocalProxyStatus(),
      getTrafficSnapshot(),
    ]);

    if (ifRes.status === "fulfilled") {
      setInterfaces(ifRes.value);
    }
    if (proxyRes.status === "fulfilled") {
      setProxyStatus(proxyRes.value);
      syncUsageProfile(proxyRes.value.usageProfile);
      setErrorMsg(null);
    } else {
      setErrorMsg(
        proxyRes.reason instanceof Error
          ? proxyRes.reason.message
          : "Could not check Boost status."
      );
    }
    if (snapRes.status === "fulfilled") {
      setSnapshot(snapRes.value);
    }
  }, [nativeRuntime, syncUsageProfile]);

  useEffect(() => {
    void refreshHome();
    if (!nativeRuntime) return;
    const id = window.setInterval(() => {
      void refreshHome();
    }, 2000);
    return () => window.clearInterval(id);
  }, [nativeRuntime, refreshHome]);

  const summary = summarizeSimpleConnections(interfaces);
  const isRunning = Boolean(proxyStatus?.isRunning);
  const hasTwoLinks = summary.connectedCount >= 2;
  const isBoosted = hasTwoLinks && isRunning;

  const liveSpeedMbps =
    nativeRuntime && snapshot && (snapshot.physicalRxBps !== null || snapshot.physicalTxBps !== null)
      ? (((snapshot.physicalRxBps ?? 0) + (snapshot.physicalTxBps ?? 0)) / 1_000_000).toFixed(1)
      : null;

  const statusVisual = errorMsg
    ? {
        cardClass: "border-red-200 bg-red-50/90 text-slate-900",
        pillClass: "bg-red-100 text-red-700",
        pillText: "Needs attention",
        headline: errorMsg,
      }
    : isBoosted
      ? {
          cardClass: "border-emerald-200 bg-emerald-50/90 text-slate-900",
          pillClass: "bg-emerald-600 text-white",
          pillText: "Boost ON",
          headline: "Your internet is boosted",
        }
      : hasTwoLinks
        ? {
            cardClass: "border-blue-200 bg-blue-50/90 text-slate-900",
            pillClass: "bg-blue-600 text-white",
            pillText: "Ready",
            headline: "Ready. Turn on Boost to use both connections",
          }
        : {
            cardClass: "border-slate-200 bg-slate-100/90 text-slate-900",
            pillClass: "bg-slate-200 text-slate-700",
            pillText: "Waiting for 2nd network",
            headline: "Connect a second network (like phone USB tethering) to boost your internet",
          };

  const handleToggleBoost = async () => {
    if (!nativeRuntime || toggling) return;
    setToggling(true);
    setErrorMsg(null);
    try {
      if (isRunning) {
        await stopLocalProxy();
      } else {
        await startLocalProxy();
      }
      await refreshHome();
    } catch (err) {
      setErrorMsg(
        err instanceof Error ? err.message : "Could not change Boost state."
      );
    } finally {
      setToggling(false);
    }
  };

  return (
    <div className="mx-auto max-w-5xl space-y-6 p-6 md:p-8 text-base text-slate-800">
      {/* Main Status Card */}
      <section
        aria-label="Boost status"
        className={cn(
          "rounded-3xl border p-6 md:p-8 shadow-sm transition-colors",
          statusVisual.cardClass
        )}
      >
        <div className="flex flex-col gap-6 md:flex-row md:items-center md:justify-between">
          <div className="space-y-3">
            <span
              className={cn(
                "inline-flex items-center rounded-full px-3 py-1 text-sm font-semibold",
                statusVisual.pillClass
              )}
            >
              {statusVisual.pillText}
            </span>
            <h1 className="text-2xl font-bold tracking-tight text-slate-900">
              {statusVisual.headline}
            </h1>
            {isRunning && proxyStatus?.boostPaused && (
              <div className="rounded-2xl border border-amber-200 bg-amber-50 px-4 py-2.5 text-sm font-medium text-amber-900">
                {proxyStatus.boostPauseReason ?? "Boost paused: no gain right now"}
                {proxyStatus.boostPauseRetryInSecs ? ` · Retrying automatically in ${proxyStatus.boostPauseRetryInSecs}s` : ""}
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
                  : "bg-blue-600 bg-gradient-to-r from-blue-600 to-sky-500 text-white hover:bg-blue-700"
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
      </section>

      {/* Three Simple Summary Cards */}
      <section aria-label="Overview cards" className="grid grid-cols-1 gap-5 md:grid-cols-3">
        <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
          <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
            Connections
          </h2>
          <ul className="mt-4 space-y-2.5 text-base font-medium text-slate-900">
            {summary.items.map((item) => (
              <li key={item.id} className="flex items-center gap-2.5">
                <span
                  aria-hidden="true"
                  className={cn(
                    "h-2.5 w-2.5 shrink-0 rounded-full",
                    item.connected ? "bg-emerald-500" : "bg-slate-300"
                  )}
                />
                <span>{item.statusText}</span>
              </li>
            ))}
          </ul>
        </div>

        <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
          <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
            Speed now
          </h2>
          <div className="mt-4 flex items-baseline gap-2">
            <span className="text-3xl font-bold tabular-nums text-slate-900">
              {liveSpeedMbps ?? "—"}
            </span>
            <span className="text-base font-medium text-slate-500">Mbps</span>
          </div>
          <p className="mt-2 text-sm text-slate-500">
            {liveSpeedMbps !== null
              ? "Live activity across your active connections."
              : "Live speed appears when the desktop app is active."}
          </p>
        </div>

        <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
          <div className="flex items-center justify-between gap-2">
            <h2 className="text-sm font-semibold uppercase tracking-wide text-slate-500">
              Protection
            </h2>
            <span className="rounded-full bg-slate-100 px-2.5 py-0.5 text-xs font-medium text-slate-600">
              Coming soon
            </span>
          </div>
          <p className="mt-4 text-base font-medium text-slate-700">Coming soon</p>
          <p className="mt-1 text-sm text-slate-500">
            Extra safety tools are being built and are not active yet.
          </p>
        </div>
      </section>
    </div>
  );
}
