import { useCallback, useEffect, useState } from "react";
import {
  checkConnectionIndependence,
  getWindowsWifiPolicyStatus,
  listNetworkInterfaces,
  runModeAComparisonTest,
  type BackendInterface,
  type ConnectionIndependenceResult,
  type ModeAComparisonReport,
  type WindowsWifiPolicyStatus,
} from "../api";
import { cn } from "../lib/cn";
import {
  analyzeTwoWifiPair,
  classifyAdapterKind,
  evaluateHotspotWizardCapability,
  evaluateTwoWifiCapability,
  getConnectionFriendlyName,
  hasUsableIpv4,
  pickTwoBoostLinks,
} from "../lib/connectionLabels";

type AddSecondConnectionModalProps = {
  open: boolean;
  onClose: () => void;
  nativeRuntime: boolean;
  interfaces: BackendInterface[];
  onInterfacesUpdated?: (next: BackendInterface[]) => void;
};

export function AddSecondConnectionModal({
  open,
  onClose,
  nativeRuntime,
  interfaces,
  onInterfacesUpdated,
}: AddSecondConnectionModalProps) {
  const [liveInterfaces, setLiveInterfaces] = useState<BackendInterface[]>(interfaces);
  const [selectedSetup, setSelectedSetup] = useState<"usb" | "hotspot" | "other" | "two_wifi">("usb");
  const [wifiPolicy, setWifiPolicy] = useState<WindowsWifiPolicyStatus | null>(null);
  const [twoWifiSpeedBusy, setTwoWifiSpeedBusy] = useState(false);
  const [twoWifiSpeedResult, setTwoWifiSpeedResult] = useState<string | null>(null);
  const [twoWifiSpeedError, setTwoWifiSpeedError] = useState<string | null>(null);
  const [independence, setIndependence] = useState<ConnectionIndependenceResult | null>(null);
  const [checkingIndependence, setCheckingIndependence] = useState(false);
  const [guideOpen, setGuideOpen] = useState(false);

  useEffect(() => {
    setLiveInterfaces(interfaces);
  }, [interfaces]);

  const pollAdapters = useCallback(async () => {
    if (!nativeRuntime || !open) return;
    try {
      const next = await listNetworkInterfaces();
      if (Array.isArray(next)) {
        setLiveInterfaces(next);
        onInterfacesUpdated?.(next);
      }
    } catch {
      // Keep existing snapshot silently when offline/unready.
    }
  }, [nativeRuntime, open, onInterfacesUpdated]);

  useEffect(() => {
    if (!open || !nativeRuntime) return;
    void pollAdapters();
    const id = window.setInterval(() => {
      void pollAdapters();
    }, 2000);
    return () => window.clearInterval(id);
  }, [open, nativeRuntime, pollAdapters]);

  const { usable, primary, secondary } = pickTwoBoostLinks(liveInterfaces);
  const usbConnected = usable.some((iface) => classifyAdapterKind(iface) === "usb_tether");
  const hasTwoReady = usable.length >= 2 && Boolean(primary && secondary);
  const hotspotCap = evaluateHotspotWizardCapability(liveInterfaces);
  const twoWifiCap = evaluateTwoWifiCapability(liveInterfaces);
  const twoWifiPair = analyzeTwoWifiPair(
    twoWifiCap.connectedWifiAdapters[0],
    twoWifiCap.connectedWifiAdapters[1],
  );

  const runIndependenceCheck = useCallback(async () => {
    if (!nativeRuntime || !hasTwoReady || !primary || !secondary) return;
    setCheckingIndependence(true);
    try {
      const res = await checkConnectionIndependence([primary.id, secondary.id]);
      setIndependence(res);
    } catch {
      setIndependence({
        status: "unavailable",
        differentProviders: null,
        message: null,
        checkedCount: 2,
      });
    } finally {
      setCheckingIndependence(false);
    }
  }, [nativeRuntime, hasTwoReady, primary, secondary]);

  useEffect(() => {
    if (open && hasTwoReady && !independence && !checkingIndependence) {
      void runIndependenceCheck();
    }
    if (!hasTwoReady) {
      setIndependence(null);
    }
  }, [open, hasTwoReady, independence, checkingIndependence, runIndependenceCheck]);

  useEffect(() => {
    if (!open || !nativeRuntime) return;
    getWindowsWifiPolicyStatus().then(setWifiPolicy).catch(() => {});
  }, [open, nativeRuntime]);

  if (!open) return null;

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Add a second connection"
      className="fixed inset-0 z-50 flex items-center justify-center bg-slate-900/50 p-4 backdrop-blur-sm"
    >
      <div className="max-h-[92vh] w-full max-w-3xl overflow-y-auto rounded-3xl border border-slate-200 bg-white p-6 shadow-2xl space-y-5 text-slate-900">
        <div className="flex items-start justify-between gap-4">
          <div>
            <h2 className="text-xl font-bold text-slate-900">Add a second connection</h2>
            <p className="mt-1 text-sm text-slate-600">
              Pair Wi-Fi with mobile data or another internet line so downloads can use both together.
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label="Close"
            className="rounded-xl border border-slate-200 bg-slate-50 px-3 py-1.5 text-sm font-semibold text-slate-600 hover:bg-slate-100"
          >
            Close
          </button>
        </div>

        {/* 4 Connection Setup Cards */}
        <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
          {/* Card A: Phone USB */}
          <div
            className={cn(
              "flex flex-col justify-between rounded-2xl border p-4 transition",
              selectedSetup === "usb"
                ? "border-blue-500 bg-blue-50/40 ring-1 ring-blue-500/30"
                : "border-slate-200 bg-white hover:border-slate-300",
            )}
          >
            <div className="space-y-2.5">
              <div className="flex items-center justify-between gap-2">
                <h3 className="text-base font-bold text-slate-900">Phone USB (recommended)</h3>
                <span
                  className={cn(
                    "shrink-0 rounded-full px-2.5 py-0.5 text-xs font-semibold",
                    usbConnected
                      ? "bg-emerald-100 text-emerald-800"
                      : "bg-slate-100 text-slate-600",
                  )}
                >
                  {usbConnected ? "Connected" : "Waiting for phone..."}
                </span>
              </div>
              <ol className="list-decimal space-y-1 pl-4 text-xs leading-relaxed text-slate-600">
                <li>Plug your phone into this PC using a USB data cable.</li>
                <li>Turn <strong>phone Wi-Fi OFF</strong> so your phone uses mobile data.</li>
                <li>Enable <strong>USB tethering</strong> (Android) or <strong>Personal Hotspot</strong> (iPhone).</li>
              </ol>
            </div>
            <button
              type="button"
              onClick={() => setSelectedSetup("usb")}
              className="mt-4 w-full rounded-xl border border-blue-200 bg-white px-3 py-2 text-xs font-semibold text-blue-700 hover:bg-blue-50"
            >
              {usbConnected ? "Phone USB connected" : "Check live status"}
            </button>
          </div>

          {/* Card B: Phone Wi-Fi hotspot */}
          <div
            aria-disabled={!hotspotCap.met}
            className={cn(
              "flex flex-col justify-between rounded-2xl border p-4 transition",
              !hotspotCap.met
                ? "border-slate-200 bg-slate-100 text-slate-500"
                : selectedSetup === "hotspot"
                  ? "border-blue-500 bg-blue-50/40 ring-1 ring-blue-500/30"
                  : "border-slate-200 bg-white hover:border-slate-300",
            )}
          >
            <div className="space-y-2.5">
              <div className="flex items-center justify-between gap-2">
                <h3 className="text-base font-bold">Phone Wi-Fi hotspot</h3>
                <span
                  className={cn(
                    "shrink-0 rounded-full px-2.5 py-0.5 text-xs font-semibold",
                    hotspotCap.met
                      ? "bg-emerald-100 text-emerald-800"
                      : "bg-slate-200 text-slate-600",
                  )}
                >
                  {hotspotCap.met ? "Supported" : "Unavailable"}
                </span>
              </div>
              <p className="text-xs leading-relaxed">
                {hotspotCap.requirementText}
              </p>
              <p className={cn("text-xs font-medium", hotspotCap.met ? "text-emerald-700" : "text-slate-600")}>
                {hotspotCap.reason}
              </p>
            </div>
            <button
              type="button"
              disabled={!hotspotCap.met}
              onClick={() => setSelectedSetup("hotspot")}
              className={cn(
                "mt-4 w-full rounded-xl px-3 py-2 text-xs font-semibold transition",
                hotspotCap.met
                  ? "border border-blue-200 bg-white text-blue-700 hover:bg-blue-50"
                  : "cursor-not-allowed border border-slate-300 bg-slate-200 text-slate-500",
              )}
            >
              {hotspotCap.met ? "Use Phone hotspot" : "Requirement not met"}
            </button>
          </div>

          {/* Card C: Another internet connection */}
          <div
            className={cn(
              "flex flex-col justify-between rounded-2xl border p-4 transition",
              selectedSetup === "other"
                ? "border-blue-500 bg-blue-50/40 ring-1 ring-blue-500/30"
                : "border-slate-200 bg-white hover:border-slate-300",
            )}
          >
            <div className="space-y-2.5">
              <h3 className="text-base font-bold text-slate-900">Another internet connection</h3>
              <ul className="list-disc space-y-1 pl-4 text-xs leading-relaxed text-slate-600">
                <li>Plug an Ethernet cable from a <strong>second router or fiber modem</strong>.</li>
                <li>Or plug in a cellular 5G/LTE dongle or a second USB-to-Ethernet adapter.</li>
                <li>Avoid connecting twice to the same router.</li>
              </ul>
            </div>
            <button
              type="button"
              onClick={() => setSelectedSetup("other")}
              className="mt-4 w-full rounded-xl border border-slate-200 bg-white px-3 py-2 text-xs font-semibold text-slate-700 hover:bg-slate-50"
            >
              Use second connection
            </button>
          </div>

          {/* Card D: Two Wi-Fi networks */}
          <div
            aria-disabled={!twoWifiCap.met}
            className={cn(
              "flex flex-col justify-between rounded-2xl border p-4 transition",
              !twoWifiCap.met
                ? "border-slate-200 bg-slate-100 text-slate-500"
                : selectedSetup === "two_wifi"
                  ? "border-blue-500 bg-blue-50/40 ring-1 ring-blue-500/30"
                  : "border-slate-200 bg-white hover:border-slate-300",
            )}
          >
            <div className="space-y-2.5">
              <div className="flex items-center justify-between gap-2">
                <h3 className="text-base font-bold">Two Wi-Fi networks</h3>
                <span
                  className={cn(
                    "shrink-0 rounded-full px-2.5 py-0.5 text-xs font-semibold",
                    twoWifiCap.met
                      ? "bg-emerald-100 text-emerald-800"
                      : "bg-slate-200 text-slate-600",
                  )}
                >
                  {twoWifiCap.met ? "Available" : "Unavailable"}
                </span>
              </div>
              <p className="text-xs leading-relaxed">
                {twoWifiCap.requirementText}
              </p>
              <p className={cn("text-xs font-medium", twoWifiCap.met ? "text-emerald-700" : "text-slate-600")}>
                {twoWifiCap.reason}
              </p>
              {twoWifiCap.connectedWifiAdapters.length > 0 && (
                <ul className="space-y-1 text-xs text-slate-700">
                  {twoWifiCap.connectedWifiAdapters.slice(0, 2).map((w) => {
                    const radio = [
                      w.wifiBand,
                      w.wifiChannel != null ? `ch ${w.wifiChannel}` : null,
                    ]
                      .filter(Boolean)
                      .join(" · ");
                    return (
                      <li key={w.id}>
                        {w.name}
                        {w.wifiSsid ? `: "${w.wifiSsid}"` : ""}
                        {radio ? ` (${radio})` : ""}
                      </li>
                    );
                  })}
                </ul>
              )}
            </div>
            <button
              type="button"
              disabled={!twoWifiCap.met}
              onClick={() => {
                setSelectedSetup("two_wifi");
                if (nativeRuntime) {
                  getWindowsWifiPolicyStatus().then(setWifiPolicy).catch(() => {});
                }
              }}
              className={cn(
                "mt-4 w-full rounded-xl px-3 py-2 text-xs font-semibold transition",
                twoWifiCap.met
                  ? "border border-blue-200 bg-white text-blue-700 hover:bg-blue-50"
                  : "cursor-not-allowed border border-slate-300 bg-slate-200 text-slate-500",
              )}
            >
              {twoWifiCap.met ? "Use two Wi-Fi adapters" : "Needs 2 Wi-Fi adapters"}
            </button>
          </div>
        </div>

        {(selectedSetup === "two_wifi" || twoWifiCap.connectedWifiAdapters.length >= 2) &&
          twoWifiCap.met && (
            <div className="rounded-2xl border border-slate-200 bg-slate-50 p-4 space-y-2 text-xs text-slate-700">
              <div className="text-sm font-semibold text-slate-900">Two Wi-Fi checks</div>
              {twoWifiPair.sameSsidWarning && (
                <div className="rounded-xl border border-amber-200 bg-amber-50 px-3 py-2 font-medium text-amber-900">
                  {twoWifiPair.sameSsidWarning}
                </div>
              )}
              {twoWifiPair.sameGatewayWarning && (
                <div className="rounded-xl border border-amber-200 bg-amber-50 px-3 py-2 font-medium text-amber-900">
                  {twoWifiPair.sameGatewayWarning}
                </div>
              )}
              {twoWifiPair.bandTip && (
                <p className="text-slate-600">{twoWifiPair.bandTip}</p>
              )}
              {wifiPolicy && (
                <p
                  className={cn(
                    wifiPolicy.minimizeConnectionsEnabled === true
                      ? "rounded-xl border border-amber-200 bg-amber-50 px-3 py-2 font-medium text-amber-900"
                      : "text-slate-600",
                  )}
                >
                  {wifiPolicy.hint}
                </p>
              )}
              {independence?.status === "shared" && (
                <div className="rounded-xl border border-amber-200 bg-amber-50 px-3 py-2 font-medium text-amber-900">
                  Both Wi-Fi connections appear to use the same public internet provider. Run a quick test below to see if there is any real gain.
                </div>
              )}
              <div className="flex flex-wrap items-center gap-3 pt-1">
                <button
                  type="button"
                  disabled={!nativeRuntime || twoWifiSpeedBusy || twoWifiCap.connectedWifiAdapters.length < 2}
                  onClick={async () => {
                    setTwoWifiSpeedBusy(true);
                    setTwoWifiSpeedError(null);
                    setTwoWifiSpeedResult(null);
                    try {
                      const report: ModeAComparisonReport = await runModeAComparisonTest({
                        repeats: 3,
                      });
                      const single = report.fasterSingleMbps ?? 0;
                      const combined = report.combinedMbps ?? 0;
                      if (
                        report.isSlowerThanBestSingle ||
                        combined <= single ||
                        (report.speedGainPct ?? 0) <= 0
                      ) {
                        setTwoWifiSpeedResult(
                          `No gain this time: best single Wi-Fi ${single.toFixed(1)} Mbps vs combined ${combined.toFixed(1)} Mbps.`,
                        );
                      } else {
                        setTwoWifiSpeedResult(
                          `Best single Wi-Fi ${single.toFixed(1)} Mbps vs combined ${combined.toFixed(1)} Mbps (+${(report.speedGainPct ?? 0).toFixed(0)}%).`,
                        );
                      }
                    } catch (err) {
                      setTwoWifiSpeedError(err instanceof Error ? err.message : String(err));
                    } finally {
                      setTwoWifiSpeedBusy(false);
                    }
                  }}
                  className="rounded-xl bg-slate-900 px-3 py-1.5 text-xs font-semibold text-white hover:bg-slate-800 disabled:opacity-50"
                >
                  {twoWifiSpeedBusy ? "Checking (3 short trials)…" : "Check combined speed"}
                </button>
                {twoWifiSpeedResult && (
                  <span className="font-semibold text-slate-900">{twoWifiSpeedResult}</span>
                )}
                {twoWifiSpeedError && (
                  <span className="text-rose-700">{twoWifiSpeedError}</span>
                )}
              </div>
            </div>
          )}

        {/* Connected summary & Independence Check */}
        <div className="rounded-2xl border border-slate-200 bg-slate-50 p-4 space-y-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="text-sm font-semibold text-slate-800">
              {hasTwoReady && primary && secondary
                ? `Detected: ${getConnectionFriendlyName(primary)} + ${getConnectionFriendlyName(secondary)}`
                : "Waiting for two active connections"}
            </div>
            {hasTwoReady && nativeRuntime && (
              <button
                type="button"
                disabled={checkingIndependence}
                onClick={() => void runIndependenceCheck()}
                className="rounded-xl border border-slate-300 bg-white px-3 py-1.5 text-xs font-semibold text-slate-700 hover:bg-slate-100 disabled:opacity-55"
              >
                {checkingIndependence ? "Checking providers…" : "Re-check providers"}
              </button>
            )}
          </div>

          {hasTwoReady && independence?.message && (
            <div
              className={cn(
                "rounded-xl border px-3.5 py-2.5 text-sm font-medium",
                independence.differentProviders
                  ? "border-emerald-200 bg-emerald-50 text-emerald-900"
                  : "border-amber-200 bg-amber-50 text-amber-900",
              )}
            >
              {independence.message}
            </div>
          )}

          {!hasTwoReady && (
            <div className="text-xs text-slate-500">
              Currently active:{" "}
              {usable.length === 0
                ? "None"
                : usable.map((u) => getConnectionFriendlyName(u)).join(", ")}
              .
              {liveInterfaces.some((i) => !i.isUp && hasUsableIpv4(i)) ? "" : ""}
            </div>
          )}
        </div>

        {/* Short built-in User Guide (Learn more) */}
        <div className="rounded-2xl border border-slate-200 bg-white px-4 py-3 text-sm">
          <button
            type="button"
            aria-expanded={guideOpen}
            onClick={() => setGuideOpen((v) => !v)}
            className="flex w-full items-center justify-between font-semibold text-blue-700 hover:underline"
          >
            <span>{guideOpen ? "Hide setup guide" : "Learn more: Three ways to connect two networks"}</span>
            <span className="text-xs">{guideOpen ? "−" : "+"}</span>
          </button>
          {guideOpen && (
            <div className="mt-3 space-y-2 border-t border-slate-100 pt-3 text-xs leading-relaxed text-slate-600">
              <p>
                <strong>1. Phone USB (recommended):</strong> Connects your phone directly by cable, keeps
                your PC Wi-Fi free for home fiber/broadband, and has lower interference. Turn phone
                Wi-Fi OFF before enabling USB tethering so it does not share the same router.
              </p>
              <p>
                <strong>2. Phone Wi-Fi hotspot:</strong> Windows can only connect a single Wi-Fi card to
                one Wi-Fi network at a time, so Wi-Fi + Hotspot requires either a second Wi-Fi adapter
                (USB Wi-Fi dongle) or keeping your laptop on a wired LAN cable for home internet.
              </p>
              <p>
                <strong>3. Another internet connection:</strong> Combining a wired second ISP, a second
                mobile router, or a built-in cellular SIM works automatically as long as both
                connections go to different internet providers.
              </p>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
