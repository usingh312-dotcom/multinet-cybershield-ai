import { describe, expect, it } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import App from "../../App";
import DownloadsPage from "../../pages/Downloads";
import HomePage from "../../pages/Home";
import { invokeMock } from "../setup/browser";
import { useAppStore } from "../../store/appStore";
import { resetDiagnosticsStore } from "../../store/diagnosticsStore";
import { resetDownloadsStore } from "../../store/downloadsStore";
import { resetSystemStore } from "../../store/systemStore";
import { NativeCommandError, type DownloadDetail, type DownloadRecord, type DownloadSettings, type DownloadSummary } from "../../api";
import { mapDownloadDialogError } from "../../lib/downloadErrors";

const SAMPLE_SETTINGS: DownloadSettings = {
  defaultDir: "C:\\Users\\Test\\Downloads",
  defaultConnectionsPerLink: 4,
  globalMaxConcurrentConnections: 16,
  maxConcurrentDownloads: 2,
  segmentSizeBytes: 4 * 1024 * 1024,
  defaultLinkPolicy: "balanced",
  speedLimitBps: 0,
  phoneOver1gbConfirm: true,
  updatedAt: "2026-12-14T12:00:00Z",
};

const ACTIVE_DOWNLOAD: DownloadRecord = {
  id: "dl-1",
  urlRedacted: "https://releases.ubuntu.com/24.04/ubuntu.iso",
  finalUrlRedacted: "https://releases.ubuntu.com/24.04/ubuntu.iso",
  fileName: "ubuntu.iso",
  fileExt: "iso",
  destDir: "C:\\Users\\Test\\Downloads",
  destPath: "C:\\Users\\Test\\Downloads\\ubuntu.iso",
  partPath: "C:\\Users\\Test\\Downloads\\ubuntu.iso.part",
  expectedSha256: null,
  verifiedSha256: null,
  totalBytes: 100 * 1024 * 1024,
  downloadedBytes: 50 * 1024 * 1024,
  wifiBytes: 35 * 1024 * 1024,
  phoneBytes: 15 * 1024 * 1024,
  wifiBps: 30_000_000,
  phoneBps: 15_000_000,
  activeWifiConnections: 4,
  activePhoneConnections: 4,
  rangeSupported: true,
  etag: "\"etag-1\"",
  lastModified: null,
  contentType: "application/octet-stream",
  status: "downloading",
  linkPolicy: "balanced",
  segmentSizeBytes: 4 * 1024 * 1024,
  maxConnectionsPerLink: 4,
  speedLimitBps: 0,
  allowPhoneOver1gb: false,
  errorCode: null,
  errorMessage: null,
  speedBps: 45_000_000,
  etaSeconds: 9,
  progressPct: 50,
  segmentsTotal: 25,
  segmentsCompleted: 12,
  createdAt: "2026-12-14T12:00:00Z",
  startedAt: "2026-12-14T12:00:01Z",
  completedAt: null,
  updatedAt: "2026-12-14T12:00:10Z",
};

const COMPLETED_DOWNLOAD: DownloadRecord = {
  ...ACTIVE_DOWNLOAD,
  id: "dl-2",
  urlRedacted: "https://sdk.example.com/archive.zip",
  finalUrlRedacted: "https://sdk.example.com/archive.zip",
  fileName: "sdk-archive.zip",
  fileExt: "zip",
  status: "completed",
  downloadedBytes: 20 * 1024 * 1024,
  totalBytes: 20 * 1024 * 1024,
  wifiBytes: 14 * 1024 * 1024,
  phoneBytes: 6 * 1024 * 1024,
  speedBps: 0,
  wifiBps: 0,
  phoneBps: 0,
  activeWifiConnections: 0,
  activePhoneConnections: 0,
  progressPct: 100,
  segmentsCompleted: 5,
  segmentsTotal: 5,
  verifiedSha256: "a".repeat(64),
  completedAt: "2026-12-14T12:01:00Z",
};

function makeSummary(overrides: Partial<DownloadSummary> = {}): DownloadSummary {
  return {
    activeCount: 1,
    queuedCount: 0,
    pausedCount: 0,
    completedCount: 1,
    failedCount: 0,
    totalSpeedBps: 45_000_000,
    wifiSpeedBps: 30_000_000,
    phoneSpeedBps: 15_000_000,
    primaryActiveFile: "ubuntu.iso",
    primaryActiveProgressPct: 50,
    phoneBudget: {
      dailyUsedBytes: 15 * 1024 * 1024,
      monthlyUsedBytes: 15 * 1024 * 1024,
      reservedBytes: 0,
      dailyLimitMib: 500,
      monthlyLimitMib: 5000,
      usagePct: 3,
      warn80: false,
      blocked100: false,
      remainingBytes: 485 * 1024 * 1024,
    },
    ...overrides,
  };
}

function resetStores() {
  (globalThis as Record<string, unknown>).__TAURI_TEST_RUNTIME__ = true;
  resetSystemStore();
  resetDiagnosticsStore();
  resetDownloadsStore();
  useAppStore.setState({ active: "home", sidebarCollapsed: false });
}

describe("NM-08.X1 Multi-Link Download Manager UI", () => {
  it("renders Downloads primary navigation item and navigates to DownloadsPage", async () => {
    resetStores();
    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "get_foundation_status":
          return { product: "MultiNet CyberShield AI", version: "0.1.0", phase: "Phase 1", note: "" };
        case "get_database_status":
          return { db_file: "app.db", migrations_applied: 5, latest_version: 5, foreign_keys_enabled: true };
        case "get_usage_profile":
          return "download";
        case "get_user_preferences":
          return { showAdvancedTools: false, language: "en" };
        case "list_downloads":
          return [];
        case "get_download_summary":
          return makeSummary({ activeCount: 0, completedCount: 0, totalSpeedBps: 0, primaryActiveFile: null });
        case "get_download_settings":
          return SAMPLE_SETTINGS;
        case "list_network_interfaces":
          return [];
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<App />);
    const nav = screen.getByRole("navigation", { name: "Primary navigation" });
    const dlNav = within(nav).getByRole("button", { name: /Downloads/i });
    expect(dlNav).toBeInTheDocument();

    await user.click(dlNav);
    expect(await screen.findByText("No downloads here yet")).toBeInTheDocument();
  });

  it("displays real active download summary on Home card and links directly to Add modal", async () => {
    resetStores();
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "get_download_summary") return makeSummary();
      if (command === "list_network_interfaces") return [];
      if (command === "list_wan_paths") return [];
      if (command === "get_traffic_history") return [];
      if (command === "get_system_proxy_status") return { applied: false, systemProxyEnabled: false, hasPendingBackup: false };
      if (command === "get_reliability_settings") {
        return {
          safeSitesWifiOnly: true,
          customBypassDomains: [],
          defaultBypassDomains: [],
          affinityMode: "smart",
          affinitySmartMaxFlows: 2,
          affinityWindowSecs: 300,
          phoneDailyLimitMib: 0,
          phoneMonthlyLimitMib: 0,
        };
      }
      return null;
    });

    const user = userEvent.setup();
    render(<HomePage />);
    expect(await screen.findByText("ubuntu.iso")).toBeInTheDocument();
    expect(screen.getByText("45.0 Mbps")).toBeInTheDocument();
    expect(screen.getByText("50%")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Add download" }));
    expect(useAppStore.getState().active).toBe("downloads");
  });

  it("renders list, filters by status and search, and shows per-link Wi-Fi/Phone breakdown in details", async () => {
    resetStores();
    const detail: DownloadDetail = {
      download: ACTIVE_DOWNLOAD,
      segments: [],
      recentSamples: [],
      recentEvents: [
        { eventType: "added", message: "Added https://releases.ubuntu.com/24.04/ubuntu.iso", metadataJson: null, createdAt: "2026-12-14T12:00:00Z" },
      ],
    };

    invokeMock.mockImplementation(async (command: string) => {
      switch (command) {
        case "list_downloads":
          return [ACTIVE_DOWNLOAD, COMPLETED_DOWNLOAD];
        case "get_download_summary":
          return makeSummary();
        case "get_download_settings":
          return SAMPLE_SETTINGS;
        case "get_download_detail":
          return detail;
        case "list_network_interfaces":
          return [];
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<DownloadsPage />);
    expect(await screen.findByText("ubuntu.iso")).toBeInTheDocument();
    expect(screen.getByText("sdk-archive.zip")).toBeInTheDocument();
    expect(screen.getByText("Wi-Fi 70% · Phone 30%")).toBeInTheDocument();

    // Filter to Completed
    await user.click(screen.getByRole("tab", { name: "Completed" }));
    expect(screen.queryByText("ubuntu.iso")).not.toBeInTheDocument();
    expect(screen.getByText("sdk-archive.zip")).toBeInTheDocument();

    // Back to All & search
    await user.click(screen.getByRole("tab", { name: "All" }));
    await user.type(screen.getByRole("searchbox", { name: "Search downloads" }), "ubuntu");
    expect(screen.getByText("ubuntu.iso")).toBeInTheDocument();
    expect(screen.queryByText("sdk-archive.zip")).not.toBeInTheDocument();

    // Expand details -> shows Wi-Fi and Phone USB breakdown
    await user.click(screen.getByRole("button", { name: "Details" }));
    expect(await screen.findByText("Wi-Fi contribution")).toBeInTheDocument();
    expect(screen.getByText("Phone USB contribution")).toBeInTheDocument();
    expect(screen.getAllByText(/Active connections: 4/i)).toHaveLength(2);
  });

  it("invokes pause, cancel, speed limit, policy change, and SHA-256 verification commands", async () => {
    resetStores();
    const calls: string[] = [];
    invokeMock.mockImplementation(async (command: string) => {
      calls.push(command);
      switch (command) {
        case "list_downloads":
          return [ACTIVE_DOWNLOAD];
        case "get_download_summary":
          return makeSummary();
        case "get_download_settings":
          return SAMPLE_SETTINGS;
        case "pause_download":
          return { ...ACTIVE_DOWNLOAD, status: "paused", speedBps: 0 };
        case "set_download_link_policy":
          return { ...ACTIVE_DOWNLOAD, linkPolicy: "save_phone_data" };
        case "set_download_speed_limit":
          return { ...ACTIVE_DOWNLOAD, speedLimitBps: 1024 * 1024 };
        case "verify_download_checksum":
          return { downloadId: "dl-1", computedSha256: "b".repeat(64), expectedSha256: null, matched: null };
        case "get_download_detail":
          return { download: ACTIVE_DOWNLOAD, segments: [], recentSamples: [], recentEvents: [] };
        case "list_network_interfaces":
          return [];
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<DownloadsPage />);
    expect(await screen.findByText("ubuntu.iso")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Pause" }));
    await waitFor(() => expect(calls).toContain("pause_download"));

    await user.click(screen.getByRole("button", { name: "Details" }));
    const policySelect = await screen.findByLabelText("Connection policy");
    await user.selectOptions(policySelect, "save_phone_data");
    await waitFor(() => expect(calls).toContain("set_download_link_policy"));

    const speedSelect = screen.getByLabelText("Download speed cap");
    await user.selectOptions(speedSelect, String(1024 * 1024));
    await waitFor(() => expect(calls).toContain("set_download_speed_limit"));

    await user.click(screen.getByRole("button", { name: "Verify" }));
    await waitFor(() => expect(calls).toContain("verify_download_checksum"));
  });

  it("probes URL, enforces >1 GB phone confirmation, and saves Download Settings", async () => {
    resetStores();
    const calls: Array<{ cmd: string; args: unknown }> = [];
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      calls.push({ cmd: command, args });
      switch (command) {
        case "list_downloads":
          return [];
        case "get_download_summary":
          return makeSummary({ activeCount: 0, completedCount: 0, totalSpeedBps: 0 });
        case "get_download_settings":
          return SAMPLE_SETTINGS;
        case "update_download_settings":
          return { ...SAMPLE_SETTINGS, maxConcurrentDownloads: 4 };
        case "list_network_interfaces":
          return [
            {
              id: "{phone}",
              name: "Ethernet 2",
              description: "Remote NDIS",
              kind: "ethernet",
              isUp: true,
              isPhysical: true,
              ipv4Addresses: ["192.168.42.5"],
            },
          ];
        case "probe_download_url":
          return {
            urlRedacted: "https://cdn.example.com/big.iso",
            finalUrlRedacted: "https://cdn.example.com/big.iso",
            fileName: "big.iso",
            fileExt: "iso",
            contentLength: 2 * 1024 * 1024 * 1024,
            rangeSupported: true,
            etag: "\"big\"",
            lastModified: null,
            contentType: "application/octet-stream",
            estimatedSegments: 512,
            requiresOver1gbConfirm: true,
          };
        case "add_download":
          return ACTIVE_DOWNLOAD;
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<DownloadsPage />);

    // Open settings panel and save update
    await user.click(await screen.findByRole("button", { name: "Settings" }));
    await user.click(screen.getByRole("button", { name: "Save preferences" }));
    await waitFor(() => expect(screen.getByText("Download settings saved.")).toBeInTheDocument());

    // Open Add Download dialog
    const addBtns = screen.getAllByRole("button", { name: "Add download" });
    await user.click(addBtns[0]);
    const urlInput = screen.getByLabelText("Download URL (HTTPS / HTTP)");
    await user.type(urlInput, "https://cdn.example.com/big.iso");
    await user.click(screen.getByRole("button", { name: "Check link" }));

    expect(await screen.findByText("Fast download: supported")).toBeInTheDocument();
    expect(screen.getByText("Host: cdn.example.com")).toBeInTheDocument();
    expect(screen.queryByText(/application\/octet-stream/i)).not.toBeInTheDocument();
    const startBtn = screen.getByRole("button", { name: "Start download" });
    // Over 1 GB with phone connected must block Start until explicitly checked!
    expect(startBtn).toBeDisabled();

    const dialog = screen.getByRole("dialog");
    await user.click(within(dialog).getByRole("checkbox"));
    expect(startBtn).toBeEnabled();
    await user.click(startBtn);

    await waitFor(() => expect(calls.some((c) => c.cmd === "add_download")).toBe(true));
  });

  it("displays budget warnings, single-link badge, error details, and invokes batch actions cleanly", async () => {
    resetStores();
    const called: string[] = [];
    const failedDl: DownloadRecord = {
      ...ACTIVE_DOWNLOAD,
      id: "dl-fail",
      fileName: "broken.tar.gz",
      status: "failed",
      rangeSupported: false,
      errorCode: "http_404",
      errorMessage: "HTTP 404 from server",
      speedBps: 0,
      progressPct: 0,
    };

    invokeMock.mockImplementation(async (command: string) => {
      called.push(command);
      switch (command) {
        case "list_downloads":
          return [failedDl];
        case "get_download_summary":
          return makeSummary({
            activeCount: 0,
            failedCount: 1,
            phoneBudget: {
              dailyUsedBytes: 95 * 1024 * 1024,
              monthlyUsedBytes: 95 * 1024 * 1024,
              reservedBytes: 0,
              dailyLimitMib: 100,
              monthlyLimitMib: 1000,
              usagePct: 95,
              warn80: true,
              blocked100: false,
              remainingBytes: 5 * 1024 * 1024,
            },
          });
        case "get_download_settings":
          return SAMPLE_SETTINGS;
        case "list_network_interfaces":
          return [];
        case "pause_all_downloads":
        case "resume_all_downloads":
          return [];
        case "clear_completed_downloads":
          return 1;
        case "probe_download_url":
          throw new Error("blocked_url: internal hosts are not allowed");
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<DownloadsPage />);
    expect(await screen.findByText("broken.tar.gz")).toBeInTheDocument();
    expect(screen.getByText("Single link")).toBeInTheDocument();
    expect(screen.getByText("80%+ warning")).toBeInTheDocument();
    expect(screen.getByText("HTTP 404 from server")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Pause all" }));
    await user.click(screen.getByRole("button", { name: "Resume all" }));
    await user.click(screen.getByRole("button", { name: "Clear finished" }));
    expect(called).toContain("pause_all_downloads");
    expect(called).toContain("resume_all_downloads");
    expect(called).toContain("clear_completed_downloads");

    await user.click(screen.getByRole("button", { name: "Add download" }));
    const dialog = screen.getByRole("dialog");
    await user.type(within(dialog).getByLabelText("Download URL (HTTPS / HTTP)"), "http://169.254.169.254/latest");
    await user.click(within(dialog).getByRole("button", { name: "Check link" }));
    expect(
      await within(dialog).findByText(
        "This link points to a restricted or local network address and cannot be downloaded.",
      ),
    ).toBeInTheDocument();
    expect(within(dialog).queryByText(/internal hosts are not allowed/i)).not.toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: "Details" }));
    expect(within(dialog).getByText(/internal hosts are not allowed/i)).toBeInTheDocument();
  });
});

describe("NM-08.X1b Add-download dialog fixes", () => {
  it("maps backend error codes and video hosts to plain user messages without command names or MIME types", () => {
    const htmlErr = new NativeCommandError(
      "probe_download_url",
      "server returned HTML instead of downloadable content (text/html; charset=utf-8)",
      false,
      "unexpected_html",
      false,
    );

    const ytMapped = mapDownloadDialogError(htmlErr, "https://www.youtube.com/watch?v=abc123");
    expect(ytMapped.headline).toBe("Video websites are not supported in this download manager.");
    expect(ytMapped.canDownloadAnyway).toBe(true);

    const shortYt = mapDownloadDialogError(htmlErr, "https://youtu.be/abc123");
    expect(shortYt.headline).toBe("Video websites are not supported in this download manager.");

    const igMapped = mapDownloadDialogError(htmlErr, "https://www.instagram.com/reel/xyz/");
    expect(igMapped.headline).toBe("Video websites are not supported in this download manager.");

    const htmlMapped = mapDownloadDialogError(htmlErr, "https://example.com/get-installer");
    expect(htmlMapped.headline).toBe(
      "This looks like a web page, not a file. Paste the direct link to the file (for example ending in .zip, .mp4, .exe or .pdf).",
    );
    expect(htmlMapped.headline).not.toMatch(/probe_download_url|text\/html/i);
    expect(htmlMapped.canDownloadAnyway).toBe(true);
    expect(htmlMapped.details).toContain("text/html");

    const auth401 = mapDownloadDialogError(
      new NativeCommandError("probe_download_url", "HTTP 401 from server: unauthorized", false, "http_401", false),
      "https://example.com/private.zip",
    );
    expect(auth401.headline).toBe("This link needs a login or does not allow downloads.");

    const auth403 = mapDownloadDialogError(
      new NativeCommandError("probe_download_url", "HTTP 403 from server: forbidden", false, "http_403", false),
      "https://example.com/forbidden.zip",
    );
    expect(auth403.headline).toBe("This link needs a login or does not allow downloads.");

    const notFound404 = mapDownloadDialogError(
      new NativeCommandError("probe_download_url", "HTTP 404 from server: not found", false, "http_404", false),
      "https://example.com/missing.zip",
    );
    expect(notFound404.headline).toBe("File not found. The link may have expired.");

    const gone410 = mapDownloadDialogError(
      new NativeCommandError("probe_download_url", "HTTP 410 from server: gone", false, "http_error", false),
      "https://example.com/expired.zip",
    );
    expect(gone410.headline).toBe("File not found. The link may have expired.");

    const rate429 = mapDownloadDialogError(
      new NativeCommandError("probe_download_url", "HTTP 429 from server: slow down", false, "http_429", true),
      "https://example.com/rate.zip",
    );
    expect(rate429.headline).toBe("Server is asking to slow down. Try again in a few minutes.");
  });

  it("enforces probe-before-start, clears errors on URL change, supports Download anyway, and collapses Advanced options", async () => {
    resetStores();
    const calls: Array<{ cmd: string; args: unknown }> = [];
    invokeMock.mockImplementation(async (command: string, args?: unknown) => {
      calls.push({ cmd: command, args });
      switch (command) {
        case "list_downloads":
          return [];
        case "get_download_summary":
          return makeSummary({ activeCount: 0, completedCount: 0, totalSpeedBps: 0 });
        case "get_download_settings":
          return SAMPLE_SETTINGS;
        case "list_network_interfaces":
          return [];
        case "probe_download_url": {
          const payload = (args ?? {}) as { url?: string; allowHtml?: boolean };
          if (!payload.allowHtml && payload.url?.includes("/web-landing")) {
            throw new NativeCommandError(
              "probe_download_url",
              "server returned HTML instead of downloadable content (text/html; charset=utf-8)",
              false,
              "unexpected_html",
              false,
            );
          }
          return {
            urlRedacted: payload.url ?? "https://cdn.example.com/file.bin",
            finalUrlRedacted: "https://mirror.cdn.example.com/mislabeled.bin",
            fileName: "mislabeled.bin",
            fileExt: "bin",
            contentLength: 1024 * 1024,
            rangeSupported: false,
            etag: null,
            lastModified: null,
            contentType: "text/html; charset=utf-8",
            estimatedSegments: 1,
            requiresOver1gbConfirm: false,
          };
        }
        case "add_download":
          return ACTIVE_DOWNLOAD;
        default:
          return null;
      }
    });

    const user = userEvent.setup();
    render(<DownloadsPage />);

    const addBtns = await screen.findAllByRole("button", { name: "Add download" });
    await user.click(addBtns[0]);
    const dialog = screen.getByRole("dialog");

    // Advanced options collapsed by default; Start download disabled before Check link succeeds
    const startBtn = within(dialog).getByRole("button", { name: "Start download" });
    expect(startBtn).toBeDisabled();
    expect(within(dialog).queryByLabelText("Parallel parts per connection")).not.toBeInTheDocument();
    expect(within(dialog).queryByLabelText("Expected SHA-256 checksum (optional)")).not.toBeInTheDocument();

    // Expand Advanced options shows those two inputs
    await user.click(within(dialog).getByRole("button", { name: /Advanced options/i }));
    expect(within(dialog).getByLabelText("Parallel parts per connection")).toBeInTheDocument();
    expect(within(dialog).getByLabelText("Expected SHA-256 checksum (optional)")).toBeInTheDocument();

    // Video URL -> friendly message + Download anyway override option; Start disabled until confirmed
    const urlInput = within(dialog).getByLabelText("Download URL (HTTPS / HTTP)");
    await user.type(urlInput, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    await user.click(within(dialog).getByRole("button", { name: "Check link" }));
    expect(
      await within(dialog).findByText("Video websites are not supported in this download manager."),
    ).toBeInTheDocument();
    expect(within(dialog).getAllByRole("alert")).toHaveLength(1);
    expect(within(dialog).getByRole("button", { name: "Download anyway" })).toBeInTheDocument();
    expect(startBtn).toBeDisabled();

    // Clicking Download anyway on a video site probes with allowHtml: true and enables Start download
    await user.click(within(dialog).getByRole("button", { name: "Download anyway" }));
    expect(await within(dialog).findByText("Fast download: not supported (one connection)")).toBeInTheDocument();
    expect(startBtn).toBeEnabled();

    // Editing URL clears probe and error state immediately and disables Start again
    await user.clear(urlInput);
    expect(within(dialog).queryByRole("alert")).not.toBeInTheDocument();
    expect(startBtn).toBeDisabled();

    // HTML rejection -> friendly message without command/MIME in Simple Mode + Download anyway + Details expander
    await user.type(urlInput, "https://cdn.example.com/web-landing");
    await user.click(within(dialog).getByRole("button", { name: "Check link" }));
    expect(
      await within(dialog).findByText(
        "This looks like a web page, not a file. Paste the direct link to the file (for example ending in .zip, .mp4, .exe or .pdf).",
      ),
    ).toBeInTheDocument();
    expect(within(dialog).queryByText(/probe_download_url/i)).not.toBeInTheDocument();
    expect(within(dialog).queryByText(/text\/html/i)).not.toBeInTheDocument();
    expect(startBtn).toBeDisabled();

    // Expanding Details shows raw detail
    await user.click(within(dialog).getByRole("button", { name: "Details" }));
    expect(within(dialog).getByTestId("download-error-details")).toHaveTextContent("text/html");

    // Clicking Download anyway re-probes with allowHtml: true and enables Start download
    await user.click(within(dialog).getByRole("button", { name: "Download anyway" }));
    expect(await within(dialog).findByText("Fast download: not supported (one connection)")).toBeInTheDocument();
    expect(within(dialog).getByText("Host: mirror.cdn.example.com")).toBeInTheDocument();
    expect(within(dialog).queryByRole("alert")).not.toBeInTheDocument();
    expect(startBtn).toBeEnabled();

    await user.click(startBtn);
    await waitFor(() => {
      const addCall = calls.find((c) => c.cmd === "add_download");
      expect(addCall).toBeDefined();
      expect((addCall?.args as { request?: { allowHtml?: boolean } })?.request?.allowHtml).toBe(true);
    });
  });
});
