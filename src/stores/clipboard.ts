import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { create } from "zustand";
import { cancelPendingFocusRestore } from "@/hooks/useInputFocus";
import { LOGICAL_TYPE_BACKEND_MAP } from "@/lib/constants";
import { getLogicalContentType } from "@/lib/format";
import { logError } from "@/lib/logger";
import { useUISettings } from "@/stores/ui-settings";

export interface ClipboardItem {
  id: number;
  content_type: "text" | "image" | "html" | "rtf" | "files" | "video" | "url";
  text_content: string | null;
  html_content: string | null;
  rtf_content: string | null;
  image_path: string | null;
  file_paths: string | null;
  content_hash: string;
  preview: string | null;
  byte_size: number;
  image_width: number | null;
  image_height: number | null;
  is_pinned: boolean;
  is_favorite: boolean;
  sort_order: number;
  created_at: string;
  updated_at: string;
  access_count: number;
  last_accessed_at: string | null;
  char_count: number | null;
  source_app_name: string | null;
  source_app_icon: string | null;
  /** 所有文件是否存在（仅 files 类型，查询时计算） */
  files_valid?: boolean;
}

interface ClipboardState {
  items: ClipboardItem[];
  isLoading: boolean;
  isLoadingMore: boolean;
  hasMore: boolean;
  _nextOffset: number;
  _selectionId: number;
  loadMore: () => Promise<void>;
  searchQuery: string;
  selectedCategory: string | null;
  /** 当前选中的标签 id */
  selectedTagId: number | null;
  /** 当前键盘高亮索引（-1 表示无） */
  activeIndex: number;
  /** 单调计数器，丢弃过期请求 */
  _fetchId: number;
  /** 视图重置计数（滚动到顶部等） */
  _resetToken: number;

  // 操作
  fetchItems: (options?: {
    search?: string;
    content_type?: string;
    limit?: number;
    offset?: number;
  }) => Promise<void>;
  setSearchQuery: (query: string) => void;
  setSelectedCategory: (category: string | null) => void;
  setSelectedTagId: (tagId: number | null) => void;
  setActiveIndex: (index: number) => void;
  togglePin: (id: number) => Promise<void>;
  toggleFavorite: (id: number) => Promise<void>;
  moveItem: (fromId: number, toId: number) => Promise<void>;
  deleteItem: (id: number) => Promise<void>;
  copyToClipboard: (id: number) => Promise<void>;
  pasteContent: (id: number) => Promise<void>;
  pasteAsPlainText: (id: number) => Promise<void>;
  clearHistory: (contentType?: string | null) => Promise<void>;
  refresh: () => Promise<void>;
  /** 重置视图：清除搜索、类型筛选，滚动到顶部，刷新 */
  resetView: () => Promise<void>;
  setupListener: () => Promise<() => void>;

  // 批量选择
  batchMode: boolean;
  selectedIds: Set<number>;
  lastSelectedIndex: number;
  setBatchMode: (enabled: boolean) => void;
  toggleSelect: (id: number, index: number, shiftKey: boolean) => void;
  selectAll: () => Promise<void>;
  deselectAll: () => void;
  batchDelete: () => Promise<void>;
}

async function doPaste(
  id: number,
  command: "paste_content" | "paste_content_as_plain",
) {
  try {
    cancelPendingFocusRestore();
    const { pasteCloseWindow, pasteMoveToTop } = useUISettings.getState();
    await invoke(command, { id, closeWindow: pasteCloseWindow });
    if (pasteMoveToTop) {
      invoke("bump_item_to_top", { id })
        .then(() => useClipboardStore.getState().hasMore ? useClipboardStore.getState().refresh() : moveVisibleItemToTop(id))
        .catch((e) => {
          logError("Failed to bump item to top:", e);
          useClipboardStore.getState().refresh().catch((error) => {
            logError("Failed to refresh after bump item failure:", error);
          });
        });
    }
  } catch (error) {
    logError(`Failed to ${command}:`, error);
  }
}

export const CLIPBOARD_PAGE_SIZE = 200;

const EMPTY_SET: ReadonlySet<number> = new Set<number>();

function asListItem(item: ClipboardItem): ClipboardItem {
  return {
    ...item,
    text_content: null,
    html_content: null,
    rtf_content: null,
  };
}

function matchesCurrentView(item: ClipboardItem, state: ClipboardState): boolean {
  if (state.searchQuery) {
    return false;
  }

  const category = state.selectedCategory;
  const isFavoritesView = category === "__favorites__";
  const isMainView = !isFavoritesView && !state.selectedTagId;
  const { hideFavoritedFromMain } = useUISettings.getState();
  if (state.selectedTagId) {
    return false;
  }
  if (isFavoritesView) {
    return item.is_favorite;
  }
  if (isMainView && hideFavoritedFromMain && item.is_favorite) {
    return false;
  }
  if (!category) {
    return true;
  }

  const logicalMapping = LOGICAL_TYPE_BACKEND_MAP[category];
  if (logicalMapping) {
    return getLogicalContentType(item) === logicalMapping.logicalType;
  }
  return item.content_type === category;
}

export function upsertVisibleClipboardItem(item: ClipboardItem) {
  if (refreshPagedViewIfNeeded()) return;
  useClipboardStore.setState((state) => {
    if (!matchesCurrentView(item, state)) {
      return { items: state.items.filter((existing) => existing.id !== item.id) };
    }

    const nextItem = asListItem(item);
    const withoutItem = state.items.filter((existing) => existing.id !== item.id);
    const firstUnpinnedIndex = withoutItem.findIndex((existing) => !existing.is_pinned);
    const insertIndex = nextItem.is_pinned
      ? 0
      : firstUnpinnedIndex === -1
        ? withoutItem.length
        : firstUnpinnedIndex;
    const nextItems = [...withoutItem];
    nextItems.splice(insertIndex, 0, nextItem);
    return { items: nextItems, activeIndex: -1 };
  });
}

export function removeVisibleClipboardItem(id: number) {
  if (refreshPagedViewIfNeeded()) return;
  useClipboardStore.setState((state) => {
    const nextItems = state.items.filter((item) => item.id !== id);
    return {
      items: nextItems,
      activeIndex: nextItems.length === 0 ? -1 : Math.min(state.activeIndex, nextItems.length - 1),
    };
  });
}

/** 原地更新条目内容（编辑后刷新，不改变位置） */
export function updateVisibleClipboardItem(item: ClipboardItem) {
  if (refreshPagedViewIfNeeded()) return;
  useClipboardStore.setState((state) => {
    const index = state.items.findIndex((existing) => existing.id === item.id);
    if (index === -1) return {};
    const nextItems = [...state.items];
    nextItems[index] = asListItem(item);
    return { items: nextItems };
  });
}

function refreshPagedViewIfNeeded(): boolean {
  const state = useClipboardStore.getState();
  if (!state.hasMore && !state.isLoading && !state.isLoadingMore) return false;
  void state.refresh().catch((error) => logError("Failed to refresh changed clipboard prefix:", error));
  return true;
}

function moveVisibleItemToTop(id: number) {
  useClipboardStore.setState((state) => {
    const index = state.items.findIndex((item) => item.id === id);
    if (index === -1) return {};

    const item = state.items[index];
    const withoutItem = state.items.filter((existing) => existing.id !== id);
    const firstUnpinnedIndex = withoutItem.findIndex((existing) => !existing.is_pinned);
    const insertIndex = item.is_pinned
      ? 0
      : firstUnpinnedIndex === -1
        ? withoutItem.length
        : firstUnpinnedIndex;
    const nextItems = [...withoutItem];
    nextItems.splice(insertIndex, 0, item);
    return { items: nextItems };
  });
}

async function readClipboardPage(
  state: ClipboardState,
  options: { search?: string; content_type?: string; limit?: number; offset?: number },
  cancelled: () => boolean,
) {
  const category = options.content_type ?? state.selectedCategory;
  const favorites = category === "__favorites__";
  const logical = category ? LOGICAL_TYPE_BACKEND_MAP[category] : undefined;
  const main = !favorites && !state.selectedTagId;
  const settings = useUISettings.getState();
  const target = options.limit ?? CLIPBOARD_PAGE_SIZE;
  // A refresh requests the already-loaded prefix in one IPC. Only initial/next-page reads default to 200.
  const batchSize = options.limit ?? CLIPBOARD_PAGE_SIZE;
  let offset = options.offset ?? 0;
  const items: ClipboardItem[] = [];
  let hasMore = true;
  while (items.length < target && hasMore && !cancelled()) {
    const limit = Math.min(batchSize, target - items.length);
    const page = await invoke<ClipboardItem[]>("get_clipboard_items", {
      search: options.search ?? (state.searchQuery || null),
      contentType: favorites ? null : logical ? logical.backendType : category,
      pinnedOnly: false, favoriteOnly: favorites, tagId: state.selectedTagId,
      excludeFavorited: main && settings.hideFavoritedFromMain,
      excludeTagged: main && settings.hideTaggedFromMain,
      limit, offset,
    });
    offset += page.length;
    hasMore = page.length === limit;
    items.push(...(logical ? page.filter((item) => getLogicalContentType(item) === logical.logicalType) : page));
  }
  return { items, hasMore, _nextOffset: offset };
}

export const useClipboardStore = create<ClipboardState>((set, get) => ({
  items: [],
  isLoading: false,
  isLoadingMore: false,
  hasMore: false,
  _nextOffset: 0,
  _selectionId: 0,
  searchQuery: "",
  selectedCategory: null,
  selectedTagId: null,
  activeIndex: -1,
  _fetchId: 0,
  _resetToken: 0,

  fetchItems: async (options = {}) => {
    const state = get();
    const fetchId = state._fetchId + 1;
    set({ isLoading: true, isLoadingMore: false, hasMore: false, _nextOffset: 0, _fetchId: fetchId });
    try {
      const result = await readClipboardPage(state, options, () => get()._fetchId !== fetchId);
      if (get()._fetchId === fetchId) {
        set({ ...result, isLoading: false, activeIndex: -1 });
      }
    } catch (error) {
      if (get()._fetchId === fetchId) {
        logError("Failed to fetch items:", error);
        set({ isLoading: false, hasMore: true });
      }
    }
  },

  loadMore: async () => {
    const state = get();
    if (state.isLoading || state.isLoadingMore || !state.hasMore) return;
    if (state._nextOffset === 0) { await get().fetchItems(); return; }
    const fetchId = state._fetchId;
    set({ isLoadingMore: true });
    try {
      const result = await readClipboardPage(state, { offset: state._nextOffset }, () => get()._fetchId !== fetchId);
      if (get()._fetchId === fetchId) {
        set((current) => {
          const ids = new Set(current.items.map((item) => item.id));
          return { ...result, items: [...current.items, ...result.items.filter((item) => !ids.has(item.id))], isLoadingMore: false };
        });
      }
    } catch (error) {
      if (get()._fetchId === fetchId) {
        logError("Failed to load next clipboard page:", error);
        set({ isLoadingMore: false });
      }
    }
  },

  setSearchQuery: (query: string) => {
    set((state) => ({ searchQuery: query, _fetchId: state._fetchId + 1, isLoading: false, isLoadingMore: false, hasMore: false }));
    // 仅更新查询状态，防抖在 App.tsx 中处理
  },

  setSelectedCategory: (category: string | null) => {
    set({ selectedCategory: category, batchMode: false, selectedIds: EMPTY_SET as Set<number>, lastSelectedIndex: -1 });
    get().fetchItems();
  },

  setSelectedTagId: (tagId: number | null) => {
    set({ selectedTagId: tagId, batchMode: false, selectedIds: EMPTY_SET as Set<number>, lastSelectedIndex: -1 });
    get().fetchItems();
  },

  setActiveIndex: (index: number) => {
    set({ activeIndex: index });
  },

  togglePin: async (id: number) => {
    try {
      await invoke<boolean>("toggle_pin", { id });
      // 刷新以获取正确排序（置顶优先）
      await get().refresh();
    } catch (error) {
      logError("Failed to toggle pin:", error);
    }
  },

  toggleFavorite: async (id: number) => {
    try {
      const newState = await invoke<boolean>("toggle_favorite", { id });
      // 在收藏视图中取消收藏时，需要刷新列表以移除该条目
      // 在主页视图中收藏且开启了"收藏后从主页隐藏"时，也需要刷新
      const isFavoritesView = get().selectedCategory === "__favorites__";
      const shouldRemove =
        (!newState && isFavoritesView) ||
        (newState && !isFavoritesView && !get().selectedTagId && useUISettings.getState().hideFavoritedFromMain);
      if (shouldRemove) {
        await get().refresh();
      } else {
        set((state) => ({
          items: state.items.map((item) =>
            item.id === id ? { ...item, is_favorite: newState } : item
          ),
        }));
      }
    } catch (error) {
      logError("Failed to toggle favorite:", error);
    }
  },

  moveItem: async (fromId: number, toId: number) => {
    try {
      await invoke("move_clipboard_item", { fromId, toId });
      // 刷新以获取更新后的顺序
      await get().refresh();
    } catch (error) {
      logError("Failed to move item:", error);
    }
  },

  deleteItem: async (id: number) => {
    try {
      await invoke("delete_clipboard_item", { id });
      await get().refresh();
    } catch (error) {
      logError("Failed to delete item:", error);
    }
  },

  copyToClipboard: async (id: number) => {
    try {
      await invoke("copy_to_clipboard", { id });
    } catch (error) {
      logError("Failed to copy to clipboard:", error);
    }
  },

  pasteContent: async (id: number) => {
    await doPaste(id, "paste_content");
  },

  pasteAsPlainText: async (id: number) => {
    await doPaste(id, "paste_content_as_plain");
  },

  clearHistory: async (contentType = null) => {
    try {
      await invoke<number>("clear_history", {
        contentType,
      });
      await get().refresh();
    } catch (error) {
      logError("Failed to clear history:", error);
    }
  },

  refresh: async () => {
    await get().fetchItems({ limit: Math.max(CLIPBOARD_PAGE_SIZE, get().items.length) });
  },

  resetView: async () => {
    // 仅重置搜索和类型筛选，保留标签选择
    set((state) => ({
      searchQuery: "",
      selectedCategory: null,
      batchMode: false,
      selectedIds: EMPTY_SET as Set<number>,
      lastSelectedIndex: -1,
      _resetToken: state._resetToken + 1,
    }));
    await get().fetchItems({ search: "" });
  },

  setupListener: async () => {
    const unlisten = await listen<number | null>("clipboard-updated", async (event) => {
      const id = event.payload;
      const { hideTaggedFromMain } = useUISettings.getState();
      const state = get();
      const isFavoritesView = state.selectedCategory === "__favorites__";
      const isMainView = !isFavoritesView && !state.selectedTagId;
      if (state.hasMore || state.isLoadingMore || state.isLoading || !id || state.searchQuery || state.selectedTagId || (isMainView && hideTaggedFromMain)) {
        await get().refresh();
        return;
      }

      try {
        const item = await invoke<ClipboardItem | null>("get_clipboard_item", { id });
        if (item) {
          upsertVisibleClipboardItem(item);
        } else {
          await get().refresh();
        }
      } catch (error) {
        logError("Failed to fetch updated clipboard item:", error);
        await get().refresh();
      }
    });

    const unlistenMedia = await listen<void>("webdav-media-ready", async () => {
      await get().refresh();
    });

    // 编辑器保存后的原地更新（不改变条目位置）
    const unlistenEdit = await listen<number>("clipboard-item-edited", async (event) => {
      const id = event.payload;
      if (!id) return;
      try {
        if (get().hasMore || get().isLoadingMore || get().searchQuery) { await get().refresh(); return; }
        const item = await invoke<ClipboardItem | null>("get_clipboard_item", { id });
        if (item) {
          updateVisibleClipboardItem(item);
        } else {
          // 条目被删除（内容清空时）
          removeVisibleClipboardItem(id);
        }
      } catch (error) {
        logError("Failed to fetch edited clipboard item:", error);
        await get().refresh();
      }
    });

    return () => { unlisten(); unlistenEdit(); unlistenMedia(); };
  },

  // 批量选择
  batchMode: false,
  selectedIds: new Set<number>(),
  lastSelectedIndex: -1,

  setBatchMode: (enabled) => {
    set((state) => ({ batchMode: enabled, selectedIds: EMPTY_SET as Set<number>, lastSelectedIndex: -1, _selectionId: state._selectionId + 1 }));
  },

  toggleSelect: (id, index, shiftKey) => {
    const { selectedIds, lastSelectedIndex, items } = get();
    const next = new Set(selectedIds);

    if (shiftKey && lastSelectedIndex >= 0) {
      const from = Math.min(lastSelectedIndex, index);
      const to = Math.max(lastSelectedIndex, index);
      for (let i = from; i <= to; i++) {
        if (items[i]) next.add(items[i].id);
      }
    } else {
      if (next.has(id)) next.delete(id);
      else next.add(id);
    }
    set((state) => ({ selectedIds: next, lastSelectedIndex: index, _selectionId: state._selectionId + 1 }));
  },

  selectAll: async () => {
    const state = get();
    const fetchId = state._fetchId + 1;
    const selectionId = state._selectionId + 1;
    set({ isLoading: true, isLoadingMore: false, _fetchId: fetchId, _selectionId: selectionId });
    try {
      // Explicit select-all is the only operation that intentionally loads the entire view.
      const result = await readClipboardPage(state, { limit: Number.MAX_SAFE_INTEGER }, () => get()._fetchId !== fetchId);
      if (get()._fetchId === fetchId) set((current) => ({
        ...result,
        selectedIds: current._selectionId === selectionId ? new Set(result.items.map((item) => item.id)) : current.selectedIds,
        isLoading: false,
      }));
    } catch (error) {
      if (get()._fetchId === fetchId) set({ isLoading: false });
      logError("Failed to select all clipboard items:", error);
    }
  },

  deselectAll: () => {
    set((state) => ({ selectedIds: EMPTY_SET as Set<number>, _selectionId: state._selectionId + 1 }));
  },

  batchDelete: async () => {
    const { selectedIds } = get();
    if (selectedIds.size === 0) return;
    try {
      const ids = Array.from(selectedIds);
      await invoke("batch_delete_clipboard_items", { ids });
      await get().refresh();
      const deletedIds = new Set(ids);
      set((state) => ({
        items: state.items.filter((item) => !deletedIds.has(item.id)),
        selectedIds: EMPTY_SET as Set<number>,
        batchMode: false,
        lastSelectedIndex: -1,
      }));
    } catch (error) {
      logError("Failed to batch delete:", error);
    }
  },
}));

