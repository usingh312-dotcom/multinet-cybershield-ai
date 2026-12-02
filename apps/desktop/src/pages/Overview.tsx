import { useEffect, useState } from "react";
import { PageContainer, PageHeader, SectionHeader } from "../components/ui/structure";
import { StatusCard, StatusIndicator, EmptyState } from "../components/ui/feedback";
import { Button } from "../components/ui/controls";
import { ActivityTimeline } from "../components/ui/widgets";
import { IconNetworkManager, IconActivity, IconAlert, IconShield, IconLock, IconBell } from "../components/ui/icons";
import { normalizeUiError } from "../lib/errorUtils";
import { useAppStore } from "../store/appStore";
import { useNativeRuntime, useSystemStore } from "../store/systemStore";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import { getBondingStatus, listWanPaths, type BackendBondingStatus, type BackendWanPath } from "../api";

type Status = "ok" | "idle" | "warn" | "danger";

export default function OverviewPage() {
  const setActive = useAppStore((s) => s.setActive);
  const { foundation, database, error, loading } = useSystemStore();
  const { interfaces, interfacesState, refreshInterfaces, speedHistory, refreshSpeedHistory } = useDiagnosticsStore();
  const { isTauri: nativeRuntime } = useNativeRuntime();
  const [bondingStatus, setBondingStatus] = useState<BackendBondingStatus | null>(null);
  const [wanPaths, setWanPaths] = useState<BackendWanPath[]>([]);

  useEffect(() => {
    void refreshInterfaces();
    void refreshSpeedHistory();
    if (nativeRuntime) {
      void getBondingStatus().then(setBondingStatus).catch(() => {});
      void listWanPaths().then(setWanPaths).catch(() => {});
      const interval = window.setInterval(() => {
        void getBondingStatus().then(setBondingStatus).catch(() => {});
        void listWanPaths().then(setWanPaths).catch(() => {});
      }, 2000);
      return () => window.clearInterval(interval);
    }
  }, [refreshInterfaces, refreshSpeedHistory, nativeRuntime]);

  const bridgeOk = Boolean(foundation) || Boolean(database);
  const readinessVariation: Status = !bridgeOk ? (loading ? "warn" : "idle") : database ? "ok" : "warn";
  const readinessLabel = readinessVariation === "ok" ? "Foundation ready" : bridgeOk ? "Partial backend" : loading ? "Connecting…" : "Backend unavailable";

  const physicalCount = interfaces.filter((i) => i.isPhysical).length;
  const upCount = interfaces.filter((i) => i.isUp).length;
  const defaultRoute = interfaces.find((i) => i.isDefaultRoute);

  const connectionValue = interfacesState === "ready"
    ? physicalCount >= 2 && upCount >= 2
      ? "2 Physical WANs Online"
      : defaultRoute
        ? "Connected"
        : upCount > 0
          ? "Link active"
          : "Not connected"
    : "Unavailable";

  const connectionSub = interfacesState === "ready"
    ? physicalCount >= 2 && upCount >= 2
      ? `${physicalCount} physical adapters online (${interfaces.filter((i) => i.isPhysical && i.isUp).map((i) => i.name).join(" + ")})`
      : defaultRoute
        ? `${defaultRoute.name} (${defaultRoute.gateways?.[0] ? `via ${defaultRoute.gateways[0]}` : "default route"})`
        : upCount > 0
          ? `${upCount} active adapter${upCount > 1 ? "s" : ""}`
          : "No active links"
    : "Discovery pending";

  const connectionVariation: Status = interfacesState === "ready" && (Boolean(defaultRoute) || upCount > 0) ? "ok" : "idle";

  const interfacesValue = interfacesState === "ready"
    ? `${interfaces.length} detected`
    : interfacesState === "loading"
      ? "Loading…"
      : "Unavailable";

  const interfacesSub = interfacesState === "ready"
    ? `${physicalCount} physical, ${interfaces.length - physicalCount} virtual`
    : "Discovery pending";

  const interfacesVariation: Status = interfacesState === "ready" && interfaces.length > 0 ? "ok" : "idle";

  const isBondingConnected = bondingStatus?.state === "CONNECTED";
  const participatingPaths = wanPaths.filter(
    (p) =>
      (p.bondingState === "ACTIVE" || p.state === "healthy" || p.state === "connected") &&
      p.authenticated &&
      p.txBytes > 0 &&
      p.lastHealthCheckMs > 0
  );
  const isBonded = Boolean(
    isBondingConnected &&
    (bondingStatus?.authenticatedPathsCount ?? 0) >= 2 &&
    (bondingStatus?.healthyPathsCount ?? 0) >= 2 &&
    participatingPaths.length >= 2
  );

  const bondingValue = isBondingConnected
    ? (isBonded
        ? "Multi-WAN Bonded"
        : "Single-WAN Tunnel")
    : bondingStatus?.state === "CONNECTING"
      ? "Connecting…"
      : "Not active";

  const bondingSub = isBondingConnected
    ? (isBonded
        ? `${bondingStatus?.healthyPathsCount ?? 2} paths actively transmitting`
        : "1 physical path active (awaiting 2nd authenticated link)")
    : bondingStatus?.state === "CONNECTING"
      ? "Relay handshake in progress"
      : "No session running";

  const bondingVariation: Status = isBondingConnected ? "ok" : bondingStatus?.state === "CONNECTING" ? "warn" : "idle";

  const wanPillLabel = interfacesState === "ready"
    ? physicalCount >= 2 && upCount >= 2
      ? "WAN: Connected (2 Active)"
      : defaultRoute || upCount > 0
        ? `WAN: Connected (${defaultRoute?.name ?? `${upCount} Active`})`
        : "WAN: Disconnected"
    : "WAN: Disconnected";

  const activeRtts = wanPaths
    .filter((p) => p.lastHealthCheckMs > 0 && p.rttMs > 0)
    .map((p) => p.rttMs);
  const bondingMinRtt = activeRtts.length > 0 ? Math.min(...activeRtts) : null;
  const latestSpeedPing = speedHistory.length > 0 && speedHistory[0].pingMs > 0
    ? speedHistory[0].pingMs
    : null;

  const latencyValue = bondingMinRtt !== null
    ? `${bondingMinRtt.toFixed(1)} ms`
    : latestSpeedPing !== null
      ? `${latestSpeedPing.toFixed(1)} ms`
      : "Not measured";

  const latencySub = bondingMinRtt !== null
    ? `${activeRtts.length} active subflow probe${activeRtts.length > 1 ? "s" : ""}`
    : latestSpeedPing !== null
      ? `Speed test (${speedHistory[0].serverName || "verified"})`
      : "Probe when connected";

  const latencyVariation: Status = (bondingMinRtt !== null || latestSpeedPing !== null) ? "ok" : "idle";

  return (
    <PageContainer>
      <section>
        <PageHeader
          title="Network & Security Overview"
          subtitle="Your network and security at a glance"
          actions={
            <div className="flex flex-wrap items-center gap-2">
              <StatusIndicator variation={readinessVariation} label={readinessLabel} />
              <StatusIndicator
                variation={connectionVariation}
                label={wanPillLabel}
              />
              <StatusIndicator
                variation={bondingVariation}
                label={`Bonding: ${isBondingConnected ? (isBonded ? "Bonded" : "1 WAN Link") : bondingStatus?.state || "Idle"}`}
              />
              <StatusIndicator
                variation="idle"
                label="Shield: Unavailable"
                className="cursor-help"
              />
            </div>
          }
        />
        <div className="flex items-center justify-between gap-3">
          <Button variant="primary" icon={<IconNetworkManager size={13} />} onClick={() => setActive("network-manager")}>
            Open Network Manager
          </Button>
          <span className="text-[11px] leading-4 text-ink-secondary">
            Inspect interfaces, set up bonding and manage adapters from Network Manager.
          </span>
        </div>
        {error && (() => {
          const norm = normalizeUiError(error, "overview");
          return (
            <div className="mt-3 rounded-xl3 border border-charcoal-600 bg-surface px-4 py-3 text-xs leading-5 shadow-panel">
              <div className="font-semibold text-accent-cyan">{norm.title}</div>
              <div className="mt-0.5 text-ink-secondary">{norm.message}</div>
              <div className="mt-1 text-[11px] text-ink-muted">Tip: {norm.recoveryGuidance}</div>
            </div>
          );
        })()}
      </section>

      <section>
        <SectionHeader title="Network status" description="Honest, unverified states — no connectivity is simulated or implied." />
        <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
          <StatusCard
            title="Network connection"
            value={connectionValue}
            sub={connectionSub}
            variation={connectionVariation}
            icon={<IconActivity size={14} />}
            hint="Read directly from OS routing tables. This build performs no route changes."
          />
          <StatusCard
            title="Network interfaces"
            value={interfacesValue}
            sub={interfacesSub}
            variation={interfacesVariation}
            icon={<IconShield size={14} />}
            hint="Counted from the live operating-system inventory via IP Helper API."
          />
          <StatusCard
            title="Bonding session"
            value={bondingValue}
            sub={bondingSub}
            variation={bondingVariation}
            icon={<IconLock size={14} />}
            hint="MultiNet Wintun multipath relay tunnel status. Aggregates when >= 2 physical links are present."
          />
          <StatusCard
            title="Internet latency"
            value={latencyValue}
            sub={latencySub}
            variation={latencyVariation}
            icon={<IconBell size={14} />}
            hint={
              latencyVariation === "ok"
                ? "Verified round-trip latency measured from live network probes or completed speed test."
                : "No probe sources are attached. Latency values are never simulated."
            }
          />
        </div>
      </section>

      <section>
        <SectionHeader title="Security status" description="Text and color show state; nothing implies protection is active." />
        <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
          <StatusCard title="Firewall" value="Unavailable" sub="Integration pending" variation="idle" icon={<IconShield size={14} />} hint="Protection rules load when the security engine integrates." />
          <StatusCard title="Threat detection" value="No provider" sub="Engine not connected" variation="idle" icon={<IconAlert size={14} />} hint="Detection feeds are mock-only. No validation has occurred." />
          <StatusCard title="ARP protection" value="Not running" sub="Guard inactive" variation="idle" icon={<IconLock size={14} />} hint="Local spoofing guard starts with the protection backend." />
          <StatusCard title="Last scan" value="Never" sub="No scan run" variation="idle" icon={<IconBell size={14} />} hint="Scan workflows arrive in later phases with verified data sources." />
        </div>
      </section>

      <section>
        <SectionHeader title="Network activity" description="Reserved for verified telemetry." />
        <div className="rounded-xl2 border border-charcoal-600 bg-elevated shadow-panel p-4">
          <EmptyState
            icon={<IconActivity size={18} />}
            title="No telemetry yet"
            description="Network activity charts display real collector output after platform integration. No simulated traffic series are rendered at any time."
            action={
              <Button size="sm" variant="ghost" className="mt-2 text-xs" onClick={() => setActive("traffic-analytics")}>
                Open Traffic Analytics
              </Button>
            }
          />
        </div>
      </section>

      <section>
        <SectionHeader title="Security events" description="Real-time and historical event stream." />
        <div className="rounded-xl2 border border-charcoal-600 bg-elevated shadow-panel p-4">
          <ActivityTimeline
            items={[]}
            emptyState={
              <EmptyState
                icon={<IconAlert size={18} />}
                title="No security events recorded"
                description="An empty timeline reflects that no event sources are connected. It is never interpreted as absence of threats."
                action={
                  <Button size="sm" variant="ghost" className="mt-2 text-xs" onClick={() => setActive("security-overview")}>
                    Open Security Center
                  </Button>
                }
              />
            }
          />
        </div>
      </section>
    </PageContainer>
  );
}
