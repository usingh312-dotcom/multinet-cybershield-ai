import { useState } from "react";
import { isSimpleRoute, navItems, useAppStore } from "../store/appStore";
import { useDiagnosticsStore } from "../store/diagnosticsStore";
import { formatUsageProfileLabel } from "../api";
import { IconButton, SearchInput } from "./ui/widgets";
import { IconBell, IconPanelLeft, IconUser } from "./ui/icons";

export function ApplicationHeader() {
  const { active, toggleSidebar } = useAppStore();
  const usageProfile = useDiagnosticsStore((s) => s.usageProfile);
  const [query, setQuery] = useState("");
  const item = navItems.find((n) => n.id === active);
  const group = item?.group ?? "";
  const simpleMode = isSimpleRoute(active);

  return (
    <header className="flex h-14 items-center gap-3 border-b border-slate-200/80 bg-white/85 px-5 backdrop-blur-md">
      <IconButton icon={<IconPanelLeft size={15} />} label="Toggle sidebar" onClick={toggleSidebar} />
      <nav aria-label="Breadcrumb" className="flex min-w-0 items-center gap-2 text-xs sm:text-sm">
        <span className="shrink-0 font-medium text-slate-500">MultiNet CyberShield AI</span>
        {group && <span className="shrink-0 text-slate-300" aria-hidden="true">/</span>}
        {group && <span className="shrink-0 text-slate-500">{group}</span>}
        <span className="shrink-0 text-slate-300" aria-hidden="true">&rsaquo;</span>
        <span aria-current="page" className="truncate font-semibold text-slate-900">{item?.label ?? "Home"}</span>
      </nav>

      <div className="ml-auto flex items-center gap-2.5">
        <div
          aria-label={
            simpleMode
              ? `Speed preference: ${usageProfile === "streaming" ? "Video" : "Downloads"}`
              : `Active Mode A usage profile: ${formatUsageProfileLabel(usageProfile)}`
          }
          className="hidden sm:inline-flex items-center gap-1.5 rounded-full border border-slate-200 bg-slate-100 px-2.5 py-1 text-[11px] font-medium text-slate-700"
        >
          <span
            className={
              usageProfile === "streaming"
                ? "h-1.5 w-1.5 rounded-full bg-cyan-500"
                : "h-1.5 w-1.5 rounded-full bg-blue-600"
            }
            aria-hidden="true"
          />
          <span>
            {simpleMode
              ? `Best for: ${usageProfile === "streaming" ? "Video" : "Downloads"}`
              : `Profile: ${formatUsageProfileLabel(usageProfile)}`}
          </span>
        </div>
        <div className="hidden lg:block">
          <SearchInput value={query} onChange={setQuery} placeholder="Search anything..." />
        </div>
        <IconButton icon={<IconBell size={15} />} label="Notifications (UI preview)" />
        <IconButton icon={<IconUser size={15} />} label="Profile & settings (UI preview)" />
      </div>
    </header>
  );
}
