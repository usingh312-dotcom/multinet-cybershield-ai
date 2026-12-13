import type { ButtonHTMLAttributes, ReactNode } from "react";
import { cn } from "../../lib/cn";
import { IconInfo } from "./icons";

const variants = {
  primary: "border-transparent bg-blue-600 bg-gradient-to-r from-[#2563EB] to-[#0EA5E9] text-white shadow-[0_4px_14px_rgba(37,99,235,0.24)] hover:bg-blue-700 focus:bg-blue-700",
  secondary: "border-slate-200 bg-white text-slate-700 shadow-sm hover:bg-slate-50 focus:bg-slate-50",
  ghost: "border-transparent bg-transparent text-slate-600 hover:bg-slate-100 hover:text-blue-600 focus:text-blue-600",
  danger: "border-red-200 bg-red-50 text-red-700 hover:bg-red-100 focus:bg-red-100"
} as const;

const sizes = {
  sm: "h-7 px-2.5 text-[11px]",
  md: "h-8 px-3 text-xs",
  lg: "h-9 px-3.5 text-sm"
} as const;

type ButtonProps = Omit<ButtonHTMLAttributes<HTMLButtonElement>, "onClick" | "disabled" | "className" | "type"> & {
  children: ReactNode;
  onClick?: () => void;
  variant?: keyof typeof variants;
  size?: keyof typeof sizes;
  disabled?: boolean;
  disabledReason?: string;
  icon?: ReactNode;
  className?: string;
};

export function Button({ children, onClick, variant = "secondary", size = "md", disabled = false, disabledReason, icon, className, title, ...rest }: ButtonProps) {
  const effectiveVariant = disabled ? variant === "primary" ? "secondary" : variant : variant;
  return (
    <button
      type="button"
      onClick={disabled ? undefined : onClick}
      aria-disabled={disabled}
      title={disabled ? disabledReason : title}
      className={cn(
        "inline-flex items-center gap-1.5 rounded-lg border font-medium transition focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-cyan/70 focus-visible:ring-offset-1 focus-visible:ring-offset-charcoal-950 disabled:cursor-not-allowed",
        sizes[size],
        variants[effectiveVariant as keyof typeof variants],
        className,
        disabled && "cursor-not-allowed border-charcoal-600 bg-charcoal-800/50 text-ink-muted opacity-70"
      )}
      {...rest}
    >
      {icon}
      {children}
    </button>
  );
}

type BadgeTone = "neutral" | "ok" | "warn" | "danger" | "accent";

const badgeTones: Record<BadgeTone, string> = {
  neutral: "border-slate-200 bg-slate-100 text-slate-600",
  ok: "border-emerald-200 bg-emerald-50 text-emerald-700",
  warn: "border-amber-200 bg-amber-50 text-amber-700",
  danger: "border-red-200 bg-red-50 text-red-700",
  accent: "border-sky-200 bg-sky-50 text-sky-700"
};

export function Badge({ children, tone = "neutral", className }: { children: ReactNode; tone?: BadgeTone; className?: string }) {
  return (
    <span className={cn("inline-flex items-center gap-1 rounded-md border px-1.5 py-0.5 text-[10px] font-semibold uppercase tracking-wider", badgeTones[tone], className)}>
      {children}
    </span>
  );
}

type KeyValueProps = {
  label: string;
  value: ReactNode;
  mono?: boolean;
};

export function KeyValue({ label, value, mono = false }: KeyValueProps) {
  return (
    <div className="flex items-baseline justify-between gap-6 border-b border-charcoal-600/60 py-2 last:border-0">
      <span className="text-xs text-ink-secondary">{label}</span>
      <span className={cn("text-xs text-ink-primary", mono && "font-mono tabular-nums")}>{value}</span>
    </div>
  );
}

type SelectFieldProps = {
  label: string;
  options: string[];
  disabled: boolean;
  disabledReason?: string;
  hint?: string;
};

export function SelectField({ label, options, disabled, disabledReason, hint }: SelectFieldProps) {
  return (
    <div>
      <label className="mb-1 block text-xs font-medium text-ink-secondary">{label}</label>
      <div className="relative">
        <select
          disabled={disabled}
          aria-disabled={disabled}
          title={disabled ? disabledReason : undefined}
          className={cn(
            "h-8 w-full appearance-none rounded-lg border border-charcoal-600 bg-field pl-2.5 pr-7 text-xs text-ink-primary disabled:cursor-not-allowed disabled:border-charcoal-600/60 disabled:bg-charcoal-800/40 disabled:text-ink-muted"
          )}
        >
          {/* Disabled selects announce availability only — no values are stored until backend integration exists. */}
          {options.map((opt) => (
            <option key={opt} value={opt}>{opt}{disabled ? " — pending" : ""}</option>
          ))}
        </select>
        <svg viewBox="0 0 24 24" width="12" height="12" fill="none" stroke="currentColor" strokeWidth={1.8} strokeLinecap="round" strokeLinejoin="round" className="pointer-events-none absolute right-2.5 top-1/2 -translate-y-1/2 text-ink-muted" aria-hidden="true">
          <path d="M6 9l6 6 6-6" />
        </svg>
      </div>
      {hint && <p className="mt-1 text-[10px] leading-4 text-ink-muted">{hint}</p>}
    </div>
  );
}

export function IntegrationNotice({ children }: { children: ReactNode }) {
  return (
    <div className="flex items-start gap-2.5 rounded-xl3 border border-charcoal-600 bg-surface px-4 py-3 text-xs leading-5 text-ink-secondary shadow-panel">
      <span className="mt-0.5 rounded-lg border border-cyan-400/25 bg-cyan-400/8 p-1.5 text-accent-cyan"><IconInfo size={13} /></span>
      <div>{children}</div>
    </div>
  );
}
