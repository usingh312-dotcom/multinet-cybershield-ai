import { create } from "zustand";
import {
  addDownload,
  cancelDownload,
  clearCompletedDownloads,
  getDownloadDetail,
  getDownloadSettings,
  getDownloadSummary,
  listDownloads,
  pauseAllDownloads,
  pauseDownload,
  resumeAllDownloads,
  resumeDownload,
  retryDownload,
  setDownloadLinkPolicy,
  setDownloadSpeedLimit,
  updateDownloadSettings,
  verifyDownloadChecksum,
  type AddDownloadRequest,
  type DownloadDetail,
  type DownloadRecord,
  type DownloadSettings,
  type DownloadSummary,
  type LinkPolicy,
  type UpdateDownloadSettingsRequest,
} from "../api";

export type DownloadFilterTab = "all" | "active" | "queued" | "completed" | "failed";

type DownloadsState = {
  downloads: DownloadRecord[];
  summary: DownloadSummary | null;
  settings: DownloadSettings | null;
  detailsById: Record<string, DownloadDetail>;
  filterTab: DownloadFilterTab;
  searchQuery: string;
  loading: boolean;
  error: string | null;
  addModalOpen: boolean;
  prefillUrl: string;
  setFilterTab: (tab: DownloadFilterTab) => void;
  setSearchQuery: (q: string) => void;
  setAddModalOpen: (open: boolean, prefillUrl?: string) => void;
  refreshAll: () => Promise<void>;
  fetchDetail: (id: string) => Promise<void>;
  applyProgressRecord: (rec: DownloadRecord) => void;
  addNewDownload: (req: AddDownloadRequest) => Promise<DownloadRecord>;
  pauseOne: (id: string) => Promise<void>;
  resumeOne: (id: string) => Promise<void>;
  cancelOne: (id: string, deletePartial?: boolean) => Promise<void>;
  retryOne: (id: string) => Promise<void>;
  pauseAll: () => Promise<void>;
  resumeAll: () => Promise<void>;
  clearCompleted: () => Promise<void>;
  setSpeedLimit: (id: string, bytesPerSec: number) => Promise<void>;
  setLinkPolicy: (id: string, policy: LinkPolicy) => Promise<void>;
  verifyChecksum: (id: string, expectedSha256?: string) => Promise<void>;
  saveSettings: (patch: UpdateDownloadSettingsRequest) => Promise<DownloadSettings>;
  subscribeNativeEvents: () => Promise<() => void>;
};

export const useDownloadsStore = create<DownloadsState>((set, get) => ({
  downloads: [],
  summary: null,
  settings: null,
  detailsById: {},
  filterTab: "all",
  searchQuery: "",
  loading: false,
  error: null,
  addModalOpen: false,
  prefillUrl: "",

  setFilterTab: (filterTab) => set({ filterTab }),
  setSearchQuery: (searchQuery) => set({ searchQuery }),
  setAddModalOpen: (addModalOpen, prefillUrl = "") =>
    set({ addModalOpen, prefillUrl: prefillUrl ?? "" }),

  refreshAll: async () => {
    set({ loading: true, error: null });
    try {
      const [downloads, summary, settings] = await Promise.all([
        listDownloads(),
        getDownloadSummary(),
        getDownloadSettings().catch(() => get().settings),
      ]);
      set({ downloads, summary, settings: settings ?? get().settings, loading: false });
    } catch (e) {
      set({
        loading: false,
        error: e instanceof Error ? e.message : "Could not load downloads.",
      });
    }
  },

  fetchDetail: async (id: string) => {
    try {
      const detail = await getDownloadDetail(id);
      set((s) => ({
        detailsById: { ...s.detailsById, [id]: detail },
      }));
    } catch {
      // Detail fetch is best-effort.
    }
  },

  applyProgressRecord: (rec: DownloadRecord) => {
    set((s) => {
      const idx = s.downloads.findIndex((d) => d.id === rec.id);
      const next =
        idx >= 0
          ? s.downloads.map((d) => (d.id === rec.id ? rec : d))
          : [rec, ...s.downloads];
      return { downloads: next };
    });
  },

  addNewDownload: async (req: AddDownloadRequest) => {
    const rec = await addDownload(req);
    set((s) => ({
      downloads: [rec, ...s.downloads.filter((d) => d.id !== rec.id)],
      addModalOpen: false,
      prefillUrl: "",
    }));
    void get().refreshAll();
    return rec;
  },

  pauseOne: async (id: string) => {
    const updated = await pauseDownload(id);
    get().applyProgressRecord(updated);
    void get().refreshAll();
  },

  resumeOne: async (id: string) => {
    const updated = await resumeDownload(id);
    get().applyProgressRecord(updated);
    void get().refreshAll();
  },

  cancelOne: async (id: string, deletePartial = false) => {
    const updated = await cancelDownload(id, deletePartial);
    get().applyProgressRecord(updated);
    void get().refreshAll();
  },

  retryOne: async (id: string) => {
    const updated = await retryDownload(id);
    get().applyProgressRecord(updated);
    void get().refreshAll();
  },

  pauseAll: async () => {
    await pauseAllDownloads();
    await get().refreshAll();
  },

  resumeAll: async () => {
    await resumeAllDownloads();
    await get().refreshAll();
  },

  clearCompleted: async () => {
    await clearCompletedDownloads();
    await get().refreshAll();
  },

  setSpeedLimit: async (id: string, bytesPerSec: number) => {
    const updated = await setDownloadSpeedLimit(id, bytesPerSec);
    get().applyProgressRecord(updated);
  },

  setLinkPolicy: async (id: string, policy: LinkPolicy) => {
    const updated = await setDownloadLinkPolicy(id, policy);
    get().applyProgressRecord(updated);
  },

  verifyChecksum: async (id: string, expectedSha256?: string) => {
    await verifyDownloadChecksum(id, expectedSha256);
    await Promise.all([get().refreshAll(), get().fetchDetail(id)]);
  },

  saveSettings: async (patch: UpdateDownloadSettingsRequest) => {
    const updated = await updateDownloadSettings(patch);
    set({ settings: updated });
    return updated;
  },

  subscribeNativeEvents: async () => {
    if (typeof window === "undefined" || !("__TAURI_INTERNALS__" in window)) {
      return () => {};
    }
    try {
      const { listen } = await import("@tauri-apps/api/event");
      const unlisteners = await Promise.all([
        listen<DownloadRecord>("download:added", (ev) => {
          get().applyProgressRecord(ev.payload);
          void getDownloadSummary().then((summary) => set({ summary })).catch(() => {});
        }),
        listen<DownloadRecord>("download:progress", (ev) => {
          get().applyProgressRecord(ev.payload);
          void getDownloadSummary().then((summary) => set({ summary })).catch(() => {});
        }),
        listen<DownloadRecord>("download:completed", (ev) => {
          get().applyProgressRecord(ev.payload);
          void get().refreshAll();
        }),
        listen<DownloadRecord>("download:failed", (ev) => {
          get().applyProgressRecord(ev.payload);
          void get().refreshAll();
        }),
        listen("download:status", () => {
          void get().refreshAll();
        }),
        listen("download:budget-warning", () => {
          void get().refreshAll();
        }),
        listen("download:adapter-changed", () => {
          void get().refreshAll();
        }),
        listen("download:recovered", () => {
          void get().refreshAll();
        }),
      ]);
      return () => {
        for (const unlisten of unlisteners) {
          unlisten();
        }
      };
    } catch {
      return () => {};
    }
  },
}));

export function resetDownloadsStore() {
  useDownloadsStore.setState({
    downloads: [],
    summary: null,
    settings: null,
    detailsById: {},
    filterTab: "all",
    searchQuery: "",
    loading: false,
    error: null,
    addModalOpen: false,
    prefillUrl: "",
  });
}
