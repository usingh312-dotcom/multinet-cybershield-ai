import { NativeCommandError } from "../api";

export type MappedDownloadError = {
  headline: string;
  details: string;
  canDownloadAnyway: boolean;
  category:
    | "video_site"
    | "html_page"
    | "auth"
    | "not_found"
    | "rate_limited"
    | "blocked_url"
    | "invalid_url"
    | "redirects"
    | "budget"
    | "confirmation"
    | "destination"
    | "disk_space"
    | "other";
};

const VIDEO_STREAMING_DOMAINS = [
  "youtube.com",
  "youtu.be",
  "instagram.com",
  "tiktok.com",
  "vimeo.com",
  "twitch.tv",
  "dailymotion.com",
  "netflix.com",
  "primevideo.com",
  "hotstar.com",
  "jiocinema.com",
  "sonyliv.com",
  "bilibili.com",
  "rumble.com",
  "fb.watch",
];

function parseSafeUrl(rawUrl: string): URL | null {
  const trimmed = rawUrl.trim();
  if (!trimmed) return null;
  try {
    return new URL(trimmed);
  } catch {
    return null;
  }
}

export function extractUrlHost(rawUrl: string): string {
  const parsed = parseSafeUrl(rawUrl);
  if (!parsed) return rawUrl.trim();
  return parsed.hostname.toLowerCase();
}

export function isVideoStreamingHost(rawUrl: string): boolean {
  const parsed = parseSafeUrl(rawUrl);
  if (!parsed) return false;
  const host = parsed.hostname.toLowerCase();
  return VIDEO_STREAMING_DOMAINS.some(
    (domain) => host === domain || host.endsWith(`.${domain}`),
  );
}

function extractCodeAndDetail(error: unknown): { code: string | null; rawDetail: string; searchText: string } {
  if (error instanceof NativeCommandError) {
    const code = typeof error.code === "string" ? error.code.toLowerCase() : null;
    const reason = error.reason || error.message;
    return {
      code,
      rawDetail: code ? `${code}: ${reason}` : reason,
      searchText: `${code ?? ""} ${reason} ${error.message}`.toLowerCase(),
    };
  }
  if (error instanceof Error) {
    const msg = error.message;
    const prefixMatch = /^([a-z0-9_]+)\s*:/i.exec(msg.trim());
    return {
      code: prefixMatch ? prefixMatch[1].toLowerCase() : null,
      rawDetail: msg,
      searchText: msg.toLowerCase(),
    };
  }
  const str = String(error ?? "Unknown error");
  return {
    code: null,
    rawDetail: str,
    searchText: str.toLowerCase(),
  };
}

export function mapDownloadDialogError(error: unknown, rawUrl: string): MappedDownloadError {
  const { code, rawDetail, searchText } = extractCodeAndDetail(error);

  if (
    isVideoStreamingHost(rawUrl) &&
    (code === null || code === "unexpected_html" || searchText.includes("unsupported video host"))
  ) {
    return {
      headline: "Video websites are not supported in this download manager.",
      details: rawDetail,
      canDownloadAnyway: true,
      category: "video_site",
    };
  }

  if (
    code === "unexpected_html" ||
    searchText.includes("unexpected_html") ||
    searchText.includes("returned html") ||
    searchText.includes("text/html") ||
    searchText.includes("application/xhtml+xml")
  ) {
    return {
      headline:
        "This looks like a web page, not a file. Paste the direct link to the file (for example ending in .zip, .mp4, .exe or .pdf).",
      details: rawDetail,
      canDownloadAnyway: true,
      category: "html_page",
    };
  }

  if (
    code === "http_401" ||
    code === "http_403" ||
    /\b401\b/.test(searchText) ||
    /\b403\b/.test(searchText)
  ) {
    return {
      headline: "This link needs a login or does not allow downloads.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "auth",
    };
  }

  if (
    code === "http_404" ||
    code === "http_410" ||
    /\b404\b/.test(searchText) ||
    /\b410\b/.test(searchText)
  ) {
    return {
      headline: "File not found. The link may have expired.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "not_found",
    };
  }

  if (code === "http_429" || /\b429\b/.test(searchText)) {
    return {
      headline: "Server is asking to slow down. Try again in a few minutes.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "rate_limited",
    };
  }

  if (code === "blocked_url" || searchText.includes("blocked_url")) {
    return {
      headline: "This link points to a restricted or local network address and cannot be downloaded.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "blocked_url",
    };
  }

  if (code === "invalid_url" || searchText.includes("invalid_url") || searchText.includes("malformed url")) {
    return {
      headline: "Please enter a valid web address starting with http:// or https://.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "invalid_url",
    };
  }

  if (code === "too_many_redirects" || searchText.includes("too_many_redirects")) {
    return {
      headline: "This link redirected too many times and could not be reached.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "redirects",
    };
  }

  if (code === "budget_exhausted" || searchText.includes("budget_exhausted")) {
    return {
      headline: "Your daily phone data limit has been reached. Switch to Wi-Fi only or raise your limit.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "budget",
    };
  }

  if (code === "confirmation_required" || searchText.includes("confirmation_required")) {
    return {
      headline: "Please confirm using mobile data for files over 1 GB before starting.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "confirmation",
    };
  }

  if (code === "destination_invalid" || searchText.includes("destination_invalid")) {
    return {
      headline: "The selected save folder cannot be accessed. Choose another folder.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "destination",
    };
  }

  if (code === "disk_space_insufficient" || searchText.includes("disk_space_insufficient")) {
    return {
      headline: "There is not enough free disk space in the save folder.",
      details: rawDetail,
      canDownloadAnyway: false,
      category: "disk_space",
    };
  }

  return {
    headline: "Could not check or start this download. Check your internet connection and link, then try again.",
    details: rawDetail,
    canDownloadAnyway: false,
    category: "other",
  };
}
