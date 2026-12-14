import { useEffect, useMemo, useState } from "react";
import {
  listNetworkInterfaces,
  openDownloadFile,
  openDownloadFolder,
  type BackendInterface,
  type DownloadRecord,
  type LinkPolicy,
} from "../api";
import { AddDownloadDialog } from "../components/AddDownloadDialog";
import { DownloadSettingsPanel } from "../components/DownloadSettingsPanel";
import { isPhoneUsbAdapter, hasUsableIpv4 } from "../lib/connectionLabels";
import { cn } from "../lib/cn";
import { useDownloadsStore, type DownloadFilterTab } from "../store/downloadsStore";
import { useNativeRuntime } from "../store/systemStore";

function formatBytes(bytes: number | null): string {
  if (bytes === null || bytes === undefined) return "Unknown";
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

function formatSpeed(bps: number): string {
  if (!bps || bps <= 1) return "0.0 Mbps";
  const mbps = bps / 1_000_000;
  const mbPerSec = bps / 8 / (1024 * 1024);
  return `${mbps.toFixed(1)} Mbps (${mbPerSec.toFixed(2)} MB/s)`;
}

function formatEta(secs: number | null): string {
  if (secs === null || !Number.isFinite(secs) || secs <= 0) return "—";
  const rounded = Math.ceil(secs);
  if (rounded < 60) return `${rounded}s left`;
  const mins = Math.floor(rounded / 60);
  const rem = rounded % 60;
  if (mins < 60) return `${mins}m ${rem}s left`;
  const hrs = Math.floor(mins / 60);
  return `${hrs}h ${mins % 60}m left`;
}

function statusPill(status: DownloadRecord["status"]) {
  switch (status) {
    case "downloading":
      return { label: "Downloading", cls: "bg-blue-100 text-blue-800" };
    case "completed":
      return { label: "Completed", cls: "bg-emerald-100 text-emerald-800" };
    case "paused":
      return { label: "Paused", cls: "bg-slate-100 text-slate-700" };
    case "queued":
    case "probing":
      return { label: "Queued", cls: "bg-sky-100 text-sky-800" };
    case "waiting_for_network":
      return { label: "Waiting for connection", cls: "bg-amber-100 text-amber-800" };
    case "waiting_for_budget":
      return { label: "Phone limit reached", cls: "bg-amber-100 text-amber-900" };
    case "verifying":
      return { label: "Verifying checksum", cls: "bg-indigo-100 text-indigo-800" };
    case "failed":
      return { label: "Failed", cls: "bg-rose-100 text-rose-800" };
    case "cancelled":
      return { label: "Cancelled", cls: "bg-slate-100 text-slate-500" };
  }
}

export default function DownloadsPage() {
  const { isTauri: nativeRuntime } = useNativeRuntime();
  const {
    downloads,
    summary,
    settings,
    detailsById,
    filterTab,
    searchQuery,
    loading,
    error,
    addModalOpen,
    setFilterTab,
    setSearchQuery,
    setAddModalOpen,
    refreshAll,
    fetchDetail,
    pauseOne,
    resumeOne,
    cancelOne,
    retryOne,
    pauseAll,
    resumeAll,
    clearCompleted,
    setSpeedLimit,
    setLinkPolicy,
    verifyChecksum,
    subscribeNativeEvents,
  } = useDownloadsStore();

  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [showSettings, setShowSettings] = useState(false);
  const [interfaces, setInterfaces] = useState<BackendInterface[]>([]);
  const [actionMsg, setActionMsg] = useState<string | null>(null);
  const [verifyInputs, setVerifyInputs] = useState<Record<string, string>>({});

  useEffect(() => {
    void refreshAll();
    if (nativeRuntime) {
      void listNetworkInterfaces()
        .then(setInterfaces)
        .catch(() => {});
    }
    let unsub: (() => void) | undefined;
    void subscribeNativeEvents().then((fn) => {
      unsub = fn;
    });
    return () => {
      if (unsub) unsub();
    };
  }, [nativeRuntime, refreshAll, subscribeNativeEvents]);

  const hasPhoneLinkConnected = useMemo(
    () => interfaces.some((i) => i.isUp && hasUsableIpv4(i) && isPhoneUsbAdapter(i)),
    [interfaces],
  );

  const filteredDownloads = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    return downloads.filter((d) => {
      if (filterTab === "active") {
        if (
          !["downloading", "probing", "verifying", "waiting_for_network", "waiting_for_budget"].includes(
            d.status,
          )
        ) {
          return false;
        }
      } else if (filterTab === "queued" && d.status !== "queued") {
        return false;
      } else if (filterTab === "completed" && d.status !== "completed") {
        return false;
      } else if (filterTab === "failed" && d.status !== "failed" && d.status !== "cancelled") {
        return false;
      }

      if (q && !d.fileName.toLowerCase().includes(q) && !d.urlRedacted.toLowerCase().includes(q)) {
        return false;
      }
      return true;
    });
  }, [downloads, filterTab, searchQuery]);

  const toggleExpand = (id: string) => {
    const next = expandedId === id ? null : id;
    setExpandedId(next);
    if (next) {
      void fetchDetail(next);
    }
  };

  const budget = summary?.phoneBudget;
  const totalBytesSplit = downloads.reduce(
    (acc, d) => {
      acc.wifi += d.wifiBytes;
      acc.phone += d.phoneBytes;
      return acc;
    },
    { wifi: 0, phone: 0 },
  );
  const grandSplit = totalBytesSplit.wifi + totalBytesSplit.phone;
  const wifiSharePct = grandSplit > 0 ? Math.round((totalBytesSplit.wifi / grandSplit) * 100) : null;
  const phoneSharePct = grandSplit > 0 ? 100 - (wifiSharePct ?? 0) : null;

  return (
    <div className="mx-auto max-w-[1200px] space-y-6 px-6 py-7">
      {/* Header */}
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div>
          <h1 className="text-2xl font-bold tracking-tight text-slate-900">Downloads</h1>
          <p className="mt-1 text-sm text-slate-600">
            Combine your available connections for large files while keeping mobile data within your limit.
          </p>
        </div>

        <div className="flex flex-wrap items-center gap-2.5">
          <button
            type="button"
            onClick={() => setShowSettings((v) => !v)}
            className="rounded-xl border border-slate-300 bg-white px-3.5 py-2 text-sm font-medium text-slate-700 hover:bg-slate-50"
          >
            {showSettings ? "Hide settings" : "Settings"}
          </button>
          <button
            type="button"
            onClick={() => void pauseAll()}
            className="rounded-xl border border-slate-300 bg-white px-3.5 py-2 text-sm font-medium text-slate-700 hover:bg-slate-50"
          >
            Pause all
          </button>
          <button
            type="button"
            onClick={() => void resumeAll()}
            className="rounded-xl border border-slate-300 bg-white px-3.5 py-2 text-sm font-medium text-slate-700 hover:bg-slate-50"
          >
            Resume all
          </button>
          <button
            type="button"
            onClick={() => void clearCompleted()}
            className="rounded-xl border border-slate-300 bg-white px-3.5 py-2 text-sm font-medium text-slate-700 hover:bg-slate-50"
          >
            Clear finished
          </button>
          <button
            type="button"
            onClick={() => setAddModalOpen(true)}
            className="rounded-xl bg-blue-600 px-4 py-2 text-sm font-semibold text-white shadow-sm hover:bg-blue-700"
          >
            Add download
          </button>
        </div>
      </div>

      {/* Summary KPI Row */}
      <section aria-label="Download summary" className="grid grid-cols-1 gap-4 md:grid-cols-3">
        <div className="rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
          <div className="text-xs font-semibold uppercase tracking-wide text-slate-500">
            Active speed
          </div>
          <div className="mt-2 text-2xl font-bold text-slate-900 tabular-nums">
            {summary ? `${(summary.totalSpeedBps / 1_000_000).toFixed(1)} Mbps` : "0.0 Mbps"}
          </div>
          <p className="mt-1 text-xs text-slate-500 tabular-nums">
            {summary
              ? `${summary.activeCount} downloading · ${summary.queuedCount} queued · ${summary.completedCount} done`
              : "Waiting for download status"}
          </p>
        </div>

        <div className="rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
          <div className="text-xs font-semibold uppercase tracking-wide text-slate-500">
            Connection share
          </div>
          <div className="mt-2 text-2xl font-bold text-slate-900 tabular-nums">
            {wifiSharePct !== null && phoneSharePct !== null
              ? `Wi-Fi ${wifiSharePct}% · Phone ${phoneSharePct}%`
              : "No transfers yet"}
          </div>
          <p className="mt-1 text-xs text-slate-500 tabular-nums">
            {grandSplit > 0
              ? `Wi-Fi ${formatBytes(totalBytesSplit.wifi)} · Phone ${formatBytes(totalBytesSplit.phone)}`
              : "Per-link split appears once transfers run."}
          </p>
        </div>

        <div className="rounded-2xl border border-slate-200 bg-white p-5 shadow-sm">
          <div className="flex items-center justify-between gap-2">
            <span className="text-xs font-semibold uppercase tracking-wide text-slate-500">
              Phone data budget
            </span>
            {budget?.blocked100 ? (
              <span className="rounded-full bg-amber-100 px-2 py-0.5 text-xs font-semibold text-amber-900">
                100% cap reached
              </span>
            ) : budget?.warn80 ? (
              <span className="rounded-full bg-amber-100 px-2 py-0.5 text-xs font-semibold text-amber-800">
                80%+ warning
              </span>
            ) : null}
          </div>
          <div className="mt-2 text-2xl font-bold text-slate-900 tabular-nums">
            {budget ? formatBytes(budget.dailyUsedBytes) : "0 B"}
            {budget && budget.dailyLimitMib > 0 ? (
              <span className="ml-1.5 text-sm font-normal text-slate-500">
                / {budget.dailyLimitMib} MB
              </span>
            ) : null}
          </div>
          <p className="mt-1 text-xs text-slate-500">
            {budget && budget.dailyLimitMib > 0
              ? "Stops phone traffic automatically at 100%."
              : "No daily mobile limit configured."}
          </p>
        </div>
      </section>

      {showSettings && (
        <DownloadSettingsPanel settings={settings} onClose={() => setShowSettings(false)} />
      )}

      {/* Honest limitation note */}
      <div className="rounded-xl border border-slate-200 bg-slate-50 px-4 py-2.5 text-xs text-slate-600">
        Speed gain applies when a server supports multi-part downloads. Single-connection links
        automatically run over one connection and preserve safety.
      </div>

      {error && (
        <div className="rounded-xl border border-rose-200 bg-rose-50 px-4 py-3 text-sm text-rose-800">
          {error}
        </div>
      )}
      {actionMsg && (
        <div className="rounded-xl border border-amber-200 bg-amber-50 px-4 py-3 text-sm text-amber-900">
          {actionMsg}
        </div>
      )}

      {/* Filter bar + Search */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap gap-1.5" role="tablist" aria-label="Download status filters">
          {(
            [
              ["all", "All"],
              ["active", "Active"],
              ["queued", "Queued"],
              ["completed", "Completed"],
              ["failed", "Failed"],
            ] as [DownloadFilterTab, string][]
          ).map(([id, label]) => (
            <button
              key={id}
              type="button"
              role="tab"
              aria-selected={filterTab === id}
              onClick={() => setFilterTab(id)}
              className={cn(
                "rounded-xl px-3.5 py-1.5 text-sm font-medium transition",
                filterTab === id
                  ? "bg-slate-900 text-white"
                  : "border border-slate-200 bg-white text-slate-700 hover:bg-slate-50",
              )}
            >
              {label}
            </button>
          ))}
        </div>

        <input
          type="search"
          value={searchQuery}
          onChange={(e) => setSearchQuery(e.target.value)}
          placeholder="Search file or link..."
          aria-label="Search downloads"
          className="w-full max-w-xs rounded-xl border border-slate-300 bg-white px-3.5 py-1.5 text-sm text-slate-900 focus:border-blue-500 focus:outline-none"
        />
      </div>

      {/* Downloads list */}
      {loading && downloads.length === 0 ? (
        <div className="space-y-3">
          {[0, 1].map((i) => (
            <div key={i} className="h-24 animate-pulse rounded-2xl border border-slate-200 bg-white p-5" />
          ))}
        </div>
      ) : filteredDownloads.length === 0 ? (
        <div className="rounded-2xl border border-dashed border-slate-300 bg-white px-6 py-12 text-center">
          <p className="text-base font-semibold text-slate-800">No downloads here yet</p>
          <p className="mt-1 text-sm text-slate-500">
            Paste a link to download large installers, archives, or media across your connections.
          </p>
          <button
            type="button"
            onClick={() => setAddModalOpen(true)}
            className="mt-4 rounded-xl bg-blue-600 px-4 py-2 text-sm font-semibold text-white hover:bg-blue-700"
          >
            Add download
          </button>
        </div>
      ) : (
        <div className="space-y-3">
          {filteredDownloads.map((dl) => {
            const badge = statusPill(dl.status);
            const expanded = expandedId === dl.id;
            const detail = detailsById[dl.id];

            return (
              <div
                key={dl.id}
                className="rounded-2xl border border-slate-200 bg-white p-5 shadow-sm"
              >
                <div className="flex flex-wrap items-start justify-between gap-4">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2.5">
                      <span className="truncate text-base font-semibold text-slate-900">
                        {dl.fileName}
                      </span>
                      <span className={cn("rounded-full px-2.5 py-0.5 text-xs font-semibold", badge.cls)}>
                        {badge.label}
                      </span>
                      {!dl.rangeSupported && (
                        <span className="rounded-full bg-slate-100 px-2 py-0.5 text-xs text-slate-600">
                          Single link
                        </span>
                      )}
                    </div>
                    <p className="mt-1 truncate text-xs text-slate-500">{dl.urlRedacted}</p>
                  </div>

                  {/* Row Actions */}
                  <div className="flex flex-wrap items-center gap-2">
                    {dl.status === "downloading" || dl.status === "queued" ? (
                      <button
                        type="button"
                        onClick={() => void pauseOne(dl.id)}
                        className="rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-semibold text-slate-700 hover:bg-slate-50"
                      >
                        Pause
                      </button>
                    ) : null}

                    {dl.status === "paused" ||
                    dl.status === "waiting_for_network" ||
                    dl.status === "waiting_for_budget" ? (
                      <button
                        type="button"
                        onClick={() => void resumeOne(dl.id)}
                        className="rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-semibold text-white hover:bg-blue-700"
                      >
                        Resume
                      </button>
                    ) : null}

                    {dl.status === "failed" || dl.status === "cancelled" ? (
                      <button
                        type="button"
                        onClick={() => void retryOne(dl.id)}
                        className="rounded-lg bg-blue-600 px-3 py-1.5 text-xs font-semibold text-white hover:bg-blue-700"
                      >
                        Retry
                      </button>
                    ) : null}

                    {dl.status !== "completed" && dl.status !== "cancelled" ? (
                      <button
                        type="button"
                        onClick={() => void cancelOne(dl.id, true)}
                        className="rounded-lg border border-rose-200 px-3 py-1.5 text-xs font-semibold text-rose-700 hover:bg-rose-50"
                      >
                        Cancel
                      </button>
                    ) : null}

                    {dl.status === "completed" && (
                      <>
                        <button
                          type="button"
                          onClick={() =>
                            void openDownloadFile(dl.id).catch((e) =>
                              setActionMsg(e instanceof Error ? e.message : "Could not open file."),
                            )
                          }
                          className="rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-semibold text-slate-700 hover:bg-slate-50"
                        >
                          Open file
                        </button>
                        <button
                          type="button"
                          onClick={() =>
                            void openDownloadFolder(dl.id).catch((e) =>
                              setActionMsg(e instanceof Error ? e.message : "Could not open folder."),
                            )
                          }
                          className="rounded-lg border border-slate-300 px-3 py-1.5 text-xs font-semibold text-slate-700 hover:bg-slate-50"
                        >
                          Open folder
                        </button>
                      </>
                    )}

                    <button
                      type="button"
                      onClick={() => toggleExpand(dl.id)}
                      className="rounded-lg px-2.5 py-1.5 text-xs font-semibold text-blue-700 hover:bg-blue-50"
                    >
                      {expanded ? "Hide details" : "Details"}
                    </button>
                  </div>
                </div>

                {/* Progress Bar & Live Throughput */}
                <div className="mt-3.5 space-y-1.5">
                  <div className="h-2.5 w-full overflow-hidden rounded-full bg-slate-100">
                    <div
                      className={cn(
                        "h-full rounded-full transition-[width] duration-200",
                        dl.status === "completed"
                          ? "bg-emerald-500"
                          : dl.status === "failed"
                            ? "bg-rose-500"
                            : "bg-blue-600",
                      )}
                      style={{ width: `${Math.min(100, Math.max(0, dl.progressPct))}%` }}
                    />
                  </div>
                  <div className="flex flex-wrap items-center justify-between gap-2 text-xs text-slate-600 tabular-nums">
                    <span>
                      {formatBytes(dl.downloadedBytes)} / {formatBytes(dl.totalBytes)} (
                      {dl.progressPct.toFixed(1)}%)
                    </span>
                    <span>
                      {dl.status === "downloading" ? formatSpeed(dl.speedBps) : "—"} ·{" "}
                      {dl.status === "downloading" ? formatEta(dl.etaSeconds) : `${dl.segmentsCompleted}/${dl.segmentsTotal} parts`}
                    </span>
                  </div>
                </div>

                {dl.errorMessage && (
                  <p className="mt-2 rounded-lg bg-rose-50 px-3 py-2 text-xs text-rose-800">
                    {dl.errorMessage}
                  </p>
                )}

                {/* Expanded Per-Link Telemetry & Controls */}
                {expanded && (
                  <div className="mt-4 space-y-4 border-t border-slate-100 pt-4 text-xs">
                    <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
                      <div className="rounded-xl bg-slate-50 p-3.5">
                        <div className="font-semibold text-slate-700">Wi-Fi contribution</div>
                        <div className="mt-1 text-sm font-bold text-slate-900 tabular-nums">
                          {formatBytes(dl.wifiBytes)} · {formatSpeed(dl.wifiBps)}
                        </div>
                        <div className="mt-0.5 text-slate-500 tabular-nums">
                          Active connections: {dl.activeWifiConnections}
                        </div>
                      </div>

                      <div className="rounded-xl bg-slate-50 p-3.5">
                        <div className="font-semibold text-slate-700">Phone USB contribution</div>
                        <div className="mt-1 text-sm font-bold text-slate-900 tabular-nums">
                          {formatBytes(dl.phoneBytes)} · {formatSpeed(dl.phoneBps)}
                        </div>
                        <div className="mt-0.5 text-slate-500 tabular-nums">
                          Active connections: {dl.activePhoneConnections}
                        </div>
                      </div>
                    </div>

                    {/* Per-download Speed Limit & Link Policy */}
                    <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
                      <div className="flex items-center justify-between gap-2 rounded-xl border border-slate-200 px-3.5 py-2.5">
                        <label htmlFor={`policy-${dl.id}`} className="font-medium text-slate-700">
                          Connection policy
                        </label>
                        <select
                          id={`policy-${dl.id}`}
                          value={dl.linkPolicy}
                          onChange={(e) => void setLinkPolicy(dl.id, e.target.value as LinkPolicy)}
                          className="rounded-lg border border-slate-300 bg-white px-2.5 py-1 text-xs text-slate-900"
                        >
                          <option value="balanced">Balanced</option>
                          <option value="max_speed">Max speed</option>
                          <option value="save_phone_data">Save phone data</option>
                        </select>
                      </div>

                      <div className="flex items-center justify-between gap-2 rounded-xl border border-slate-200 px-3.5 py-2.5">
                        <label htmlFor={`limit-${dl.id}`} className="font-medium text-slate-700">
                          Download speed cap
                        </label>
                        <select
                          id={`limit-${dl.id}`}
                          value={dl.speedLimitBps}
                          onChange={(e) => void setSpeedLimit(dl.id, Number(e.target.value))}
                          className="rounded-lg border border-slate-300 bg-white px-2.5 py-1 text-xs text-slate-900"
                        >
                          <option value={0}>Unlimited</option>
                          <option value={5 * 1024 * 1024}>5 MB/s (40 Mbps)</option>
                          <option value={2 * 1024 * 1024}>2 MB/s (16 Mbps)</option>
                          <option value={1024 * 1024}>1 MB/s (8 Mbps)</option>
                          <option value={512 * 1024}>512 KB/s</option>
                        </select>
                      </div>
                    </div>

                    {/* SHA-256 Checksum */}
                    <div className="rounded-xl border border-slate-200 p-3.5">
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <span className="font-semibold text-slate-700">File integrity (SHA-256)</span>
                        {dl.verifiedSha256 && (
                          <span className="font-mono text-[11px] text-emerald-700">
                            {dl.verifiedSha256}
                          </span>
                        )}
                      </div>
                      <div className="mt-2 flex gap-2">
                        <input
                          id={`sha-${dl.id}`}
                          name="expectedSha256"
                          aria-label="Expected SHA-256 checksum"
                          type="text"
                          value={verifyInputs[dl.id] ?? dl.expectedSha256 ?? ""}
                          onChange={(e) =>
                            setVerifyInputs((m) => ({ ...m, [dl.id]: e.target.value }))
                          }
                          placeholder="Paste expected SHA-256 digest to check"
                          className="flex-1 rounded-lg border border-slate-300 px-2.5 py-1.5 font-mono text-xs"
                        />
                        <button
                          type="button"
                          onClick={() =>
                            void verifyChecksum(
                              dl.id,
                              (verifyInputs[dl.id] ?? dl.expectedSha256 ?? "").trim() || undefined,
                            )
                          }
                          className="rounded-lg bg-slate-900 px-3 py-1.5 text-xs font-semibold text-white hover:bg-slate-800"
                        >
                          Verify
                        </button>
                      </div>
                    </div>

                    {detail && detail.recentEvents.length > 0 && (
                      <div>
                        <div className="mb-1.5 font-semibold text-slate-700">Activity log</div>
                        <ul className="space-y-1 text-slate-600">
                          {detail.recentEvents.slice(0, 5).map((ev, idx) => (
                            <li key={`${ev.createdAt}-${idx}`} className="flex justify-between gap-3">
                              <span className="truncate">{ev.message}</span>
                              <span className="shrink-0 text-slate-400">
                                {ev.eventType}
                              </span>
                            </li>
                          ))}
                        </ul>
                      </div>
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}

      <AddDownloadDialog
        open={addModalOpen}
        onClose={() => setAddModalOpen(false)}
        settings={settings}
        hasPhoneLinkConnected={hasPhoneLinkConnected}
      />
    </div>
  );
}
