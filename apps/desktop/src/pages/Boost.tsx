import { useCallback, useEffect, useState } from "react";
import {
  getLocalProxyStatus,
  getSystemProxyStatus,
  runModeAComparisonTest,
  setSystemProxyEnabled,
  type ModeAComparisonReport,
  type SystemProxyStatus,
  type UsageProfile,
} from "../api";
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

  const refreshPcStatus = useCallback(async () => {
    if (!nativeRuntime) return;
    const [statusRes, boostRes] = await Promise.allSettled([
      getSystemProxyStatus(),
      getLocalProxyStatus(),
    ]);
    if (statusRes.status === "fulfilled") {
      setPcStatus(statusRes.value);
      setPcError(null);
    }
    if (boostRes.status === "fulfilled") {
      syncUsageProfile(boostRes.value.usageProfile);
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

  const handleToggleApplyPc = async () => {
    if (!nativeRuntime || pcBusy) return;
    setPcBusy(true);
    setPcError(null);
    try {
      const next = !(pcStatus?.applied ?? false);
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

  const appliedToPc = Boolean(pcStatus?.applied);
  const speedSummary = report ? renderSimpleSpeedSummary(report) : null;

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

        <p className="text-sm text-slate-500">
          {usageProfile === "download"
            ? "Focuses on top speed for downloads and large files."
            : "Focuses on smooth video playback and calls."}
        </p>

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
            <p className="mt-2 border-t border-slate-200 pt-2 text-sm leading-relaxed text-slate-600">
              Web browsers and download managers open several connections at once, so they can use
              both networks together. A single-file transfer with only one connection stays on a
              single network so the file does not stall mid-way.
            </p>
          )}
        </div>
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

          <div>
            <button
              type="button"
              role="switch"
              aria-checked={appliedToPc}
              disabled={!nativeRuntime || pcBusy}
              onClick={() => void handleToggleApplyPc()}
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
    </div>
  );
}
