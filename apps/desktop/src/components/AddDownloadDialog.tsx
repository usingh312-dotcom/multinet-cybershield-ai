import { useEffect, useState } from "react";
import {
  probeDownloadUrl,
  type DownloadProbeResult,
  type DownloadSettings,
  type LinkPolicy,
} from "../api";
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
  const [probeError, setProbeError] = useState<string | null>(null);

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
  const [submitError, setSubmitError] = useState<string | null>(null);

  useEffect(() => {
    if (open) {
      setUrl(prefillUrl || "");
      setDestDir(settings?.defaultDir ?? "");
      setLinkPolicy(settings?.defaultLinkPolicy ?? "balanced");
      setConnectionsPerLink(settings?.defaultConnectionsPerLink ?? 4);
      setProbe(null);
      setProbeError(null);
      setSubmitError(null);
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

  const handleProbe = async () => {
    const trimmed = url.trim();
    if (!trimmed) {
      setProbeError("Paste an HTTPS or HTTP download link first.");
      return;
    }
    setProbing(true);
    setProbeError(null);
    setSubmitError(null);
    try {
      const res = await probeDownloadUrl(trimmed);
      setProbe(res);
      setFileName(res.fileName);
    } catch (e) {
      setProbe(null);
      setProbeError(e instanceof Error ? e.message : "Could not check this download link.");
    } finally {
      setProbing(false);
    }
  };

  const handleStart = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!url.trim()) {
      setSubmitError("Paste a valid download URL first.");
      return;
    }
    if (needsPhoneOver1GbConsent && !confirmOver1GbPhone) {
      setSubmitError("Confirm mobile data use for files 1 GB or larger, or pick Save phone data.");
      return;
    }

    setSubmitting(true);
    setSubmitError(null);
    try {
      await addNewDownload({
        url: url.trim(),
        destDir: destDir.trim() || undefined,
        fileName: fileName.trim() || undefined,
        expectedSha256: expectedSha256.trim() || undefined,
        linkPolicy,
        connectionsPerLink,
        allowPhoneOver1gb: confirmOver1GbPhone,
        startImmediately: true,
      });
      onClose();
    } catch (err) {
      setSubmitError(err instanceof Error ? err.message : "Could not start download.");
    } finally {
      setSubmitting(false);
    }
  };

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
                  setProbeError(null);
                }}
                placeholder="https://releases.ubuntu.com/..."
                className="flex-1 rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900 focus:border-blue-500 focus:outline-none"
                required
              />
              <button
                type="button"
                onClick={handleProbe}
                disabled={probing}
                className="rounded-xl border border-slate-300 bg-slate-50 px-3.5 py-2 text-sm font-semibold text-slate-700 hover:bg-slate-100 disabled:opacity-60"
              >
                {probing ? "Checking..." : "Check link"}
              </button>
            </div>
            {probeError && (
              <p className="mt-1.5 rounded-lg bg-rose-50 px-3 py-2 text-xs font-medium text-rose-700">
                {probeError}
              </p>
            )}
          </div>

          {probe && (
            <div className="rounded-xl border border-slate-200 bg-slate-50 p-3.5 text-xs">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="font-semibold text-slate-900">{probe.fileName}</span>
                <span className="font-semibold text-slate-700 tabular-nums">
                  {formatBytes(probe.contentLength)}
                </span>
              </div>
              <div className="mt-2 flex flex-wrap items-center gap-2">
                <span
                  className={
                    probe.rangeSupported
                      ? "rounded-full bg-emerald-100 px-2.5 py-0.5 font-semibold text-emerald-800"
                      : "rounded-full bg-amber-100 px-2.5 py-0.5 font-semibold text-amber-800"
                  }
                >
                  {probe.rangeSupported
                    ? `Multi-link ready (${probe.estimatedSegments} parts)`
                    : "Single connection only (server limit)"}
                </span>
                {probe.contentType && (
                  <span className="text-slate-500">{probe.contentType}</span>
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

          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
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
              className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 font-mono text-xs text-slate-900 focus:border-blue-500 focus:outline-none"
            />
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

          {submitError && (
            <p className="rounded-xl bg-rose-50 px-3 py-2 text-xs font-medium text-rose-700">
              {submitError}
            </p>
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
              disabled={submitting || (needsPhoneOver1GbConsent && !confirmOver1GbPhone)}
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
