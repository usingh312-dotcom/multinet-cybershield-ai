/** @type {import('tailwindcss').Config} */
export default {
  content: ["./index.html", "./src/**/*.{ts,tsx}"],
  theme: {
    extend: {
      colors: {
        charcoal: {
          950: "#F3F6FC", 900: "#F8FAFD", 850: "#F1F5FB", 800: "#EFF4FA",
          750: "#E6EEF8", 700: "#E2E8F0", 650: "#E9EFF8", 600: "#DCE5F2"
        },
        accent: { blue: "#2563EB", indigo: "#7C3AED", cyan: "#0284C7", neon: "#059669" },
        surface: "#FFFFFF",
        elevated: "#FFFFFF",
        status: {
          ok: "#10B981",
          warn: "#D97706",
          danger: "#DC2626",
          idle: "#64748B"
        },
        field: "#F8FAFC",
        ink: {
          primary: "#0F172A",
          secondary: "#475569",
          muted: "#64748B"
        }
      },
      borderColor: (theme) => ({
        ...theme("colors"),
        DEFAULT: "#DCE5F2"
      }),
      boxShadow: {
        panel: "0 4px 20px rgba(15, 23, 42, 0.05), 0 1px 3px rgba(15, 23, 42, 0.04)",
        pop: "0 8px 28px rgba(15, 23, 42, 0.08), 0 2px 6px rgba(15, 23, 42, 0.04)",
        ringAccent: "0 0 0 1px rgba(37, 99, 235, 0.25)",
        glow: "0 6px 20px rgba(37, 99, 235, 0.18)",
        glowGreen: "0 6px 20px rgba(16, 185, 129, 0.16)",
        glowIndigo: "0 6px 20px rgba(124, 58, 237, 0.16)"
      },
      borderRadius: {
        xl2: "0.75rem",
        xl3: "0.875rem"
      },
      fontFamily: {
        ui: ["Inter", "Segoe UI", "system-ui", "sans-serif"],
        mono: ["JetBrains Mono", "Cascadia Code", "Consolas", "ui-monospace", "monospace"]
      }
    }
  },
  plugins: []
};
