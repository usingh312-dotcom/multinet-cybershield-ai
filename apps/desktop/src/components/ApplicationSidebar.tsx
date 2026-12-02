import { useState } from "react";
import {
  defaultRouteFor,
  parentForRoute,
  sidebarSections,
  useAppStore,
  type NavParentId,
  type SidebarEntry,
  type SidebarEntryId
} from "../store/appStore";
import { useSystemStore } from "../store/systemStore";
import { cn } from "../lib/cn";
import {
  IconAnalytics, IconBonding, IconCheck, IconChevronDown, IconCopilot, IconDns, IconEndpoint,
  IconFirewall, IconIncident, IconNetworkManager, IconOverview, IconPanelLeft,
  IconReports, IconShield, IconSpeed, IconThreatDetection, IconThreatIntel, IconUser
} from "./ui/icons";
import { IconButton } from "./ui/widgets";
import { StatusIndicator } from "./ui/feedback";
import type { ReactNode } from "react";

const navIcons: Record<string, (p: { size?: number; className?: string }) => ReactNode> = {
  "overview": IconOverview,
  "network-manager": IconNetworkManager,
  "internet-bonding": IconBonding,
  "traffic-analytics": IconAnalytics,
  "speed-test": IconSpeed,
  "security-overview": IconShield,
  "threat-detection": IconThreatDetection,
  "threat-intelligence": IconThreatIntel,
  "endpoint-security": IconEndpoint,
  "dns-protection": IconDns,
  "ai-firewall": IconFirewall,
  "incident-response": IconIncident,
  "security-reports": IconReports,
  "ai-copilot": IconCopilot,
  "diagnostics": IconAnalytics,
  "security-center": IconShield,
  "incidents-reports": IconIncident
};

function ProductMark({ compact = false }: { compact?: boolean }) {
  return (
    <div className={cn("flex items-center gap-2.5 px-2.5 py-3.5", compact && "justify-center px-0")}>
      <span className="relative flex h-9 w-9 shrink-0 items-center justify-center rounded-xl2 bg-gradient-to-br from-[#2563EB] via-[#1D4ED8] to-[#0EA5E9] text-white shadow-[0_6px_16px_rgba(37,99,235,0.28)]">
        <IconShield size={18} />
        <span className="absolute text-[9px] font-extrabold tracking-tight text-white">M</span>
      </span>
      {!compact && (
        <div className="leading-tight">
          <div className="flex items-center gap-1.5 text-[13.5px] font-bold tracking-tight text-slate-900">
            MultiNet CyberShield
            <span className="rounded bg-gradient-to-r from-blue-600 to-sky-500 px-1 py-px text-[9px] font-bold text-white">AI</span>
          </div>
          <div className="text-[10.5px] font-medium text-sky-600">Secure. Smart. Always On.</div>
        </div>
      )}
    </div>
  );
}

export function ApplicationSidebar() {
  const { active, setActive, sidebarCollapsed, toggleSidebar } = useAppStore();
  const { foundation, database, error, loading } = useSystemStore();
  const activeParent = parentForRoute(active);
  const [expanded, setExpanded] = useState<SidebarEntryId[]>(activeParent ? [activeParent] : []);

  const isParentOpen = (entry: SidebarEntry) =>
    Boolean(entry.children) &&
    (expanded.includes(entry.id) || entry.children!.some((child) => child.id === active));

  const toggleParent = (id: SidebarEntryId) =>
    setExpanded((prev) => (prev.includes(id) ? prev.filter((item) => item !== id) : [...prev, id]));

  const selectParent = (entry: SidebarEntry) => {
    if (!expanded.includes(entry.id)) {
      setExpanded((prev) => [...prev, entry.id]);
    }
    setActive(defaultRouteFor(entry.id as NavParentId));
  };

  const dbReady = Boolean(database?.migrations_applied);
  const coreHealthy = Boolean(foundation) && dbReady && !error;
  const coreDegraded = Boolean(foundation) && (!dbReady || Boolean(error));
  const operational = loading && !foundation
    ? { title: "Connecting to backend…", detail: "Initializing local runtime", variation: "warn" as const, pill: "Connecting" }
    : coreHealthy
      ? { title: "Core online", detail: "Local runtime and DB ready", variation: "ok" as const, pill: "Core online" }
      : coreDegraded
        ? { title: "Core degraded", detail: error ? error.slice(0, 60) : "Database migrations incomplete", variation: "warn" as const, pill: "Core degraded" }
        : { title: "Core offline", detail: error ? error.slice(0, 60) : "Desktop runtime unavailable", variation: "idle" as const, pill: "Core offline" };

  return (
    <aside
      aria-label="Application sidebar"
      className={cn(
        "flex shrink-0 flex-col border-r border-slate-200/80 bg-white/95 backdrop-blur-md transition-[width] duration-150",
        sidebarCollapsed ? "w-16" : "w-60"
      )}
    >
      {sidebarCollapsed ? (
        <button type="button" onClick={toggleSidebar} className="py-2" title="Expand sidebar" aria-label="Expand sidebar">
          <ProductMark compact />
        </button>
      ) : (
        <ProductMark />
      )}

      <nav
        aria-label="Primary navigation"
        className={cn("min-h-0 flex-1 space-y-4 overflow-y-auto pb-2", sidebarCollapsed ? "px-1.5" : "px-3")}
      >
        {sidebarSections.map((section) => (
          <div key={section.label} role="group" aria-label={section.label}>
            {!sidebarCollapsed && (
              <div className="px-2 pb-1.5 text-[10px] font-semibold uppercase tracking-[0.16em] text-slate-400">
                {section.label}
              </div>
            )}
            <ul className="space-y-1">
              {section.items.map((entry) => {
                const Icon = navIcons[entry.id];
                const hasChildren = Boolean(entry.children?.length);
                const isActive = active === entry.id;
                const isParentActive = Boolean(entry.children?.some((child) => child.id === active));
                const highlighted = isActive || isParentActive;
                const open = isParentOpen(entry);
                const childrenId = `sidebar-children-${entry.id}`;

                return (
                  <li key={entry.id}>
                    <div className="flex items-center gap-0.5">
                      <button
                        type="button"
                        onClick={() => (hasChildren ? selectParent(entry) : setActive(entry.id as typeof active))}
                        title={sidebarCollapsed ? entry.label : undefined}
                        aria-current={highlighted ? "page" : undefined}
                        aria-expanded={hasChildren ? open : undefined}
                        aria-controls={hasChildren ? childrenId : undefined}
                        className={cn(
                          "flex min-w-0 flex-1 items-center gap-2.5 rounded-xl px-2.5 py-2 text-[13.5px] font-medium transition",
                          highlighted
                            ? "border border-transparent bg-gradient-to-r from-[#2563EB] to-[#0EA5E9] text-white shadow-[0_6px_16px_rgba(37,99,235,0.26)]"
                            : "border border-transparent text-slate-600 hover:bg-slate-100/90 hover:text-slate-900 focus:bg-slate-100"
                        )}
                      >
                        {Icon && (
                          <span
                            className={cn(
                              "shrink-0",
                              highlighted
                                ? "text-white"
                                : entry.primary
                                  ? "text-blue-600"
                                  : "text-slate-400"
                            )}
                          >
                            {Icon({})}
                          </span>
                        )}
                        {!sidebarCollapsed && (
                          <span className="flex min-w-0 flex-1 items-center justify-between gap-1.5">
                            <span className="truncate">{entry.label}</span>
                            {entry.id === "ai-copilot" && (
                              <span
                                className={cn(
                                  "rounded-full px-1.5 py-0.5 text-[9px] font-semibold leading-none",
                                  highlighted
                                    ? "bg-white/25 text-white"
                                    : "bg-purple-100 text-purple-700"
                                )}
                              >
                                Beta
                              </span>
                            )}
                          </span>
                        )}
                      </button>

                      {hasChildren && !sidebarCollapsed && (
                        <button
                          type="button"
                          onClick={() => toggleParent(entry.id)}
                          aria-label={`${open ? "Collapse" : "Expand"} ${entry.label}`}
                          aria-expanded={open}
                          aria-controls={childrenId}
                          className="rounded-lg p-1.5 text-slate-400 transition hover:bg-slate-100 hover:text-slate-700 focus:bg-slate-100"
                        >
                          <IconChevronDown
                            size={14}
                            className={cn("transition-transform", open && "rotate-180")}
                          />
                        </button>
                      )}
                    </div>

                    {hasChildren && !sidebarCollapsed && open && (
                      <ul id={childrenId} aria-label={`${entry.label} sections`} className="ml-3 mt-1 space-y-0.5 border-l border-slate-200 pl-2">
                        {entry.children!.map((child) => {
                          const ChildIcon = navIcons[child.id];
                          const childActive = active === child.id;
                          return (
                            <li key={child.id}>
                              <button
                                type="button"
                                onClick={() => setActive(child.id)}
                                aria-current={childActive ? "page" : undefined}
                                className={cn(
                                  "flex w-full items-center gap-2 rounded-lg px-2 py-1 text-[13px] transition",
                                  childActive
                                    ? "bg-blue-50 font-semibold text-blue-700"
                                    : "text-slate-600 hover:bg-slate-100 hover:text-slate-900 focus:bg-slate-100"
                                )}
                              >
                                {ChildIcon && (
                                  <span className={cn("shrink-0", childActive ? "text-blue-600" : "text-slate-400")}>
                                    {ChildIcon({ size: 14 })}
                                  </span>
                                )}
                                <span className="truncate">{child.label}</span>
                              </button>
                            </li>
                          );
                        })}
                      </ul>
                    )}
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
      </nav>

      <div
        className={cn(
          "flex flex-col gap-2 border-t border-slate-200/80 bg-slate-50/70 p-2.5",
          sidebarCollapsed && "items-center"
        )}
      >
        {!sidebarCollapsed && (
          <div className="rounded-xl border border-slate-200/90 bg-white px-3 py-2.5 shadow-sm">
            <div className="flex items-center gap-2 text-[11.5px] font-semibold text-slate-900">
              <span
                className={cn(
                  "flex h-5 w-5 shrink-0 items-center justify-center rounded-full text-white",
                  operational.variation === "ok"
                    ? "bg-emerald-500"
                    : operational.variation === "warn"
                      ? "bg-amber-500"
                      : "bg-slate-400"
                )}
                aria-hidden="true"
              >
                <IconCheck size={11} />
              </span>
              <span className="truncate">{operational.title}</span>
            </div>
            <p className="mt-0.5 truncate pl-7 text-[10px] text-slate-500">
              {operational.detail}
            </p>
            <div className="mt-1.5 flex items-center justify-between pl-7 text-[10px] text-slate-500">
              <span className="font-mono font-medium">v{foundation?.version ?? "—"}</span>
              <StatusIndicator
                variation={operational.variation}
                label={operational.pill}
                className="!text-[9px] leading-none"
              />
            </div>
          </div>
        )}

        <div className="flex w-full items-center justify-between gap-1">
          <button
            type="button"
            onClick={() => setActive("settings")}
            aria-current={active === "settings" ? "page" : undefined}
            title="Desktop Operator"
            className={cn(
              "flex min-w-0 items-center gap-2 rounded-lg px-2 py-1.5 text-xs transition",
              active === "settings"
                ? "bg-cyan-400/12 text-ink-primary"
                : "text-ink-secondary hover:text-ink-primary focus:text-ink-primary",
              sidebarCollapsed && "justify-center"
            )}
          >
            <IconUser />
            {!sidebarCollapsed && <span className="truncate">Desktop Operator</span>}
          </button>
          <IconButton
            icon={<IconPanelLeft size={15} />}
            label={sidebarCollapsed ? "Expand sidebar" : "Collapse sidebar"}
            onClick={toggleSidebar}
            active={sidebarCollapsed}
          />
        </div>
      </div>
    </aside>
  );
}
