import { useEffect, useMemo, useRef, useState } from "react";
import { PageContainer, PageHeader, SectionHeader } from "../components/ui/structure";
import { StatusIndicator, type StatusVariation } from "../components/ui/feedback";
import { Badge, Button, IntegrationNotice, KeyValue } from "../components/ui/controls";
import { SpeedTestResultCard, Speedometer, SpeedTestStage } from "../components/ui/Speedometer";
import { InterfaceUsageTable } from "../components/ui/analytics";
import { EmptyState } from "../components/ui/feedback";
import { IconShield, IconSpeed } from "../components/ui/icons";
import { useNativeRuntime, useSystemStore } from "../store/systemStore";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import { formatUsageProfileLabel, getBondingStatus, getLocalProxyStatus, type BackendBondingStatus, type BackendInterface, type BackendSpeedTestReport, type LocalProxyTelemetry } from "../api";
import { formatMbps, formatMs, formatPercent, formatTimestamp } from "../lib/format";
import { normalizeUiError } from "../lib/errorUtils";

const DEFAULT_SERVER_URL = "https://speed.cloudflare.com";
const LOCAL_SERVER_URL = "https://127.0.0.1:9443";
const DOWNLOAD_BYTES = 8 * 1024 * 1024;
const UPLOAD_BYTES = 4 * 1024 * 1024;
const PING_SAMPLES = 8;
const TIMEOUT_SECS = 60;

const stageOrder = [
  { id: "prepare", title: "Preparing connection", description: "Selects the target interface and validates the environment" },
  { id: "latency", title: "Measuring latency", description: "Baseline round-trip timing from verified sources" },
  { id: "jitter", title: "Measuring jitter", description: "Variation statistics over the sampling window" },
  { id: "download", title: "Download test", description: "Dataset transfer against a configured test server" },
  { id: "upload", title: "Upload test", description: "Dataset transfer against a configured test server" },
  { id: "report", title: "Final report", description: "Verified result set written to local history" }
] as const;

/** Maps the Rust `SpeedTestStage` value to the pipeline stage identifiers. */
function stageKey(stage: string | undefined): string {
  switch (stage) {
    case "preparing":
      return "prepare";
    case "latency":
      return "latency";
    case "download":
      return "download";
    case "upload":
      return "upload";
    case "finalizing":
    case "complete":
      return "report";
    case "cancelled":
    case "failed":
      return "report";
    default:
      return "prepare";
  }
}

function isVirtualOrLoopback(iface: BackendInterface): boolean {
  const desc = (iface.description || "").toLowerCase();
  const name = (iface.name || "").toLowerCase();
  const kind = (iface.kind || "").toLowerCase();
  return (
    desc.includes("virtual") ||
    desc.includes("wintun") ||
    desc.includes("tap") ||
    desc.includes("vpn") ||
    desc.includes("loopback") ||
    desc.includes("wi-fi direct") ||
    desc.includes("hyper-v") ||
    desc.includes("speedify") ||
    name.includes("loopback") ||
    name.includes("wi-fi direct") ||
    kind === "tunnel" ||
    !iface.isPhysical
  );
}

function getBaseAdapterCategory(iface: BackendInterface): { label: string; rank: number } {
  const desc = (iface.description || "").toLowerCase();
  const name = (iface.name || "").toLowerCase();
  const kind = (iface.kind || "").toLowerCase();

  if (
    desc.includes("rndis") ||
    desc.includes("ndis") ||
    desc.includes("ncm") ||
    desc.includes("tether") ||
    desc.includes("usb") ||
    name.includes("usb")
  ) {
    return { label: "Mobile USB", rank: 2 };
  }
  if (kind === "wifi" || desc.includes("wireless") || desc.includes("wi-fi") || desc.includes("802.11") || name.includes("wi-fi")) {
    return { label: "Wi-Fi", rank: 1 };
  }
  if (desc.includes("bluetooth") || name.includes("bluetooth")) {
    return { label: "Bluetooth", rank: 4 };
  }
  return { label: "Ethernet", rank: 3 };
}

function getValidIpv4(iface: BackendInterface): string | null {
  return iface.ipv4Addresses.find((ip) => !ip.startsWith("127.") && !ip.startsWith("169.254.")) ?? null;
}

export default function SpeedTestPage() {
  const { foundation, database, error, loading } = useSystemStore();
  const { isTauri: nativeRuntime, previewMessage } = useNativeRuntime();
  const {
    interfaces,
    refreshInterfaces,
    speedRunId,
    speedStatus,
    speedState,
    speedError,
    speedHistory,
    speedHistoryState,
    refreshSpeedHistory,
    runSpeedTest,
    pollSpeedTest,
    cancelCurrentSpeedTest,
    usageProfile: activeUsageProfile,
    syncUsageProfile
  } = useDiagnosticsStore();

  const [serverUrl, setServerUrl] = useState(DEFAULT_SERVER_URL);
  const [selectedInterfaceId, setSelectedInterfaceId] = useState<string>("multi-wan");
  const [bondingStatus, setBondingStatus] = useState<BackendBondingStatus | null>(null);
  const [localProxyStatus, setLocalProxyStatus] = useState<LocalProxyTelemetry | null>(null);
  const [showAllAdapters, setShowAllAdapters] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    void refreshInterfaces();
    void refreshSpeedHistory();
    if (nativeRuntime) {
      void getBondingStatus().then(setBondingStatus).catch(() => {});
      void getLocalProxyStatus()
        .then((status) => {
          setLocalProxyStatus(status);
          syncUsageProfile(status.usageProfile);
        })
        .catch(() => {});
    }
    return () => {
      if (timerRef.current !== null) window.clearInterval(timerRef.current);
    };
  }, [refreshInterfaces, refreshSpeedHistory, syncUsageProfile, nativeRuntime]);

  const isBondingOperational = bondingStatus?.state === "CONNECTED";

  const { activePhysicalAdapters, otherAdapters } = useMemo(() => {
    const activeRaw: Array<{ iface: BackendInterface; baseLabel: string; rank: number }> = [];
    const others: Array<{ iface: BackendInterface; label: string }> = [];

    interfaces.forEach((iface) => {
      if (!isVirtualOrLoopback(iface) && iface.isUp && getValidIpv4(iface) !== null) {
        const cat = getBaseAdapterCategory(iface);
        activeRaw.push({ iface, baseLabel: cat.label, rank: cat.rank });
      } else {
        const statusTag = iface.isUp ? "" : " (Disconnected)";
        others.push({ iface, label: `${iface.name}${statusTag}` });
      }
    });

    activeRaw.sort((a, b) => a.rank - b.rank || a.iface.name.localeCompare(b.iface.name));

    const labelCounts = new Map<string, number>();
    for (const item of activeRaw) {
      labelCounts.set(item.baseLabel, (labelCounts.get(item.baseLabel) ?? 0) + 1);
    }

    const active = activeRaw.map((item) => ({
      iface: item.iface,
      label: (labelCounts.get(item.baseLabel) ?? 0) > 1 ? `${item.baseLabel} (${item.iface.name})` : item.baseLabel,
    }));

    return { activePhysicalAdapters: active, otherAdapters: others };
  }, [interfaces]);

  const activePhysicalCount = activePhysicalAdapters.length;

  const combinedLabel = useMemo(() => {
    if (activePhysicalAdapters.length >= 2) {
      return `Combined (${activePhysicalAdapters.map((a) => a.label).join(" + ")})`;
    }
    if (isBondingOperational) {
      return `Combined (Tunnel — ${bondingStatus?.activePathsCount || 2} Links)`;
    }
    if (localProxyStatus?.isRunning && (localProxyStatus.healthyPathsCount ?? 0) >= 2) {
      return `Combined (${localProxyStatus.healthyPathsCount} Active Links)`;
    }
    return "Combined Multi-WAN (Needs 2+ networks)";
  }, [activePhysicalAdapters, isBondingOperational, bondingStatus, localProxyStatus]);

  // Poll the running test until it reaches a terminal state.
  useEffect(() => {
    if (!speedRunId) return;
    if (speedStatus && speedStatus.state !== "running") return;
    if (timerRef.current !== null) window.clearInterval(timerRef.current);
    timerRef.current = window.setInterval(() => {
      void pollSpeedTest(speedRunId);
    }, 1000);
    return () => {
      if (timerRef.current !== null) window.clearInterval(timerRef.current);
      timerRef.current = null;
    };
  }, [speedRunId, speedStatus?.state, pollSpeedTest]);

  const selectedInterface = useMemo<BackendInterface | null>(
    () => interfaces.find((iface) => iface.id === selectedInterfaceId) ?? null,
    [interfaces, selectedInterfaceId]
  );

  // The socket is bound to the local address of the chosen adapter so the
  // operating system routes the measurement through it.
  const isMultiWan = selectedInterfaceId === "multi-wan";
  const selectedLocalIp = isMultiWan
    ? null
    : selectedInterface
      ? getValidIpv4(selectedInterface) ?? selectedInterface.ipv4Addresses[0] ?? null
      : null;

  // Filter speedHistory based on selected interface and exclude loopback results for physical/multi-wan tests
  const interfaceHistory = useMemo(() => {
    return speedHistory.filter((entry) => {
      // Exclude loopback results when testing real interfaces or multi-wan
      const isLoopbackEntry = entry.serverUrl.includes("127.0.0.1") || entry.serverUrl.includes("localhost");
      if (serverUrl.includes("speed.cloudflare.com") && isLoopbackEntry) {
        return false;
      }
      if (selectedInterfaceId === "multi-wan") {
        return entry.serverName?.toLowerCase().includes("multi-wan") || entry.interfaceId === null || entry.interfaceId === "multi-wan" || entry.interfaceId === "*";
      }
      if (selectedInterfaceId === "") {
        return true;
      }
      return entry.interfaceId === selectedInterfaceId || entry.interfaceLocalIp === selectedLocalIp;
    });
  }, [speedHistory, selectedInterfaceId, selectedLocalIp, serverUrl]);

  const latestHistory = interfaceHistory.length > 0 ? interfaceHistory[0] : (selectedInterfaceId === "" && speedHistory.length > 0 ? speedHistory[0] : null);
  const activeReport = speedStatus?.report ?? null;
  const running = speedStatus?.state === "running";
  const progress = speedStatus?.progress ?? null;
  // If running, do not retain previous report; if completed/idle with activeReport, use that; otherwise fallback to latestHistory
  const currentReport = running ? null : (activeReport ?? latestHistory);
  const displayedProfile = running
    ? activeUsageProfile
    : activeReport
      ? (speedStatus?.usageProfile ?? activeUsageProfile)
      : (latestHistory?.usageProfile ?? activeUsageProfile);

  const stageStates = useMemo(() => {
    const current = stageKey(progress?.stage);
    const currentIndex = stageOrder.findIndex((s) => s.id === current);
    const terminal = speedStatus?.state === "completed" || speedStatus?.state === "failed" || speedStatus?.state === "cancelled";
    return stageOrder.map((stage, index) => {
      if (terminal) return "done" as const;
      if (index < currentIndex) return "done" as const;
      if (index === currentIndex) return "active" as const;
      return "idle" as const;
    });
  }, [progress, speedStatus]);

  const bridgeOk = Boolean(foundation || database);
  const readinessVariation: StatusVariation = !bridgeOk
    ? loading
      ? "warn"
      : "idle"
    : database
      ? "ok"
      : "warn";
  const headerLabel = !bridgeOk
    ? loading
      ? "Connecting…"
      : "Backend unavailable"
    : speedStatus
      ? `Speed engine ${speedStatus.state}`
      : "Speed engine ready";

  const historyRows = speedHistory.map((entry) => ({
    cells: [
      <span key="date" className="text-ink-secondary">{formatTimestamp(entry.completedAt)}</span>,
      <span key="iface" className="font-mono text-ink-secondary">
        {entry.interfaceLocalIp ?? entry.interfaceId ?? "—"}
      </span>,
      <Badge key="profile" tone={entry.usageProfile === "streaming" ? "accent" : "neutral"}>
        {formatUsageProfileLabel(entry.usageProfile)}
      </Badge>,
      <span key="down" className="font-mono">{formatMbps(entry.downloadMbps)}</span>,
      <span key="up" className="font-mono">{formatMbps(entry.uploadMbps)}</span>,
      <span key="ping" className="font-mono">{formatMs(entry.pingMs)}</span>,
      <Badge key="status" tone="ok">completed</Badge>
    ]
  }));

  const start = async () => {
    const isLoopback = serverUrl.includes("127.0.0.1") || serverUrl.includes("localhost");
    const id = await runSpeedTest({
      serverUrl: serverUrl.trim(),
      interfaceId: selectedInterfaceId || null,
      interfaceLocalIp: selectedLocalIp,
      downloadBytes: DOWNLOAD_BYTES,
      uploadBytes: UPLOAD_BYTES,
      pingSamples: PING_SAMPLES,
      timeoutSecs: TIMEOUT_SECS,
      allowSelfSignedLoopback: isLoopback
    });
    if (id) {
      void pollSpeedTest(id);
    }
  };

  return (
    <PageContainer>
      <section>
        <PageHeader
          title="Internet Speed Test"
          subtitle="Measure connection performance and network quality."
          actions={<StatusIndicator variation={readinessVariation} label={headerLabel} />}
        />
        <div className="mt-2">
          <IntegrationNotice>
            {!nativeRuntime ? (
              <>{previewMessage}</>
            ) : error ? (
              <>Backend bridge unavailable — {error}.</>
            ) : speedError ? (
              <>
                Native command <code className="font-mono">{speedError.command}</code> failed — {speedError.reason}.
              </>
            ) : (
              <>
                Live measurement engine — real-world socket tests bound to chosen interfaces.
              </>
            )}
          </IntegrationNotice>
        </div>
      </section>

      {/* Hero Speedometer & Primary Controls Card */}
      <section className="rounded-xl2 border border-charcoal-600 bg-elevated shadow-panel p-5">
        <div className="flex flex-col items-center gap-4">
          <Speedometer
            valueMbps={
              running && progress?.currentMbps !== null && progress?.currentMbps !== undefined && progress.currentMbps > 0
                ? Number(progress.currentMbps.toFixed(2))
                : currentReport
                  ? Number(currentReport.downloadMbps.toFixed(2))
                  : null
            }
            caption={running ? `Running: ${progress?.stage ?? "testing"}` : "Connection speed"}
            pending={!running && !currentReport}
            pendingReason={
              running
                ? "A measurement is running — the gauge fills when the report completes."
                : "No completed measurement yet. Click Start Test to begin."
            }
          />

          <div className="flex w-full max-w-3xl items-center justify-between gap-2">
            <span className="text-xs font-medium text-ink-secondary">Measured Result</span>
            <Badge tone={displayedProfile === "streaming" ? "accent" : "neutral"}>
              Profile: {formatUsageProfileLabel(displayedProfile)}
            </Badge>
          </div>

          {/* 5-Metric Row directly below Speedometer: Download, Upload, Latency, Jitter, Packet Loss */}
          <div className="grid w-full max-w-3xl grid-cols-2 gap-2.5 sm:grid-cols-5">
            <SpeedTestResultCard label="Download" value={currentReport ? currentReport.downloadMbps.toFixed(2) : "—"} sub="Mbps" />
            <SpeedTestResultCard label="Upload" value={currentReport ? currentReport.uploadMbps.toFixed(2) : "—"} sub="Mbps" />
            <SpeedTestResultCard label="Latency" value={currentReport ? currentReport.pingMs.toFixed(2) : "—"} sub="ms" />
            <SpeedTestResultCard label="Jitter" value={currentReport ? currentReport.jitterMs.toFixed(2) : "—"} sub="ms" />
            <SpeedTestResultCard label="Packet Loss" value={currentReport ? currentReport.lossPct.toFixed(2) : "—"} sub="%" />
          </div>

          {/* Primary Action Controls Row */}
          <div className="mt-1 flex w-full max-w-3xl flex-wrap items-center justify-between gap-3 border-t border-charcoal-700/60 pt-3">
            <div className="flex flex-1 min-w-[240px] items-center gap-2">
              <label htmlFor="speed-interface" className="whitespace-nowrap text-xs font-medium text-ink-secondary">
                Connection:
              </label>
              <select
                id="speed-interface"
                value={selectedInterfaceId}
                onChange={(e) => setSelectedInterfaceId(e.target.value)}
                disabled={!nativeRuntime || running}
                className="h-8 flex-1 rounded-lg border border-slate-600 bg-field px-2.5 text-xs text-ink-primary focus:border-accent-cyan focus:outline-none focus:ring-1 focus:ring-accent-cyan/50 disabled:cursor-not-allowed disabled:border-charcoal-600/60 disabled:text-ink-muted"
              >
                <option value="multi-wan">{combinedLabel}</option>
                {activePhysicalAdapters.map((item) => (
                  <option key={item.iface.id} value={item.iface.id}>
                    {item.label}
                  </option>
                ))}
                <option value="">Auto (Default Network)</option>
                {showAllAdapters && otherAdapters.length > 0 && (
                  <optgroup label="Virtual & Disconnected">
                    {otherAdapters.map((item) => (
                      <option key={item.iface.id} value={item.iface.id}>
                        {item.label}
                      </option>
                    ))}
                  </optgroup>
                )}
              </select>
            </div>

            <div className="flex items-center gap-2">
              <Button
                variant="primary"
                onClick={() => void start()}
                disabled={!nativeRuntime || running || speedState === "loading"}
                disabledReason={
                  !nativeRuntime
                    ? "The native bridge is unavailable in a browser preview."
                    : running
                      ? "A measurement is already running."
                      : "Starting the measurement engine."
                }
              >
                Start Test
              </Button>
              {running && (
                <Button
                  onClick={() => void cancelCurrentSpeedTest()}
                  disabled={!nativeRuntime || !running}
                  disabledReason={running ? "Cancelling the running measurement." : "Nothing is running to cancel."}
                >
                  Cancel Test
                </Button>
              )}
            </div>
          </div>
          {isMultiWan && activePhysicalCount < 2 && !running && (
            <div className="mt-2.5 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3.5 py-2 text-xs text-amber-300">
              Connect a 2nd network (e.g. Wi-Fi + Mobile USB) to test combined speed. Currently {activePhysicalCount} active.
            </div>
          )}
        </div>

        {speedStatus?.state === "failed" && speedStatus.error && (() => {
          const norm = normalizeUiError(speedStatus.error, "speed-test");
          return (
            <div className="mt-3 rounded-xl border border-status-danger/40 bg-status-danger/10 px-4 py-3 text-xs text-status-danger">
              <div className="font-semibold">{norm.title}: {norm.message}</div>
              <div className="mt-1 text-[11px] text-ink-secondary">Tip: {norm.recoveryGuidance}</div>
            </div>
          );
        })()}
      </section>

      {/* Test History */}
      <section>
        <SectionHeader title="Test history" description="Recent verified speed test records." />
        <div className="rounded-xl2 border border-charcoal-600 bg-elevated shadow-panel">
          <InterfaceUsageTable
            headers={["Date", "Interface", "Profile", "Download", "Upload", "Ping", "Status"]}
            rows={historyRows}
            emptyState={
              <EmptyState
                icon={<IconSpeed size={18} />}
                title="No speed tests recorded"
                description="Completed speed tests will appear here."
              />
            }
          />
        </div>
      </section>

      {/* Collapsible Advanced Settings & Detailed Stages */}
      <section>
        <details className="group rounded-xl2 border border-charcoal-600 bg-elevated shadow-panel">
          <summary className="flex cursor-pointer items-center justify-between p-4 text-xs font-medium text-ink-secondary hover:text-ink-primary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-accent-cyan/50">
            <span>Advanced Settings & Engine Diagnostics</span>
            <span className="text-[11px] text-ink-muted transition-transform group-open:rotate-180">▼</span>
          </summary>
          <div className="grid gap-4 border-t border-charcoal-700/60 p-4 xl:grid-cols-2">
            <div>
              <div className="text-xs font-semibold text-ink-primary mb-2">Test Configuration</div>
              <div className="space-y-3">
                <div>
                  <label className="mb-1 block text-xs font-medium text-ink-secondary" htmlFor="speed-server-url">
                    Test server URL
                  </label>
                  <input
                    id="speed-server-url"
                    type="text"
                    value={serverUrl}
                    onChange={(e) => setServerUrl(e.target.value)}
                    disabled={!nativeRuntime || running}
                    className="h-8 w-full rounded-lg border border-charcoal-600 bg-field px-2.5 text-xs text-ink-primary disabled:cursor-not-allowed disabled:text-ink-muted"
                  />
                  <p className="mt-1 text-[10px] text-ink-muted">
                    HTTPS only. Self-signed certificates are accepted for loopback.
                  </p>
                </div>
                <KeyValue label="Download payload" value={`${(DOWNLOAD_BYTES / 1024 / 1024).toFixed(0)} MiB`} />
                <KeyValue label="Upload payload" value={`${(UPLOAD_BYTES / 1024 / 1024).toFixed(0)} MiB`} />
                <KeyValue label="Ping samples" value={String(PING_SAMPLES)} />
                <KeyValue label="Timeout" value={`${TIMEOUT_SECS}s`} />
                <label className="flex items-center gap-2 pt-1 text-xs text-ink-secondary cursor-pointer select-none">
                  <input
                    type="checkbox"
                    checked={showAllAdapters}
                    onChange={(e) => setShowAllAdapters(e.target.checked)}
                    disabled={!nativeRuntime || running}
                    className="rounded border-charcoal-600 bg-field text-accent-cyan focus:ring-accent-cyan/50"
                  />
                  <span>Show virtual &amp; disconnected adapters</span>
                </label>
                {currentReport && (
                  <div className="mt-3 rounded-lg border border-charcoal-700/60 bg-surface/50 p-2.5 text-[11px] text-ink-secondary space-y-1">
                    <div>Server: {currentReport.serverName || currentReport.serverUrl}</div>
                    {"serverObservedClientIp" in currentReport && (
                      <div>Observed IP: {(currentReport as BackendSpeedTestReport).serverObservedClientIp}</div>
                    )}
                    <div>Bound adapter: {currentReport.interfaceLocalIp ?? "default route"}</div>
                    <div>Usage profile: {formatUsageProfileLabel(displayedProfile)}</div>
                    <div>Duration: {currentReport.durationMs} ms</div>
                    <div>Started: {formatTimestamp(currentReport.startedAt)}</div>
                    <div>Completed: {formatTimestamp(currentReport.completedAt)}</div>
                  </div>
                )}
              </div>
            </div>

            <div>
              <div className="text-xs font-semibold text-ink-primary mb-2">Pipeline Stages</div>
              <ol className="space-y-2.5">
                {stageOrder.map((s, i) => (
                  <li key={s.id}>
                    <SpeedTestStage index={i + 1} title={s.title} description={s.description} state={stageStates[i]} />
                  </li>
                ))}
              </ol>
              {progress?.detail && (
                <div className="mt-3 text-[11px] text-ink-secondary">{progress.detail}</div>
              )}
            </div>
          </div>
        </details>
      </section>
    </PageContainer>
  );
}
