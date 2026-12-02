import { useState } from "react";
import { navItems, useAppStore } from "../store/appStore";
import { IconButton, SearchInput } from "./ui/widgets";
import { IconBell, IconPanelLeft, IconUser } from "./ui/icons";

export function ApplicationHeader() {
  const { active, toggleSidebar } = useAppStore();
  const [query, setQuery] = useState("");
  const item = navItems.find((n) => n.id === active);
  const group = item?.group ?? "";

  return (
    <header className="flex h-14 items-center gap-3 border-b border-slate-200/80 bg-white/85 px-5 backdrop-blur-md">
      <IconButton icon={<IconPanelLeft size={15} />} label="Toggle sidebar" onClick={toggleSidebar} />
      <nav aria-label="Breadcrumb" className="flex min-w-0 items-center gap-2 text-xs sm:text-sm">
        <span className="shrink-0 font-medium text-slate-500">MultiNet CyberShield AI</span>
        {group && <span className="shrink-0 text-slate-300" aria-hidden="true">/</span>}
        {group && <span className="shrink-0 text-slate-500">{group}</span>}
        <span className="shrink-0 text-slate-300" aria-hidden="true">&rsaquo;</span>
        <span aria-current="page" className="truncate font-semibold text-slate-900">{item?.label ?? "Overview"}</span>
      </nav>

      <div className="ml-auto flex items-center gap-2.5">
        <div className="hidden lg:block">
          <SearchInput value={query} onChange={setQuery} placeholder="Search anything..." />
        </div>
        <IconButton icon={<IconBell size={15} />} label="Notifications (UI preview)" />
        <IconButton icon={<IconUser size={15} />} label="Profile & settings (UI preview)" />
      </div>
    </header>
  );
}
