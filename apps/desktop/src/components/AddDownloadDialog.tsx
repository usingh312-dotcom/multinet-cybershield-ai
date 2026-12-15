import { useEffect, useState } from "react";
import {
  probeDownloadUrl,
  type DownloadProbeResult,
  type DownloadSettings,
  type LinkPolicy,
} from "../api";
import {
  extractUrlHost,
  isVideoStreamingHost,
  mapDownloadDialogError,
  type MappedDownloadError,
} from "../lib/downloadErrors";
import { useDownloadsStore } from "../store/downloadsStore";
import { IconX } from "./ui/icons";

function formatBytes(bytes: number | null): string {
  if (bytes === null || bytes === undefined) return "Unknown size";
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

export function AddDownloadDialog({
  open,
  onClose,
  settings,
  hasPhoneLinkConnected,
}: {
  open: boolean;
  onClose: () => void;
  settings: DownloadSettings | null;
  hasPhoneLinkConnected: boolean;
}) {
  const { addNewDownload, prefillUrl } = useDownloadsStore();

  const [url, setUrl] = useState(prefillUrl);
  const [probing, setProbing] = useState(false);
  const [probe, setProbe] = useState<DownloadProbeResult | null>(null);
  const [allowHtmlOverride, setAllowHtmlOverride] = useState(false);

  const [dialogError, setDialogError] = useState<MappedDownloadError | null>(null);
  const [errorDetailsOpen, setErrorDetailsOpen] = useState(false);
  const [advancedOpen, setAdvancedOpen] = useState(false);

  const [fileName, setFileName] = useState("");
  const [destDir, setDestDir] = useState(settings?.defaultDir ?? "");
  const [expectedSha256, setExpectedSha256] = useState("");
  const [linkPolicy, setLinkPolicy] = useState<LinkPolicy>(
    settings?.defaultLinkPolicy ?? "balanced",
  );
  const [connectionsPerLink, setConnectionsPerLink] = useState<number>(
    settings?.defaultConnectionsPerLink ?? 4,
  );
  const [confirmOver1GbPhone, setConfirmOver1GbPhone] = useState(false);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (open) {
      setUrl(prefillUrl || "");
      setDestDir(settings?.defaultDir ?? "");
      setLinkPolicy(settings?.defaultLinkPolicy ?? "balanced");
      setConnectionsPerLink(settings?.defaultConnectionsPerLink ?? 4);
      setProbe(null);
      setAllowHtmlOverride(false);
      setDialogError(null);
      setErrorDetailsOpen(false);
      setAdvancedOpen(false);
      setExpectedSha256("");
      setConfirmOver1GbPhone(false);
      setFileName("");
    }
  }, [open, prefillUrl, settings]);

  if (!open) return null;

  const needsPhoneOver1GbConsent =
    Boolean(probe?.requiresOver1gbConfirm) &&
    (settings?.phoneOver1gbConfirm ?? true) &&
    hasPhoneLinkConnected &&
    linkPolicy !== "save_phone_data";

  const runProbe = async (forceAllowHtml = false) => {
    const trimmed = url.trim();
    if (!trimmed) {
      setProbe(null);
      setAllowHtmlOverride(false);
      setErrorDetailsOpen(false);
      setDialogError({
        headline: "Paste an HTTPS or HTTP download link first.",
        details: "",
        canDownloadAnyway: false,
        category: "invalid_url",
      });
      return;
    }

    if (!forceAllowHtml && isVideoStreamingHost(trimmed)) {
      setProbe(null);
      setAllowHtmlOverride(false);
      setErrorDetailsOpen(false);
      setDialogError(
        mapDownloadDialogError(
          new Error(`Unsupported video host: ${extractUrlHost(trimmed)}`),
          trimmed,
        ),
      );
      return;
    }

    setProbing(true);
    setDialogError(null);
    setErrorDetailsOpen(false);
    try {
      const res = await probeDownloadUrl(trimmed, forceAllowHtml);
      setProbe(res);
      setAllowHtmlOverride(forceAllowHtml);
      setFileName(res.fileName);
    } catch (err) {
      setProbe(null);
      setAllowHtmlOverride(false);
      setDialogError(mapDownloadDialogError(err, trimmed));
    } finally {
      setProbing(false);
    }
  };

  const handleStart = async (e: React.FormEvent) => {
    e.preventDefault();
    const trimmed = url.trim();
    if (!trimmed || !probe) {
      return;
    }
    if (needsPhoneOver1GbConsent && !confirmOver1GbPhone) {
      setDialogError({
        headline: "Confirm mobile data use for files 1 GB or larger, or pick Save phone data.",
        details: "",
        canDownloadAnyway: false,
        category: "confirmation",
      });
      return;
    }

    setSubmitting(true);
    setDialogError(null);
    setErrorDetailsOpen(false);
    try {
      await addNewDownload({
        url: trimmed,
        destDir: destDir.trim() || undefined,
        fileName: fileName.trim() || undefined,
        expectedSha256: expectedSha256.trim() || undefined,
        linkPolicy,
        connectionsPerLink,
        allowPhoneOver1gb: confirmOver1GbPhone,
        allowHtml: allowHtmlOverride ? true : undefined,
        startImmediately: true,
      });
      onClose();
    } catch (err) {
      setDialogError(mapDownloadDialogError(err, trimmed));
    } finally {
      setSubmitting(false);
    }
  };

  const finalHost = probe
    ? extractUrlHost(probe.finalUrlRedacted || probe.urlRedacted)
    : "";

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby="add-download-title"
      className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/45 p-4 backdrop-blur-xs"
    >
      <div className="w-full max-w-xl rounded-2xl border border-slate-200 bg-white p-6 shadow-2xl">
        <div className="flex items-center justify-between border-b border-slate-100 pb-3">
          <div>
            <h2 id="add-download-title" className="text-lg font-bold text-slate-900">
              Add download
            </h2>
            <p className="text-xs text-slate-500">
              Links run locally across your available connections without changing PC proxy settings.
            </p>
          </div>
          <button
            type="button"
            aria-label="Close add download dialog"
            onClick={onClose}
            className="rounded-lg p-1.5 text-slate-400 hover:bg-slate-100 hover:text-slate-700"
          >
            <IconX size={18} />
          </button>
        </div>

        <form onSubmit={handleStart} className="mt-4 space-y-4">
          <div>
            <label htmlFor="dl-url-input" className="block text-sm font-medium text-slate-700">
              Download URL (HTTPS / HTTP)
            </label>
            <div className="mt-1.5 flex gap-2">
              <input
                id="dl-url-input"
                type="url"
                value={url}
                onChange={(e) => {
                  setUrl(e.target.value);
                  setProbe(null);
                  setAllowHtmlOverride(false);
                  setDialogError(null);
                  setErrorDetailsOpen(false);
                }}
                placeholder="https://releases.ubuntu.com/..."
                className="flex-1 rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900 focus:border-blue-500 focus:outline-none"
                required
              />
              <button
                type="button"
                onClick={() => void runProbe(false)}
                disabled={probing || submitting}
                className="rounded-xl border border-slate-300 bg-slate-50 px-3.5 py-2 text-sm font-semibold text-slate-700 hover:bg-slate-100 disabled:opacity-60"
              >
                {probing ? "Checking..." : "Check link"}
              </button>
            </div>
          </div>

          {dialogError && (
            <div
              role="alert"
              className="rounded-xl border border-rose-200 bg-rose-50 px-3.5 py-2.5 text-xs text-rose-800"
            >
              <p className="font-medium leading-relaxed">{dialogError.headline}</p>
              {(dialogError.canDownloadAnyway || dialogError.details) && (
                <div className="mt-2 flex flex-wrap items-center gap-3">
                  {dialogError.canDownloadAnyway && (
                    <button
                      type="button"
                      onClick={() => void runProbe(true)}
                      disabled={probing || submitting}
                      className="rounded-lg border border-rose-300 bg-white px-2.5 py-1 text-xs font-semibold text-rose-800 hover:bg-rose-100 disabled:opacity-50"
                    >
                      Download anyway
                    </button>
                  )}
                  {dialogError.details && (
                    <button
                      type="button"
                      aria-expanded={errorDetailsOpen}
                      onClick={() => setErrorDetailsOpen((prev) => !prev)}
                      className="text-xs font-medium text-rose-700 underline underline-offset-2 hover:text-rose-900"
                    >
                      {errorDetailsOpen ? "Hide details" : "Details"}
                    </button>
                  )}
                </div>
              )}
              {errorDetailsOpen && dialogError.details && (
                <pre
                  data-testid="download-error-details"
                  className="mt-2 max-h-28 overflow-auto rounded-lg bg-rose-100/70 p-2 font-mono text-[11px] whitespace-pre-wrap break-all text-rose-900"
                >
                  {dialogError.details}
                </pre>
              )}
            </div>
          )}

          {probe && (
            <div className="rounded-xl border border-slate-200 bg-slate-50 p-3.5 text-xs">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="font-semibold text-slate-900">{probe.fileName}</span>
                <span className="font-semibold text-slate-700 tabular-nums">
                  {formatBytes(probe.contentLength)}
                </span>
              </div>
              <div className="mt-2 flex flex-wrap items-center justify-between gap-2">
                <span
                  className={
                    probe.rangeSupported
                      ? "rounded-full bg-emerald-100 px-2.5 py-0.5 font-semibold text-emerald-800"
                      : "rounded-full bg-amber-100 px-2.5 py-0.5 font-semibold text-amber-800"
                  }
                >
                  {probe.rangeSupported
                    ? "Fast download: supported"
                    : "Fast download: not supported (one connection)"}
                </span>
                {finalHost && (
                  <span className="text-slate-500">Host: {finalHost}</span>
                )}
              </div>
            </div>
          )}

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div>
              <label htmlFor="dl-filename-input" className="block text-xs font-medium text-slate-700">
                File name
              </label>
              <input
                id="dl-filename-input"
                type="text"
                value={fileName}
                onChange={(e) => setFileName(e.target.value)}
                placeholder="Auto-detected from link"
                className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900 focus:border-blue-500 focus:outline-none"
              />
            </div>

            <div>
              <label htmlFor="dl-dest-input" className="block text-xs font-medium text-slate-700">
                Save folder
              </label>
              <input
                id="dl-dest-input"
                type="text"
                value={destDir}
                onChange={(e) => setDestDir(e.target.value)}
                placeholder="C:\Users\...\Downloads"
                className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900 focus:border-blue-500 focus:outline-none"
              />
            </div>
          </div>

          <div>
            <label htmlFor="dl-policy-select" className="block text-xs font-medium text-slate-700">
              Connection mode
            </label>
            <select
              id="dl-policy-select"
              value={linkPolicy}
              onChange={(e) => setLinkPolicy(e.target.value as LinkPolicy)}
              className="mt-1 w-full rounded-xl border border-slate-300 bg-white px-3 py-2 text-sm text-slate-900 focus:border-blue-500 focus:outline-none"
            >
              <option value="balanced">Balanced (Wi-Fi + Phone)</option>
              <option value="max_speed">Max speed (favor fastest link)</option>
              <option value="save_phone_data">Save phone data (Wi-Fi only)</option>
            </select>
          </div>

          <div className="rounded-xl border border-slate-200 bg-slate-50/70 px-3 py-2">
            <button
              type="button"
              aria-expanded={advancedOpen}
              onClick={() => setAdvancedOpen((prev) => !prev)}
              className="flex w-full items-center justify-between text-xs font-semibold text-slate-700 hover:text-slate-900"
            >
              <span>Advanced options</span>
              <span>{advancedOpen ? "Hide" : "Show"}</span>
            </button>

            {advancedOpen && (
              <div className="mt-3 space-y-3 border-t border-slate-200 pt-3">
                <div>
                  <label htmlFor="dl-conns-select" className="block text-xs font-medium text-slate-700">
                    Parallel parts per connection
                  </label>
                  <select
                    id="dl-conns-select"
                    value={connectionsPerLink}
                    onChange={(e) => setConnectionsPerLink(Number(e.target.value))}
                    className="mt-1 w-full rounded-xl border border-slate-300 bg-white px-3 py-2 text-sm text-slate-900 focus:border-blue-500 focus:outline-none"
                  >
                    {[1, 2, 4, 6, 8].map((n) => (
                      <option key={n} value={n}>
                        {n} parallel {n === 1 ? "part" : "parts"}
                      </option>
                    ))}
                  </select>
                </div>

                <div>
                  <label htmlFor="dl-sha-input" className="block text-xs font-medium text-slate-700">
                    Expected SHA-256 checksum (optional)
                  </label>
                  <input
                    id="dl-sha-input"
                    type="text"
                    value={expectedSha256}
                    onChange={(e) => setExpectedSha256(e.target.value)}
                    placeholder="64-character hex digest to verify after finish"
                    className="mt-1 w-full rounded-xl border border-slate-300 bg-white px-3 py-2 font-mono text-xs text-slate-900 focus:border-blue-500 focus:outline-none"
                  />
                </div>
              </div>
            )}
          </div>

          {needsPhoneOver1GbConsent && (
            <label className="flex items-start gap-2.5 rounded-xl border border-amber-300 bg-amber-50 p-3 text-xs text-amber-900">
              <input
                type="checkbox"
                checked={confirmOver1GbPhone}
                onChange={(e) => setConfirmOver1GbPhone(e.target.checked)}
                className="mt-0.5 h-4 w-4 rounded border-amber-400"
              />
              <span>
                This file is 1 GB or larger and your phone connection is active. Allow using mobile
                data for part of this download (subject to your daily phone limit).
              </span>
            </label>
          )}

          <div className="flex items-center justify-end gap-2.5 border-t border-slate-100 pt-3">
            <button
              type="button"
              onClick={onClose}
              className="rounded-xl border border-slate-200 px-4 py-2 text-sm font-medium text-slate-700 hover:bg-slate-50"
            >
              Cancel
            </button>
            <button
              type="submit"
              disabled={
                submitting ||
                probing ||
                !probe ||
                (needsPhoneOver1GbConsent && !confirmOver1GbPhone)
              }
              className="rounded-xl bg-blue-600 px-5 py-2 text-sm font-semibold text-white hover:bg-blue-700 disabled:opacity-50"
            >
              {submitting ? "Starting..." : "Start download"}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
