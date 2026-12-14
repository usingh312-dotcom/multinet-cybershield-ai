import { useEffect, useState } from "react";
import type { DownloadSettings, LinkPolicy } from "../api";
import { useDownloadsStore } from "../store/downloadsStore";

export function DownloadSettingsPanel({
  settings,
  onClose,
}: {
  settings: DownloadSettings | null;
  onClose?: () => void;
}) {
  const { saveSettings } = useDownloadsStore();

  const [defaultDir, setDefaultDir] = useState(settings?.defaultDir ?? "");
  const [connsPerLink, setConnsPerLink] = useState(settings?.defaultConnectionsPerLink ?? 4);
  const [maxConcurrentDownloads, setMaxConcurrentDownloads] = useState(
    settings?.maxConcurrentDownloads ?? 2,
  );
  const [segmentSizeMib, setSegmentSizeMib] = useState(
    Math.round((settings?.segmentSizeBytes ?? 4 * 1024 * 1024) / (1024 * 1024)),
  );
  const [defaultPolicy, setDefaultPolicy] = useState<LinkPolicy>(
    settings?.defaultLinkPolicy ?? "balanced",
  );
  const [speedLimitMbps, setSpeedLimitMbps] = useState<number>(
    settings?.speedLimitBps ? Math.round((settings.speedLimitBps * 8) / 1_000_000) : 0,
  );
  const [phoneConfirm, setPhoneConfirm] = useState(settings?.phoneOver1gbConfirm ?? true);
  const [saving, setSaving] = useState(false);
  const [savedNotice, setSavedNotice] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (settings) {
      setDefaultDir(settings.defaultDir);
      setConnsPerLink(settings.defaultConnectionsPerLink);
      setMaxConcurrentDownloads(settings.maxConcurrentDownloads);
      setSegmentSizeMib(Math.round(settings.segmentSizeBytes / (1024 * 1024)));
      setDefaultPolicy(settings.defaultLinkPolicy);
      setSpeedLimitMbps(
        settings.speedLimitBps > 0
          ? Math.round((settings.speedLimitBps * 8) / 1_000_000)
          : 0,
      );
      setPhoneConfirm(settings.phoneOver1gbConfirm);
    }
  }, [settings]);

  const handleSave = async (e: React.FormEvent) => {
    e.preventDefault();
    setSaving(true);
    setError(null);
    setSavedNotice(null);
    try {
      await saveSettings({
        defaultDir: defaultDir.trim() || undefined,
        defaultConnectionsPerLink: connsPerLink,
        maxConcurrentDownloads,
        segmentSizeBytes: segmentSizeMib * 1024 * 1024,
        defaultLinkPolicy: defaultPolicy,
        speedLimitBps: speedLimitMbps > 0 ? Math.round((speedLimitMbps * 1_000_000) / 8) : 0,
        phoneOver1gbConfirm: phoneConfirm,
      });
      setSavedNotice("Download settings saved.");
    } catch (err) {
      setError(err instanceof Error ? err.message : "Could not save download settings.");
    } finally {
      setSaving(false);
    }
  };

  return (
    <form
      onSubmit={handleSave}
      className="rounded-2xl border border-slate-200 bg-white p-5 shadow-sm"
    >
      <div className="flex items-center justify-between border-b border-slate-100 pb-3">
        <div>
          <h2 className="text-base font-semibold text-slate-900">Download preferences</h2>
          <p className="text-xs text-slate-500">
            Applied to new downloads; active transfers update speed limit immediately.
          </p>
        </div>
        {onClose && (
          <button
            type="button"
            onClick={onClose}
            className="text-xs font-medium text-slate-500 hover:text-slate-800"
          >
            Hide
          </button>
        )}
      </div>

      <div className="mt-4 grid grid-cols-1 gap-4 md:grid-cols-2">
        <div>
          <label htmlFor="dl-set-dir" className="block text-xs font-medium text-slate-700">
            Default download folder
          </label>
          <input
            id="dl-set-dir"
            type="text"
            value={defaultDir}
            onChange={(e) => setDefaultDir(e.target.value)}
            className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900"
          />
        </div>

        <div>
          <label htmlFor="dl-set-policy" className="block text-xs font-medium text-slate-700">
            Default connection policy
          </label>
          <select
            id="dl-set-policy"
            value={defaultPolicy}
            onChange={(e) => setDefaultPolicy(e.target.value as LinkPolicy)}
            className="mt-1 w-full rounded-xl border border-slate-300 bg-white px-3 py-2 text-sm text-slate-900"
          >
            <option value="balanced">Balanced (Wi-Fi + Phone)</option>
            <option value="max_speed">Max speed</option>
            <option value="save_phone_data">Save phone data (Wi-Fi only)</option>
          </select>
        </div>

        <div>
          <label htmlFor="dl-set-conns" className="block text-xs font-medium text-slate-700">
            Connections per link (1–8)
          </label>
          <input
            id="dl-set-conns"
            type="number"
            min={1}
            max={8}
            value={connsPerLink}
            onChange={(e) => setConnsPerLink(Number(e.target.value))}
            className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900"
          />
        </div>

        <div>
          <label htmlFor="dl-set-queue" className="block text-xs font-medium text-slate-700">
            Simultaneous downloads (1–5)
          </label>
          <input
            id="dl-set-queue"
            type="number"
            min={1}
            max={5}
            value={maxConcurrentDownloads}
            onChange={(e) => setMaxConcurrentDownloads(Number(e.target.value))}
            className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900"
          />
        </div>

        <div>
          <label htmlFor="dl-set-seg" className="block text-xs font-medium text-slate-700">
            Part size (1–16 MB)
          </label>
          <input
            id="dl-set-seg"
            type="number"
            min={1}
            max={16}
            value={segmentSizeMib}
            onChange={(e) => setSegmentSizeMib(Number(e.target.value))}
            className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900"
          />
        </div>

        <div>
          <label htmlFor="dl-set-limit" className="block text-xs font-medium text-slate-700">
            Global speed limit (Mbps, 0 = unlimited)
          </label>
          <input
            id="dl-set-limit"
            type="number"
            min={0}
            value={speedLimitMbps}
            onChange={(e) => setSpeedLimitMbps(Number(e.target.value))}
            className="mt-1 w-full rounded-xl border border-slate-300 px-3 py-2 text-sm text-slate-900"
          />
        </div>
      </div>

      <label className="mt-4 flex items-center gap-2.5 text-sm text-slate-700">
        <input
          type="checkbox"
          checked={phoneConfirm}
          onChange={(e) => setPhoneConfirm(e.target.checked)}
          className="h-4 w-4 rounded border-slate-300"
        />
        Ask before using mobile data on downloads 1 GB or larger
      </label>

      {error && (
        <p className="mt-3 rounded-lg bg-rose-50 px-3 py-2 text-xs font-medium text-rose-700">
          {error}
        </p>
      )}
      {savedNotice && (
        <p className="mt-3 rounded-lg bg-emerald-50 px-3 py-2 text-xs font-medium text-emerald-800">
          {savedNotice}
        </p>
      )}

      <div className="mt-4 flex justify-end">
        <button
          type="submit"
          disabled={saving}
          className="rounded-xl bg-slate-900 px-4 py-2 text-sm font-semibold text-white hover:bg-slate-800 disabled:opacity-50"
        >
          {saving ? "Saving..." : "Save preferences"}
        </button>
      </div>
    </form>
  );
}
