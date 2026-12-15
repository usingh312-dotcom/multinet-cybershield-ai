import { useCallback, useEffect, useState } from "react";
import {
  getLocalProxyStatus,
  getReliabilitySettings,
  getWindowsAutostart,
  listNetworkInterfaces,
  resetPhoneDataUsage,
  setInterfaceMeteredOverride,
  setReliabilitySettings,
  setWindowsAutostart,
  type BackendInterface,
  type LocalProxyTelemetry,
  type ReliabilitySettings,
} from "../api";
import { AddSecondConnectionModal } from "../components/AddSecondConnectionModal";
import {
  getConnectionFriendlyName,
  isMeteredConnection,
  isPhysicalAdapterCandidate,
} from "../lib/connectionLabels";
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
  const [reliability, setReliability] = useState<ReliabilitySettings>({
    safeSitesWifiOnly: true,
    customBypassDomains: [],
    defaultBypassDomains: [],
    affinityMode: "smart",
    affinitySmartMaxFlows: 2,
    affinityWindowSecs: 300,
    phoneDailyLimitMib: 0,
    phoneMonthlyLimitMib: 0,
  });
  const [telemetry, setTelemetry] = useState<LocalProxyTelemetry | null>(null);
  const [interfaces, setInterfaces] = useState<BackendInterface[]>([]);
  const [showAddConnectionModal, setShowAddConnectionModal] = useState(false);
  const [meteredBusyId, setMeteredBusyId] = useState<string | null>(null);
  const [dailyLimitInput, setDailyLimitInput] = useState("0");
  const [monthlyLimitInput, setMonthlyLimitInput] = useState("0");
  const [reliabilityBusy, setReliabilityBusy] = useState(false);

  const loadAutostart = useCallback(async () => {
    if (!nativeRuntime) return;
    const [autoRes, relRes, proxyRes, ifRes] = await Promise.allSettled([
      getWindowsAutostart(),
      getReliabilitySettings(),
      getLocalProxyStatus(),
      listNetworkInterfaces(),
    ]);
    if (autoRes.status === "fulfilled") {
      setAutostart(autoRes.value);
    }
    if (relRes.status === "fulfilled" && relRes.value) {
      setReliability(relRes.value);
      setDailyLimitInput(String(relRes.value.phoneDailyLimitMib ?? 0));
      setMonthlyLimitInput(String(relRes.value.phoneMonthlyLimitMib ?? 0));
    }
    if (proxyRes.status === "fulfilled" && proxyRes.value) {
      setTelemetry(proxyRes.value);
    }
    if (ifRes.status === "fulfilled" && Array.isArray(ifRes.value)) {
      setInterfaces(ifRes.value);
    }
  }, [nativeRuntime]);

  const handleToggleLimitedData = async (iface: BackendInterface) => {
    if (!nativeRuntime || meteredBusyId) return;
    setMeteredBusyId(iface.id);
    setSettingsError(null);
    try {
      const next = !isMeteredConnection(iface);
      const updated = await setInterfaceMeteredOverride(iface.id, next);
      if (Array.isArray(updated)) {
        setInterfaces(updated);
      }
    } catch (err) {
      setSettingsError(
        err instanceof Error ? err.message : "Could not update limited-data setting."
      );
    } finally {
      setMeteredBusyId(null);
    }
  };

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

  const saveReliability = async (next: ReliabilitySettings) => {
    if (!nativeRuntime || reliabilityBusy) return;
    setReliabilityBusy(true);
    setSettingsError(null);
    try {
      const saved = await setReliabilitySettings({
        safeSitesWifiOnly: next.safeSitesWifiOnly,
        customBypassDomains: next.customBypassDomains,
        affinityMode: next.affinityMode,
        affinitySmartMaxFlows: next.affinitySmartMaxFlows,
        affinityWindowSecs: next.affinityWindowSecs,
        phoneDailyLimitMib: next.phoneDailyLimitMib,
        phoneMonthlyLimitMib: next.phoneMonthlyLimitMib,
      });
      setReliability(saved);
      setDailyLimitInput(String(saved.phoneDailyLimitMib));
      setMonthlyLimitInput(String(saved.phoneMonthlyLimitMib));
      const refreshed = await getLocalProxyStatus().catch(() => null);
      if (refreshed) setTelemetry(refreshed);
    } catch (err) {
      setSettingsError(
        err instanceof Error ? err.message : "Could not save safety setting."
      );
    } finally {
      setReliabilityBusy(false);
    }
  };

  const handleSavePhoneLimits = async () => {
    const daily = Math.max(0, Math.floor(Number(dailyLimitInput) || 0));
    const monthly = Math.max(0, Math.floor(Number(monthlyLimitInput) || 0));
    await saveReliability({
      ...reliability,
      phoneDailyLimitMib: daily,
      phoneMonthlyLimitMib: monthly,
    });
  };

  const handleResetPhoneUsage = async () => {
    if (!nativeRuntime || reliabilityBusy) return;
    setReliabilityBusy(true);
    try {
      await resetPhoneDataUsage(true, true);
      const refreshed = await getLocalProxyStatus().catch(() => null);
      if (refreshed) setTelemetry(refreshed);
    } finally {
      setReliabilityBusy(false);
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

        <div className="flex flex-wrap items-center justify-between gap-4 rounded-2xl border border-slate-200 bg-white p-6 shadow-sm">
          <div className="max-w-xl">
            <h2 className="text-lg font-bold text-slate-900">Safe sites use Wi-Fi only</h2>
            <p className="mt-1 text-base text-slate-600">
              Banking, login/OTP pages, and game launchers stay on Wi-Fi and never use phone data.
            </p>
          </div>
          <button
            type="button"
            role="switch"
            aria-checked={reliability.safeSitesWifiOnly}
            aria-label="Safe sites use Wi-Fi only"
            disabled={!nativeRuntime || reliabilityBusy}
            onClick={() =>
              void saveReliability({
                ...reliability,
                safeSitesWifiOnly: !reliability.safeSitesWifiOnly,
              })
            }
            className={cn(
              "relative h-7 w-12 shrink-0 rounded-full border transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-55",
              reliability.safeSitesWifiOnly
                ? "border-blue-600 bg-blue-600"
                : "border-slate-300 bg-slate-200"
            )}
          >
            <span
              className={cn(
                "absolute top-0.5 h-5 w-5 rounded-full bg-white shadow transition-all",
                reliability.safeSitesWifiOnly ? "left-6" : "left-0.5"
              )}
            />
          </button>
        </div>

        <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm space-y-3">
          <div className="flex flex-wrap items-center justify-between gap-4">
            <div className="max-w-xl">
              <h2 className="text-lg font-bold text-slate-900">Site stability mode</h2>
              <p className="mt-1 text-base text-slate-600">
                Smart keeps browsing logins steady while letting multi-part downloads use both networks.
              </p>
            </div>
            <div
              role="radiogroup"
              aria-label="Site stability mode"
              className="inline-flex rounded-2xl border border-slate-200 bg-slate-100 p-1"
            >
              {(
                [
                  { id: "off" as const, label: "Off" },
                  { id: "smart" as const, label: "Smart" },
                  { id: "strict" as const, label: "Strict" },
                ] as const
              ).map((option) => {
                const selected = (reliability.affinityMode ?? "smart") === option.id;
                return (
                  <button
                    key={option.id}
                    type="button"
                    role="radio"
                    aria-checked={selected}
                    disabled={!nativeRuntime || reliabilityBusy}
                    onClick={() =>
                      void saveReliability({
                        ...reliability,
                        affinityMode: option.id,
                      })
                    }
                    className={cn(
                      "rounded-xl px-4 py-1.5 text-sm font-semibold transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:opacity-55",
                      selected ? "bg-white text-blue-700 shadow-sm" : "text-slate-600 hover:text-slate-900"
                    )}
                  >
                    {option.label}
                  </button>
                );
              })}
            </div>
          </div>
        </div>

        <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div>
              <h2 className="text-lg font-bold text-slate-900">Connections &amp; limited data</h2>
              <p className="mt-1 text-base text-slate-600">
                Choose which connections count against your data limit and safe-site rules.
              </p>
            </div>
            <button
              type="button"
              onClick={() => setShowAddConnectionModal(true)}
              className="rounded-xl border border-blue-200 bg-blue-50 px-3.5 py-2 text-xs font-semibold text-blue-700 hover:bg-blue-100"
            >
              Add a second connection
            </button>
          </div>

          {interfaces.filter(isPhysicalAdapterCandidate).length > 0 && (
            <ul className="space-y-3">
              {interfaces.filter(isPhysicalAdapterCandidate).map((iface) => {
                const limited = isMeteredConnection(iface);
                const label = getConnectionFriendlyName(iface);
                return (
                  <li
                    key={iface.id}
                    className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-slate-200 bg-slate-50/70 px-4 py-3"
                  >
                    <div className="space-y-0.5">
                      <div className="flex flex-wrap items-center gap-2 text-sm font-semibold text-slate-900">
                        <span>{label}</span>
                        <span className="text-xs font-normal text-slate-500">({iface.name})</span>
                        {typeof iface.osMetered === "boolean" && (
                          <span className="rounded-full bg-slate-200 px-2 py-0.5 text-[11px] font-medium text-slate-700">
                            {iface.osMetered ? "Windows: Metered" : "Windows: Unlimited"}
                          </span>
                        )}
                        {iface.meteredSource === "user_override" && (
                          <span className="rounded-full bg-blue-100 px-2 py-0.5 text-[11px] font-medium text-blue-800">
                            Custom
                          </span>
                        )}
                      </div>
                      <p className="text-xs text-slate-500">
                        Count this connection as limited data
                      </p>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={limited}
                      aria-label={`Count this connection as limited data for ${label}`}
                      disabled={!nativeRuntime || meteredBusyId === iface.id}
                      onClick={() => void handleToggleLimitedData(iface)}
                      className={cn(
                        "relative h-7 w-12 shrink-0 rounded-full border transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-not-allowed disabled:opacity-55",
                        limited ? "border-blue-600 bg-blue-600" : "border-slate-300 bg-slate-200",
                      )}
                    >
                      <span
                        className={cn(
                          "absolute top-0.5 h-5 w-5 rounded-full bg-white shadow transition-all",
                          limited ? "left-6" : "left-0.5",
                        )}
                      />
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </div>

        <div className="rounded-2xl border border-slate-200 bg-white p-6 shadow-sm space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div>
              <h2 className="text-lg font-bold text-slate-900">Phone data limit</h2>
              <p className="mt-1 text-base text-slate-600">
                Warns at 80% and stops using phone data automatically at 100% (0 = no limit).
              </p>
            </div>
            {telemetry?.phoneBlocked100 ? (
              <span className="rounded-full bg-amber-100 px-3 py-1 text-xs font-semibold text-amber-900">
                100% reached · Wi-Fi only
              </span>
            ) : telemetry?.phoneWarn80 ? (
              <span className="rounded-full bg-amber-100 px-3 py-1 text-xs font-semibold text-amber-900">
                {Math.round(telemetry.phoneUsagePct ?? 80)}% used
              </span>
            ) : null}
          </div>

          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div>
              <label htmlFor="phone-daily-limit" className="block text-sm font-semibold text-slate-700">
                Daily limit (MB)
              </label>
              <input
                id="phone-daily-limit"
                type="number"
                min={0}
                value={dailyLimitInput}
                onChange={(e) => setDailyLimitInput(e.target.value)}
                className="mt-1.5 h-10 w-full rounded-xl border border-slate-300 bg-white px-3 text-base text-slate-900 focus:border-blue-500 focus:outline-none"
              />
            </div>
            <div>
              <label htmlFor="phone-monthly-limit" className="block text-sm font-semibold text-slate-700">
                Monthly limit (MB)
              </label>
              <input
                id="phone-monthly-limit"
                type="number"
                min={0}
                value={monthlyLimitInput}
                onChange={(e) => setMonthlyLimitInput(e.target.value)}
                className="mt-1.5 h-10 w-full rounded-xl border border-slate-300 bg-white px-3 text-base text-slate-900 focus:border-blue-500 focus:outline-none"
              />
            </div>
          </div>

          <div className="flex flex-wrap items-center justify-between gap-3 pt-1 text-sm text-slate-600">
            <span>
              Used today: {((telemetry?.phoneDailyUsedBytes ?? 0) / 1_048_576).toFixed(1)} MB · This month:{" "}
              {((telemetry?.phoneMonthlyUsedBytes ?? 0) / 1_048_576).toFixed(1)} MB
            </span>
            <div className="flex gap-2">
              <button
                type="button"
                disabled={!nativeRuntime || reliabilityBusy}
                onClick={() => void handleResetPhoneUsage()}
                className="rounded-xl border border-slate-300 bg-white px-3.5 py-2 text-xs font-semibold text-slate-700 hover:bg-slate-50 disabled:opacity-55"
              >
                Reset usage
              </button>
              <button
                type="button"
                disabled={!nativeRuntime || reliabilityBusy}
                onClick={() => void handleSavePhoneLimits()}
                className="rounded-xl bg-blue-600 px-4 py-2 text-xs font-semibold text-white hover:bg-blue-700 disabled:opacity-55"
              >
                Save limits
              </button>
            </div>
          </div>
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
