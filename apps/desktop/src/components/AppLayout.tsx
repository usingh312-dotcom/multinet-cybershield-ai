import { useEffect, useRef } from "react";
import { navItems, useAppStore } from "../store/appStore";
import { ApplicationHeader } from "./ApplicationHeader";
import { ApplicationSidebar } from "./ApplicationSidebar";
import { ModuleTabs } from "./ModuleTabs";

export function AppLayout({ children }: { children: React.ReactNode }) {
  const { active } = useAppStore();
  const item = navItems.find((n) => n.id === active);
  const mainRef = useRef<HTMLElement>(null);

  // Route changes must not strand keyboard focus on the previous page.
  useEffect(() => {
    mainRef.current?.focus({ preventScroll: true });
  }, [item?.id]);

  return (
    <div className="flex h-screen flex-col overflow-hidden bg-charcoal-950 text-ink-primary">
      <div className="flex min-h-0 flex-1 overflow-hidden">
        <ApplicationSidebar />
        <div className="flex min-w-0 flex-1 flex-col">
          <ApplicationHeader />
          <main
            ref={mainRef}
            tabIndex={-1}
            role="main"
            aria-label={`${item?.label ?? "Overview"} screen`}
            className="relative min-h-0 flex-1 overflow-y-auto bg-charcoal-950 outline-none"
          >
            <div className="pointer-events-none fixed right-0 top-0 h-64 w-[48rem] bg-gradient-to-bl from-sky-400/10 via-blue-400/5 to-transparent" />
            <ModuleTabs />
            <div className="relative inset-x-0" key={item?.id}>
              {children}
            </div>
          </main>
        </div>
      </div>
    </div>
  );
}
