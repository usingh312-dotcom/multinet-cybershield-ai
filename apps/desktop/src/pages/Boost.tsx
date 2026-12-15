import { useCallback, useEffect, useState } from "react";
import {
  clearBoostPause,
  getLocalProxyStatus,
  getReliabilitySettings,
  getSelectedLinks,
  getSystemProxyStatus,
  listNetworkInterfaces,
  runModeAComparisonTest,
  setSelectedLinks,
  setSystemProxyEnabled,
  type BackendInterface,
  type LocalProxyTelemetry,
  type ModeAComparisonReport,
  type ReliabilitySettings,
  type SelectedLinks,
  type SystemProxyStatus,
  type UsageProfile,
} from "../api";
import { AddSecondConnectionModal } from "../components/AddSecondConnectionModal";
import {
  getConnectionFriendlyName,
  hasUsableIpv4,
  isMeteredConnection,
  pickTwoBoostLinks,
} from "../lib/connectionLabels";
import { cn } from "../lib/cn";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import { useNativeRuntime } from "../store/systemStore";

function formatSimpleSingleLabel(label: string | null): string {
  if (!label) return "Wi-Fi alone";
  return label.replace(/\s+only$/i, " alone");
}

function renderSimpleSpeedSummary(report: ModeAComparisonReport): {
  comparisonLine: string;
  plainSentence: string;
} {
  const singleMbps = report.fasterSingleMbps;
  const combinedMbps = report.combinedMbps;

  if (report.status === "single_link_only" || singleMbps === null || combinedMbps === null) {
    const singleText = singleMbps !== null ? `${singleMbps.toFixed(1)} Mbps` : "Unavailable";
    return {
      comparisonLine: `${formatSimpleSingleLabel(report.fasterSingleLabel)}: ${singleText}`,
      plainSentence: "No gain this time. Try again or check your second network.",
    };
  }

  const line = `${formatSimpleSingleLabel(report.fasterSingleLabel)}: ${singleMbps.toFixed(1)} Mbps / With Boost: ${combinedMbps.toFixed(1)} Mbps`;
  if (combinedMbps > singleMbps * 1.03 && singleMbps > 0) {
    const pct = Math.max(1, Math.round(((combinedMbps - singleMbps) / singleMbps) * 100));
    return {
      comparisonLine: line,
      plainSentence: `Boost is about ${pct}% faster for downloads that use many connections.`,
    };
  }

  return {
    comparisonLine: line,
    plainSentence: "No gain this time. Try again or check your second network.",
  };
}

export default function BoostPage() {
  const { isTauri: nativeRuntime } = useNativeRuntime();
  const usageProfile = useDiagnosticsStore((s) => s.usageProfile);
  const usageProfileSaving = useDiagnosticsStore((s) => s.usageProfileSaving);
  const updateUsageProfile = useDiagnosticsStore((s) => s.updateUsageProfile);
  const syncUsageProfile = useDiagnosticsStore((s) => s.syncUsageProfile);

  const [testing, setTesting] = useState(false);
  const [testError, setTestError] = useState<string | null>(null);
  const [report, setReport] = useState<ModeAComparisonReport | null>(null);
  const [learnMoreOpen, setLearnMoreOpen] = useState(false);

  const [pcStatus, setPcStatus] = useState<SystemProxyStatus | null>(null);
  const [pcBusy, setPcBusy] = useState(false);
  const [pcError, setPcError] = useState<string | null>(null);
  const [boostTelemetry, setBoostTelemetry] = useState<LocalProxyTelemetry | null>(null);
  const [reliability, setReliability] = useState<ReliabilitySettings | null>(null);
  const [interfaces, setInterfaces] = useState<BackendInterface[]>([]);
  const [selectedLinks, setSelectedLinksState] = useState<SelectedLinks | null>(null);
  const [showAddConnectionModal, setShowAddConnectionModal] = useState(false);
  const [hasPhoneLink, setHasPhoneLink] = useState(false);
  const [pendingLargePhoneConfirm, setPendingLargePhoneConfirm] = useState(false);

  const refreshPcStatus = useCallback(async () => {
    if (!nativeRuntime) return;
    const [statusRes, boostRes, relRes, ifRes, selRes] = await Promise.allSettled([
      getSystemProxyStatus(),
      getLocalProxyStatus(),
      getReliabilitySettings(),
      listNetworkInterfaces(),
      getSelectedLinks(),
    ]);
    if (statusRes.status === "fulfilled") {
      setPcStatus(statusRes.value);
      setPcError(null);
    }
    if (boostRes.status === "fulfilled") {
      setBoostTelemetry(boostRes.value);
      syncUsageProfile(boostRes.value.usageProfile);
    }
    if (relRes.status === "fulfilled") {
      setReliability(relRes.value);
    }
    if (ifRes.status === "fulfilled" && Array.isArray(ifRes.value)) {
      setInterfaces(ifRes.value);
      const limitedUp = ifRes.value.some(
        (iface) => iface.isUp && iface.isPhysical && hasUsableIpv4(iface) && isMeteredConnection(iface)
      );
      setHasPhoneLink(limitedUp);
    }
    if (selRes.status === "fulfilled" && selRes.value) {
      setSelectedLinksState(selRes.value);
    }
  }, [nativeRuntime, syncUsageProfile]);

  useEffect(() => {
    void refreshPcStatus();
  }, [refreshPcStatus]);

  const handleSelectBestFor = async (next: UsageProfile) => {
    if (!nativeRuntime || usageProfileSaving || next === usageProfile) return;
    await updateUsageProfile(next);
  };

  const handleTestMySpeed = async () => {
    if (!nativeRuntime || testing) return;
    setTesting(true);
    setTestError(null);
    try {
      const result = await runModeAComparisonTest({
        repeats: 3,
        sustainedRequests: 24,
        sustainedBytesPerRequest: 256 * 1024,
        sustainedConcurrency: 8,
        bytesPerStream: 2 * 1024 * 1024,
        streamsPerStage: 4,
        runFourRequestRegression: false,
        usageProfile,
      });
      setReport(result);
    } catch (err) {
      setTestError(
        err instanceof Error ? err.message : "Speed test could not finish. Please try again."
      );
    } finally {
      setTesting(false);
    }
  };

  const handleToggleApplyPc = async (confirmedLargePhone = false) => {
    if (!nativeRuntime || pcBusy) return;
    const next = !(pcStatus?.applied ?? false);
    const blocked = Boolean(boostTelemetry?.phoneBlocked100);
    if (next && hasPhoneLink && !blocked && !confirmedLargePhone) {
      setPendingLargePhoneConfirm(true);
      return;
    }
    setPendingLargePhoneConfirm(false);
    setPcBusy(true);
    setPcError(null);
    try {
      const updated = await setSystemProxyEnabled(next);
      setPcStatus(updated);
    } catch (err) {
      setPcError(
        err instanceof Error ? err.message : "Could not update Windows connection settings."
      );
    } finally {
      setPcBusy(false);
    }
  };

  const handleClearPause = async () => {
    if (!nativeRuntime) return;
    await clearBoostPause();
    await refreshPcStatus();
  };

  const appliedToPc = Boolean(pcStatus?.applied);
  const speedSummary = report ? renderSimpleSpeedSummary(report) : null;
  const boostPair = pickTwoBoostLinks(interfaces, selectedLinks);

  const handleBoostPairSelect = async (primaryId: string, secondaryId: string) => {
    if (!nativeRuntime || !primaryId || !secondaryId || primaryId === secondaryId) return;
    try {
      const saved = await setSelectedLinks(primaryId, secondaryId);
      setSelectedLinksState(saved);
    } catch {
      // Keep UI state clean on transient IPC error.
    }
  };

  return (
    <div className="mx-auto max-w-4xl space-y-4 p-5 md:p-6 text-base text-slate-800">
      {/* Card 1: Best for preference + Honest note */}
      <section className="rounded-3xl border border-slate-200 bg-white p-5 md:p-6 shadow-sm space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-4">
          <div>
            <h1 className="text-2xl font-bold tracking-tight text-slate-900">Boost</h1>
            <p className="mt-0.5 text-base text-slate-600">
              Choose what matters most right now and test your combined speed.
            </p>
          </div>
          <div>
            <div className="mb-1.5 text-xs font-semibold uppercase tracking-wide text-slate-500">
              Best for:
            </div>
            <div
              role="radiogroup"
              aria-label="Best for"
              className="inline-flex rounded-2xl border border-slate-200 bg-slate-100 p-1"
            >
              {(
                [
                  { id: "download" as const, label: "Downloads" },
                  { id: "streaming" as const, label: "Video" },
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
                    onClick={() => void handleSelectBestFor(option.id)}
                    className={cn(
                      "rounded-xl px-4 py-2 text-base font-semibold transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-60",
                      selected
                        ? "bg-white text-blue-700 shadow-sm"
                        : "text-slate-600 hover:text-slate-900"
                    )}
                  >
                    {option.label}
                  </button>
                );
              })}
            </div>
          </div>
        </div>

        <div className="flex flex-wrap items-center justify-between gap-4 border-t border-slate-100 pt-3">
          <div className="space-y-0.5">
            <div className="text-base font-semibold text-slate-900">Smooth video</div>
            <p className="text-sm text-slate-500">
              {usageProfile === "streaming"
                ? "Optimized for smooth playback. Speed may be a bit lower than Download mode."
                : "Focuses on top speed for downloads and large files."}
            </p>
          </div>
          <button
            type="button"
            role="switch"
            aria-label="Smooth video"
            aria-checked={usageProfile === "streaming"}
            disabled={!nativeRuntime || usageProfileSaving}
            onClick={() =>
              void handleSelectBestFor(usageProfile === "streaming" ? "download" : "streaming")
            }
            className={cn(
              "inline-flex min-w-[84px] items-center justify-center rounded-2xl px-4 py-2 text-sm font-semibold transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-60",
              usageProfile === "streaming"
                ? "bg-blue-600 text-white shadow-sm"
                : "border border-slate-200 bg-slate-100 text-slate-700 hover:bg-slate-200"
            )}
          >
            {usageProfile === "streaming" ? "ON" : "OFF"}
          </button>
        </div>

        {/* Active Boost pair + Add a second connection entry point */}
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-slate-200 bg-slate-50 px-4 py-3 text-sm">
          <div>
            <span className="font-semibold text-slate-800">Active connections: </span>
            <span className="text-slate-600">
              {boostPair.primary && boostPair.secondary
                ? `${getConnectionFriendlyName(boostPair.primary)} + ${getConnectionFriendlyName(boostPair.secondary)}`
                : boostPair.primary
                  ? `${getConnectionFriendlyName(boostPair.primary)} only`
                  : "Waiting for connections"}
            </span>
          </div>
          <button
            type="button"
            onClick={() => setShowAddConnectionModal(true)}
            className="rounded-xl border border-blue-200 bg-white px-3.5 py-1.5 text-xs font-semibold text-blue-700 hover:bg-blue-50"
          >
            Add a second connection
          </button>
        </div>

        {boostPair.usable.length > 2 && boostPair.primary && boostPair.secondary && (
          <div className="grid grid-cols-1 gap-3 rounded-2xl border border-slate-200 bg-white p-3.5 sm:grid-cols-2">
            <label className="text-xs font-semibold text-slate-600">
              Primary connection
              <select
                aria-label="Boost primary connection"
                value={boostPair.primary.id}
                onChange={(e) => {
                  const nextP = e.target.value;
                  const nextS =
                    nextP === boostPair.secondary?.id
                      ? boostPair.usable.find((u) => u.id !== nextP)?.id ?? ""
                      : boostPair.secondary?.id ?? "";
                  void handleBoostPairSelect(nextP, nextS);
                }}
                className="mt-1 w-full rounded-xl border border-slate-300 bg-white px-3 py-2 text-sm font-medium text-slate-900"
              >
                {boostPair.usable.map((a) => (
                  <option key={a.id} value={a.id}>
                    {getConnectionFriendlyName(a)} ({a.name})
                  </option>
                ))}
              </select>
            </label>
            <label className="text-xs font-semibold text-slate-600">
              Second connection
              <select
                aria-label="Boost second connection"
                value={boostPair.secondary.id}
                onChange={(e) => {
                  const nextS = e.target.value;
                  const nextP =
                    nextS === boostPair.primary?.id
                      ? boostPair.usable.find((u) => u.id !== nextS)?.id ?? ""
                      : boostPair.primary?.id ?? "";
                  void handleBoostPairSelect(nextP, nextS);
                }}
                className="mt-1 w-full rounded-xl border border-slate-300 bg-white px-3 py-2 text-sm font-medium text-slate-900"
              >
                {boostPair.usable.map((a) => (
                  <option key={a.id} value={a.id}>
                    {getConnectionFriendlyName(a)} ({a.name})
                  </option>
                ))}
              </select>
            </label>
          </div>
        )}

        <div className="rounded-2xl border border-slate-200 bg-slate-50 px-4 py-2.5 text-sm text-slate-700">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span>Some apps may not use Boost. Single-file downloads use one connection.</span>
            <button
              type="button"
              aria-expanded={learnMoreOpen}
              onClick={() => setLearnMoreOpen((v) => !v)}
              className="font-semibold text-blue-700 hover:underline"
            >
              {learnMoreOpen ? "Hide details" : "Learn more"}
            </button>
          </div>
          {learnMoreOpen && (
            <div className="mt-2 space-y-2 border-t border-slate-200 pt-2 text-sm leading-relaxed text-slate-600">
              <p>
                Web browsers and download managers open several connections at once, so they can use
                both networks together. A single-file transfer with only one connection stays on a
                single network so the file does not stall mid-way.
              </p>
              <p>
                <strong>How to connect two networks:</strong>{" "}
                (1) <strong>Phone USB:</strong> plug in your phone via USB, turn phone Wi-Fi OFF, and turn ON USB tethering.{" "}
                (2) <strong>Phone hotspot:</strong> needs either a second Wi-Fi adapter or a wired LAN cable for main internet, because a single Wi-Fi card can only join one Wi-Fi network.{" "}
                (3) <strong>Another internet connection:</strong> connect a second router/ISP by Ethernet or cellular modem.
              </p>
              <p>
                <strong>Games note:</strong> Online games usually ignore this setting and keep using
                your normal Wi-Fi connection directly. MultiNet does not speed up or lower game ping.
              </p>
            </div>
          )}
        </div>

        {/* Never-Worse Guard & Phone Data Budget live safety strip */}
        {boostTelemetry?.boostPaused && (
          <div className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-amber-200 bg-amber-50 px-4 py-3 text-sm text-amber-900">
            <span>
              <strong>{boostTelemetry.boostPauseReason ?? "Boost paused: no gain right now"}</strong>
              {boostTelemetry.boostPauseRetryInSecs
                ? ` — Retrying automatically in ${boostTelemetry.boostPauseRetryInSecs}s`
                : ""}
            </span>
            <button
              type="button"
              onClick={() => void handleClearPause()}
              className="rounded-xl border border-amber-300 bg-white px-3 py-1 text-xs font-semibold text-amber-900 hover:bg-amber-100"
            >
              Retry now
            </button>
          </div>
        )}

        {(boostTelemetry?.phoneBlocked100 ||
          boostTelemetry?.phoneWarn80 ||
          (reliability && (reliability.phoneDailyLimitMib > 0 || reliability.phoneMonthlyLimitMib > 0))) && (
          <div
            className={cn(
              "rounded-2xl border px-4 py-3 text-sm",
              boostTelemetry?.phoneBlocked100
                ? "border-amber-200 bg-amber-50 text-amber-900"
                : boostTelemetry?.phoneWarn80
                  ? "border-amber-200 bg-amber-50/70 text-amber-900"
                  : "border-slate-200 bg-slate-50 text-slate-700"
            )}
          >
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="font-medium">
                {boostTelemetry?.phoneBlocked100
                  ? "Phone data limit reached (100%) — phone link stopped automatically; using Wi-Fi only."
                  : boostTelemetry?.phoneWarn80
                    ? `Phone data warning (${Math.round(boostTelemetry.phoneUsagePct ?? 80)}% of limit reached).`
                    : "Phone data protection active"}
              </span>
              <span className="text-xs font-medium text-slate-600">
                Used today: {((boostTelemetry?.phoneDailyUsedBytes ?? 0) / 1_048_576).toFixed(1)} MB
                {reliability?.phoneDailyLimitMib ? ` / ${reliability.phoneDailyLimitMib} MB` : ""}
              </span>
            </div>
          </div>
        )}
      </section>

      {/* Card 2: Test my speed + Card 3: Apply to my PC */}
      <div className="grid grid-cols-1 gap-4 md:grid-cols-2">
        <section className="flex flex-col justify-between rounded-3xl border border-slate-200 bg-white p-5 shadow-sm space-y-3">
          <div className="space-y-1.5">
            <h2 className="text-lg font-bold text-slate-900">Check your real speed</h2>
            <p className="text-base text-slate-600">
              Measures one network first, then compares it with Boost enabled.
            </p>
          </div>

          {speedSummary && (
            <div className="rounded-2xl border border-slate-200 bg-slate-50 p-4 space-y-1.5">
              <div className="text-base font-bold text-slate-900">
                {speedSummary.comparisonLine}
              </div>
              <p className="text-sm text-slate-700">{speedSummary.plainSentence}</p>
            </div>
          )}

          {testError && (
            <div className="rounded-2xl border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
              {testError}
            </div>
          )}

          <div>
            <button
              type="button"
              disabled={!nativeRuntime || testing}
              onClick={() => void handleTestMySpeed()}
              className="w-full rounded-2xl bg-blue-600 bg-gradient-to-r from-blue-600 to-sky-500 px-5 py-3 text-base font-semibold text-white shadow-sm transition hover:bg-blue-700 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-55"
            >
              {testing ? "Testing speed…" : "Test my speed"}
            </button>
          </div>
        </section>

        <section className="flex flex-col justify-between rounded-3xl border border-slate-200 bg-white p-5 shadow-sm space-y-3">
          <div className="space-y-1.5">
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-lg font-bold text-slate-900">Apply to my PC</h2>
              <span
                className={cn(
                  "rounded-full px-3 py-1 text-xs font-semibold",
                  appliedToPc
                    ? "bg-emerald-100 text-emerald-700"
                    : "bg-slate-100 text-slate-700"
                )}
              >
                {appliedToPc ? "Applied to this PC" : "Not applied"}
              </span>
            </div>
            <p className="text-base text-slate-600">
              Send supported Windows apps through Boost automatically. Your original Windows settings
              are restored automatically when Boost turns off or the app closes.
            </p>
          </div>

          {pcError && (
            <div className="rounded-2xl border border-red-200 bg-red-50 px-4 py-3 text-sm text-red-700">
              {pcError}
            </div>
          )}

          {pendingLargePhoneConfirm && (
            <div
              role="alertdialog"
              aria-label="Confirm phone data use"
              className="rounded-2xl border border-amber-200 bg-amber-50 p-4 space-y-2.5 text-sm text-amber-900"
            >
              <p className="font-semibold">
                Your phone connection is connected. Any download larger than 1 GB will use phone data
                unless you set a daily limit in Settings.
              </p>
              <div className="flex flex-wrap gap-2">
                <button
                  type="button"
                  onClick={() => void handleToggleApplyPc(true)}
                  className="rounded-xl bg-blue-600 px-3.5 py-2 text-xs font-semibold text-white hover:bg-blue-700"
                >
                  Continue with phone link
                </button>
                <button
                  type="button"
                  onClick={() => setPendingLargePhoneConfirm(false)}
                  className="rounded-xl border border-slate-300 bg-white px-3.5 py-2 text-xs font-semibold text-slate-700 hover:bg-slate-50"
                >
                  Cancel (keep Wi-Fi only)
                </button>
              </div>
            </div>
          )}

          <div>
            <button
              type="button"
              role="switch"
              aria-checked={appliedToPc}
              disabled={!nativeRuntime || pcBusy}
              onClick={() => void handleToggleApplyPc(false)}
              className={cn(
                "w-full rounded-2xl px-5 py-3.5 text-base font-semibold transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-55",
                appliedToPc
                  ? "border border-slate-300 bg-slate-100 text-slate-900 hover:bg-slate-200"
                  : "border border-blue-200 bg-blue-50 text-blue-700 hover:bg-blue-100"
              )}
            >
              {pcBusy
                ? "Updating…"
                : appliedToPc
                  ? "Turn off Apply to my PC"
                  : "Apply to my PC"}
            </button>
          </div>
        </section>
      </div>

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
