/**
 * Error normalization utilities for MultiNet CyberShield AI.
 * Maps raw backend, IPC, and network exceptions into human-readable messages
 * with actionable recovery guidance, sanitizing paths and credentials.
 */

export type NormalizedUiError = {
  title: string;
  message: string;
  recoveryGuidance: string;
  isRetryable: boolean;
};

/**
 * Normalizes an unknown error into a structured, safe, user-friendly UI presentation.
 */
export function normalizeUiError(error: unknown, context: string = "system"): NormalizedUiError {
  const isNativeCmd =
    typeof error === "object" &&
    error !== null &&
    "isRuntimeUnavailable" in error &&
    "reason" in error;
  const nativeUnavailable = isNativeCmd && (error as { isRuntimeUnavailable?: unknown }).isRuntimeUnavailable === true;
  const raw = isNativeCmd
    ? String((error as { reason?: unknown }).reason || "")
    : error instanceof Error
      ? error.message
      : String(error || "");
  const lower = raw.toLowerCase();

  // 1. Native bridge / Preview runtime unavailable
  if (
    nativeUnavailable ||
    lower.includes("preview") ||
    lower.includes("bridge unavailable") ||
    lower.includes("native command") ||
    lower.includes("ipc") ||
    lower.includes("__tauri__") ||
    lower.includes("window.__tauri_ipc__")
  ) {
    return {
      title: "Desktop Runtime Required",
      message: "Native network collectors and kernel packet handlers are not attached in browser preview mode.",
      recoveryGuidance: "Launch the desktop application via Tauri (e.g. `npm run tauri dev`) to inspect physical hardware adapters and run bonded tunnels.",
      isRetryable: false,
    };
  }

  // 2. Permission / OS Access Denied
  if (
    lower.includes("access denied") ||
    lower.includes("os error 5") ||
    lower.includes("permission denied") ||
    lower.includes("privilege") ||
    lower.includes("administrator")
  ) {
    return {
      title: "Elevated Privileges Required",
      message: "The operating system prevented modifying route tables, binding raw sockets, or configuring Wintun adapter interfaces.",
      recoveryGuidance: "Right-click MultiNet CyberShield AI and select 'Run as administrator' to grant network configuration privileges.",
      isRetryable: true,
    };
  }

  // 3. Relay connection / Reachability failures
  if (
    lower.includes("connection refused") ||
    lower.includes("timeout") ||
    lower.includes("relay") ||
    lower.includes("unreachable") ||
    lower.includes("no route to host")
  ) {
    return {
      title: "Relay Gateway Unreachable",
      message: "Unable to establish an authenticated UDP session with the bonding relay.",
      recoveryGuidance: "Verify the relay server IP and port in Advanced Settings, and ensure outbound UDP traffic is not blocked by an upstream router firewall.",
      isRetryable: true,
    };
  }

  // 4. Interface down or missing default route
  if (lower.includes("network is unreachable") || lower.includes("no default route") || lower.includes("no eligible")) {
    return {
      title: "Network Adapters Offline",
      message: "No active physical network interfaces with valid gateway routes were discovered.",
      recoveryGuidance: "Connect to Wi-Fi, plug in an Ethernet cable, or connect a mobile USB tether, then click 'Refresh Adapters'.",
      isRetryable: true,
    };
  }

  // 5. Cancelled operations
  if (lower.includes("cancel") || lower.includes("aborted")) {
    return {
      title: "Operation Cancelled",
      message: "The requested diagnostic routine or speed test was cancelled.",
      recoveryGuidance: "You may restart the test at any time using the action controls.",
      isRetryable: true,
    };
  }

  // 6. Sanitize raw error string to avoid leaking internal developer paths or credentials
  const sanitized = raw
    .replace(/[A-Z]:\\[\w\-/\\]+/gi, "[local path]")
    .replace(/(Bearer|Token|Key|Secret)[:\s=]+[\w\-.]+/gi, "$1 [redacted]")
    .slice(0, 180);

  return {
    title: context === "speed-test" ? "Speed Test Notice" : "System Diagnostics Notice",
    message: sanitized || "An unexpected diagnostics event occurred.",
    recoveryGuidance: "If the issue persists, review the local application event log or check your network connection.",
    isRetryable: true,
  };
}
