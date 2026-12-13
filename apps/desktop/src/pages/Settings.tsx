import { useCallback, useEffect, useState } from "react";
import { getWindowsAutostart, setWindowsAutostart } from "../api";
import { cn } from "../lib/cn";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import { useNativeRuntime, useSystemStore } from "../store/systemStore";

const APP_VERSION = "0.1.0";

export default function SettingsPage() {
  const { foundation } = useSystemStore();
  const { isTauri: nativeRuntime } = useNativeRuntime();
  const showAdvancedTools = useDiagnosticsStore((s) => s.showAdvancedTools);
  const language = useDiagnosticsStore((s) => s.language);
  const updateUserPreferences = useDiagnosticsStore((s) => s.updateUserPreferences);

  const [autostart, setAutostart] = useState(false);
  const [autostartBusy, setAutostartBusy] = useState(false);
  const [settingsError, setSettingsError] = useState<string | null>(null);

  const loadAutostart = useCallback(async () => {
    if (!nativeRuntime) return;
    try {
      const enabled = await getWindowsAutostart();
      setAutostart(enabled);
    } catch {
      // Leave default false when registry query is unavailable.
    }
  }, [nativeRuntime]);

  useEffect(() => {
    void loadAutostart();
  }, [loadAutostart]);

  const handleToggleAutostart = async () => {
    if (!nativeRuntime || autostartBusy) return;
    setAutostartBusy(true);
    setSettingsError(null);
    try {
      const next = await setWindowsAutostart(!autostart);
      setAutostart(next);
    } catch (err) {
      setSettingsError(
        err instanceof Error ? err.message : "Could not update Windows startup setting."
      );
    } finally {
      setAutostartBusy(false);
    }
  };

  const handleToggleAdvancedTools = async () => {
    setSettingsError(null);
    const saved = await updateUserPreferences({ showAdvancedTools: !showAdvancedTools });
    if (!saved) {
      setSettingsError("Could not save preference.");
    }
  };

  const handleLanguageChange = async (nextLang: string) => {
    setSettingsError(null);
    const saved = await updateUserPreferences({ language: nextLang });
    if (!saved) {
      setSettingsError("Could not save language preference.");
    }
  };

  const version = foundation?.version ?? APP_VERSION;

  return (
    <div className="mx-auto max-w-4xl space-y-6 p-6 md:p-8 text-base text-slate-800">
      <section className="rounded-3xl border border-slate-200 bg-white p-6 md:p-7 shadow-sm">
        <h1 className="text-2xl font-bold tracking-tight text-slate-900">Settings</h1>
        <p className="mt-1 text-base text-slate-600">
          Manage startup, language, and advanced navigation options.
        </p>
      </section>

      {settingsError && (
        <div className="rounded-2xl border border-red-200 bg-red-50 px-5 py-3.5 text-sm text-red-700">
          {settingsError}
        </div>
      )}

      <section className="space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-4 rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
          <div className="max-w-xl">
            <h2 className="text-lg font-bold text-slate-900">Start with Windows</h2>
            <p className="mt-1 text-base text-slate-600">
              Open MultiNet CyberShield AI automatically when you sign in to Windows.
            </p>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={autostart}
            aria-label="Start with Windows"
            disabled={!nativeRuntime || autostartBusy}
            onClick={() => void handleToggleAutostart()}
            className={cn(
              "relative h-7 w-12 shrink-0 rounded-full border transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-55",
              autostart ? "border-blue-600 bg-blue-600" : "border-slate-300 bg-slate-200"
            )}
          >
            <span
              className={cn(
                "absolute top-0.5 h-5 w-5 rounded-full bg-white shadow transition-all",
                autostart ? "left-6" : "left-0.5"
              )}
            />
          </button>
        </div>

        <div className="flex flex-wrap items-center justify-between gap-4 rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
          <div className="max-w-xl">
            <h2 className="text-lg font-bold text-slate-900">Show advanced tools</h2>
            <p className="mt-1 text-base text-slate-600">
              Show the Advanced section in the sidebar for detailed controls, graphs, and legacy screens.
            </p>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={showAdvancedTools}
            aria-label="Show advanced tools"
            onClick={() => void handleToggleAdvancedTools()}
            className={cn(
              "relative h-7 w-12 shrink-0 rounded-full border transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500",
              showAdvancedTools ? "border-blue-600 bg-blue-600" : "border-slate-300 bg-slate-200"
            )}
          >
            <span
              className={cn(
                "absolute top-0.5 h-5 w-5 rounded-full bg-white shadow transition-all",
                showAdvancedTools ? "left-6" : "left-0.5"
              )}
            />
          </button>
        </div>

        <div className="grid grid-cols-1 gap-5 md:grid-cols-2">
          <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
            <label htmlFor="settings-language" className="block text-lg font-bold text-slate-900">
              Language
            </label>
            <select
              id="settings-language"
              value={language}
              onChange={(e) => void handleLanguageChange(e.target.value)}
              className="mt-3 h-11 w-full rounded-xl border border-slate-300 bg-white px-3 text-base text-slate-900 focus:border-blue-500 focus:outline-none focus:ring-2 focus:ring-blue-500/30"
            >
              <option value="en">English (EN)</option>
              <option value="hi">Hindi (HI)</option>
            </select>
            <p className="mt-2 text-sm text-slate-500">
              English is active now; full Hindi translation is a placeholder for an upcoming update.
            </p>
          </div>

          <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
            <h2 className="text-lg font-bold text-slate-900">About</h2>
            <div className="mt-3 space-y-2 text-base text-slate-700">
              <div className="flex items-center justify-between gap-2">
                <span className="text-slate-500">App</span>
                <span className="font-semibold text-slate-900">MultiNet CyberShield AI</span>
              </div>
              <div className="flex items-center justify-between gap-2">
                <span className="text-slate-500">Version</span>
                <span className="font-mono font-semibold text-slate-900">v{version}</span>
              </div>
            </div>
          </div>
        </div>
      </section>
    </div>
  );
}
