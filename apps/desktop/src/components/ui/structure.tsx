import type { ReactNode } from "react";
import { cn } from "../../lib/cn";

type SectionHeaderProps = {
  title: string;
  description?: string;
  action?: ReactNode;
};

export function SectionHeader({ title, description, action }: SectionHeaderProps) {
  return (
    <div className="mb-3 flex items-end justify-between gap-4">
      <div>
        <h2 className="flex items-center gap-2 text-sm font-semibold tracking-wide text-ink-primary">
          <span aria-hidden="true" className="h-3.5 w-0.5 rounded-full bg-gradient-to-b from-accent-cyan to-blue-500 drop-shadow-[0_0_4px_rgba(0,229,255,0.6)]" />
          {title}
        </h2>
        {description && <p className="mt-0.5 pl-3 text-xs text-ink-secondary">{description}</p>}
      </div>
      {action && <div className="shrink-0">{action}</div>}
    </div>
  );
}

type PageHeaderProps = {
  title: string;
  subtitle: string;
  actions?: ReactNode;
  icon?: ReactNode;
};

export function PageHeader({ title, subtitle, actions, icon }: PageHeaderProps) {
  return (
    <div className="relative overflow-hidden flex flex-wrap items-end justify-between gap-3 rounded-2xl border border-slate-200/90 bg-white px-5 py-4 shadow-panel">
      <div className="pointer-events-none absolute inset-y-0 left-0 w-1 rounded-l-2xl bg-gradient-to-b from-[#2563EB] via-[#0EA5E9] to-transparent" />
      <div className="pointer-events-none absolute -right-12 -top-12 h-40 w-40 rounded-full bg-sky-400/10 blur-3xl" />
      <div className="relative flex items-start gap-3">
        {icon && (
          <span className="mt-0.5 flex h-10 w-10 shrink-0 items-center justify-center rounded-xl2 border border-sky-200 bg-gradient-to-br from-sky-50 to-blue-50 text-blue-600 shadow-sm">
            {icon}
          </span>
        )}
        <div>
          <h1 className={cn("font-bold tracking-tight text-slate-900", icon ? "text-xl" : "text-xl")}>{title}</h1>
          <p className="mt-1 max-w-2xl text-sm text-slate-600">{subtitle}</p>
        </div>
      </div>
      {actions && <div className="relative flex items-center gap-2">{actions}</div>}
    </div>
  );
}

type PageContainerProps = {
  children: ReactNode;
  className?: string;
};

export function PageContainer({ children, className }: PageContainerProps) {
  return (
    <div className={cn("flex w-full max-w-6xl flex-col gap-7 p-6", className)}>
      {children}
    </div>
  );
}
