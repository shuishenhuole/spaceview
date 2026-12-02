<script setup lang="ts">
/** SpaceView 主界面编排层。
 *
 * 与旧版 egui 的 app.rs 保持同一分层原则:
 *  - 扫描会话状态(阶段/进度/结果/勾选/删除任务)在 scanSession 模块级单例,
 *    切换路由不影响后台扫描,回到本页原地恢复;
 *  - 这里只持有页面本地 UI 状态(下钻/过滤/排序/焦点)并消费会话状态;
 *  - 子组件只负责渲染并上报动作,行为统一在此执行;
 *  - Rust 侧通过 scan://* / delete://* 事件推送进度与结果,这里只消费不阻塞;
 *  - 偏好(主题/语言/动效)用 localStorage 持久化,替代旧版 eframe Storage。 */
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { open as openFolderDialog } from "@tauri-apps/plugin-dialog";
import { openPath, revealItemInDir } from "@tauri-apps/plugin-opener";
import { gsap } from "gsap";

import { api } from "@/api";
import logoUrl from "@/assets/logo.png";
import { enterPanel, enterStagger } from "@/lib/motion";
import ScanLoading from "@/components/ScanLoading.vue";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { t, toggleLang } from "@/i18n";
import {
  dark,
  reduceMotion,
} from "@/composables/usePreferences";
import {
  // 扫描会话单例:跨路由存活,切换页面后台继续扫描
  cancelDelete,
  cancelScan,
  deletedSet,
  deleting,
  ensureScanEvents,
  error,
  epoch,
  paused,
  performDelete,
  phase,
  progress,
  result,
  selected,
  startScan as startSessionScan,
  togglePause,
} from "@/composables/scanSession";
import { setMessage } from "@/composables/useToast";
import type { FileHit, RowAction, SortBy, TabKey } from "@/types";

import ConfirmDelete from "@/components/ConfirmDelete.vue";
import DirectoryTree from "@/components/DirectoryTree.vue";
import ExtensionStats from "@/components/ExtensionStats.vue";
import FilterBar from "@/components/FilterBar.vue";
import StatusBar from "@/components/StatusBar.vue";
import Toolbar from "@/components/Toolbar.vue";
import TopFiles from "@/components/TopFiles.vue";
import TreemapView from "@/components/TreemapView.vue";

const RENDER_LIMIT = 1000;
const ROOT = 0;

// ---------- 页面本地状态 ----------
const drives = ref<string[]>([]);
const driveValue = ref("0");
const customPath = ref<string | null>(null);
const targetPath = computed(
  () => customPath.value ?? drives.value[Number(driveValue.value)] ?? drives.value[0] ?? "/",
);

/** 默认直接展示 Treemap(扫描中也能实时看到空间分布) */
const tab = ref<TabKey>("treemap");
const sortBy = ref<SortBy>("size");
const drill = ref<number[]>([ROOT]);
const focusRow = ref<number | null>(null);
const filterText = ref("");
const minBytes = ref(0);
const confirmOpen = ref(false);

/** 根容器引用:GSAP context 的作用域,卸载时统一 revert */
const shellRef = ref<HTMLElement | null>(null);

// ---------- 派生数据 ----------
/** 一次遍历同时算出"匹配总数"与"可渲染行":
 *  原来 visibleFiles / matchedCount 各自 filter 一遍 topFiles,
 *  每次快照都要对上万条路径做两轮小写匹配。 */
const fileView = computed<{ rows: FileHit[]; matched: number }>(() => {
  const res = result.value;
  if (!res) return { rows: [], matched: 0 };
  const needle = filterText.value.trim().toLowerCase();
  const deleted = deletedSet.value;
  const matched: FileHit[] = [];
  for (const h of res.topFiles) {
    if (deleted.has(h.path) || h.size < minBytes.value) continue;
    if (needle && !h.path.toLowerCase().includes(needle)) continue;
    matched.push(h);
  }
  // 后端已按大小降序;仅按名称排序时需要全量重排,保持原有的"名字最靠前 1000 条"语义
  if (sortBy.value === "name") matched.sort((a, b) => a.path.localeCompare(b.path));
  return { rows: matched.slice(0, RENDER_LIMIT), matched: matched.length };
});
const visibleFiles = computed<FileHit[]>(() => fileView.value.rows);
const matchedCount = computed(() => fileView.value.matched);

// ---------- 行为 ----------
/** 页面级入口:重置本地 UI(下钻栈/焦点/确认框)后委托会话层开始扫描 */
async function handleStartScan(): Promise<void> {
  if (deleting.value) {
    setMessage(t("toast.blockedByDelete"));
    return;
  }
  drill.value = [ROOT];
  focusRow.value = null;
  confirmOpen.value = false;
  await startSessionScan(targetPath.value);
}

/** 确认删除:收起对话框后委托会话层执行 */
function handlePerformDelete(): void {
  confirmOpen.value = false;
  // 扫描进行中也允许删除(文件已列出即可清理),仅删除任务不能并发
  if (phase.value !== "done" && phase.value !== "scanning") return;
  void performDelete(selected.value);
}

async function browse(): Promise<void> {
  if (phase.value === "scanning" || deleting.value) return;
  try {
    const picked = await openFolderDialog({ directory: true, multiple: false });
    if (typeof picked === "string") customPath.value = picked;
  } catch (e) {
    setMessage(String(e));
  }
}

const toggleTheme = (): void => {
  dark.value = !dark.value;
};

const toggleMotion = (): void => {
  reduceMotion.value = !reduceMotion.value;
  setMessage(reduceMotion.value ? t("toast.motionOff") : t("toast.motionOn"));
};

async function handleRowAction(action: RowAction): Promise<void> {
  if (action.type === "copy") {
    try {
      // 优先走 Tauri 剪贴板插件;权限异常时回退到 WebView 的 Clipboard API
      try {
        await writeText(action.path);
      } catch {
        await navigator.clipboard.writeText(action.path);
      }
      setMessage(t("toast.copied", action.path));
    } catch (e) {
      setMessage(String(e));
    }
    return;
  }
  if (action.type === "reveal") {
    try {
      // 目录打开自身,文件在所在目录中选中
      if (action.isDir) await openPath(action.path);
      else await revealItemInDir(action.path);
    } catch (e) {
      setMessage(t("toast.revealFailed", String(e)));
    }
    return;
  }
  // 删除:复用"勾选 → 确认对话框 → performDelete"流程
  if (deleting.value || phase.value === "scanning") {
    setMessage(deleting.value ? t("toast.blockedByDelete") : t("toast.blockedByScan"));
    return;
  }
  if (phase.value !== "done") return;
  if (!(selected.value.length > 1 && selected.value.includes(action.path))) {
    selected.value = [action.path];
  }
  confirmOpen.value = true;
}

/** 沿 parent 链重建下钻栈,把 Treemap 定位到指定目录并切换 Tab */
function navigateTreemap(idx: number): void {
  const r = result.value;
  if (!r) return;
  const stack: number[] = [];
  let cur = idx;
  let guard = 0;
  while (cur >= 0 && guard++ < r.tree.nodes.length) {
    stack.push(cur);
    const p = r.tree.nodes[cur].parent;
    if (p === null) break;
    cur = p;
  }
  stack.reverse();
  drill.value = stack.length ? stack : [ROOT];
  tab.value = "treemap";
}

function drillInto(idx: number): void {
  drill.value = [...drill.value, idx];
}

function backTo(level: number): void {
  drill.value = drill.value.slice(0, Math.max(1, level + 1));
}

function toggleOne(path: string): void {
  const set = new Set(selected.value);
  if (set.has(path)) set.delete(path);
  else set.add(path);
  selected.value = [...set];
}

// ---------- 键盘快捷键 ----------
function onKeydown(e: KeyboardEvent): void {
  const el = e.target as HTMLElement | null;
  // 输入框获得焦点时不拦截导航键
  if (
    el &&
    (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.isContentEditable)
  ) {
    return;
  }
  if (e.key === "Delete") {
    if (selected.value.length && phase.value === "done" && !deleting.value) {
      e.preventDefault();
      confirmOpen.value = true;
    }
    return;
  }
  if (tab.value === "treemap" && e.key === "Backspace" && drill.value.length > 1) {
    e.preventDefault();
    drill.value = drill.value.slice(0, -1);
    return;
  }
  if (tab.value !== "files" || !visibleFiles.value.length) return;

  const rows = visibleFiles.value;
  if (e.key === "ArrowDown") {
    e.preventDefault();
    focusRow.value = focusRow.value === null ? 0 : Math.min(rows.length - 1, focusRow.value + 1);
  } else if (e.key === "ArrowUp") {
    e.preventDefault();
    focusRow.value = focusRow.value === null ? 0 : Math.max(0, focusRow.value - 1);
  } else if (e.key === " " || e.code === "Space") {
    e.preventDefault();
    if (focusRow.value !== null && rows[focusRow.value]) toggleOne(rows[focusRow.value].path);
  } else if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a") {
    e.preventDefault();
    const allSelected = rows.every((h) => selected.value.includes(h.path));
    if (allSelected) {
      selected.value = selected.value.filter((p) => !rows.some((h) => h.path === p));
    } else {
      const set = new Set(selected.value);
      for (const h of rows) set.add(h.path);
      selected.value = [...set];
    }
  }
}

// ---------- 动效 ----------
let animContext: ReturnType<typeof gsap.context> | null = null;

/** 结果从"无"到"有"的瞬间:左右面板依次淡入(与页面切换同一套动效参数) */
watch(result, async (next, prev) => {
  if (!next || prev) return;
  await nextTick();
  enterPanel(shellRef.value?.querySelectorAll("[data-result-panel]") ?? null, {
    stagger: 0.07,
  });
});

// ---------- 生命周期 ----------
onMounted(async () => {
  try {
    drives.value = await api.listDrives();
  } catch {
    drives.value = [];
  }
  // 默认选中系统盘,找不到则取第一个
  const idx = drives.value.findIndex((d) => d.toUpperCase().startsWith("C:"));
  driveValue.value = String(idx >= 0 ? idx : 0);
  // 绑定后端事件(App 生命周期内只绑一次、不随路由卸载):
  // 扫描/删除事件持续写入 scanSession 单例,离开页面后台照常推进
  await ensureScanEvents();
  window.addEventListener("keydown", onKeydown);
  // 窗口完全就绪后再下发一次,确保 DWM 属性在标题栏可见后生效
  void api.setTitlebarTheme(dark.value).catch(() => {});

  // 首屏:工具栏 / 主面板 / 状态栏依次入场
  await nextTick();
  animContext = gsap.context(() => {
    enterStagger(shellRef.value?.querySelectorAll("[data-enter]") ?? null, {
      stagger: 0.09,
      y: 16,
      duration: 0.55,
    });
  }, shellRef.value ?? undefined);
});

onBeforeUnmount(() => {
  // 注意:这里不取消扫描、不解绑事件 —— 扫描会话是模块级单例,
  // 切到电脑清理页时磁盘分析继续在后台进行,回来原地恢复进度与结果。
  window.removeEventListener("keydown", onKeydown);
  animContext?.revert();
});
</script>

<template>
  <div ref="shellRef" class="flex min-h-0 flex-1 flex-col">
      <Toolbar
        data-enter
        :drives="drives"
        :drive-value="driveValue"
        :custom-path="customPath"
        :target-path="targetPath"
        :phase="phase"
        :paused="paused"
        :deleting="deleting !== null"
        :dark="dark"
        :reduce-motion="reduceMotion"
        @select-drive="driveValue = $event"
        @browse="browse"
        @start="handleStartScan"
        @cancel="cancelScan"
        @toggle-pause="togglePause"
        @toggle-theme="toggleTheme"
        @toggle-motion="toggleMotion"
        @toggle-lang="toggleLang"
      />

      <FilterBar
        v-if="result"
        data-enter
        class="mx-3 mt-2"
        :filter-text="filterText"
        :min-bytes="minBytes"
        @update:filter-text="filterText = $event"
        @update:min-bytes="minBytes = $event"
      />

      <div class="mx-3 mt-2 mb-2 flex min-h-0 flex-1 gap-3">
        <!-- 左侧:目录树(有结果时显示,单击联动 Treemap) -->
        <aside
          v-if="result"
          data-result-panel
          class="panel flex w-[330px] shrink-0 flex-col overflow-hidden"
        >
          <DirectoryTree
            :tree="result.tree"
            :needle="filterText"
            :min-bytes="minBytes"
            @navigate="navigateTreemap"
            @action="handleRowAction"
          />
        </aside>

        <!-- 中央:三大视图 -->
        <main
          data-enter
          data-result-panel
          class="panel relative flex min-w-0 flex-1 flex-col overflow-hidden"
        >
          <div
            v-if="!result && phase !== 'scanning'"
            class="flex flex-1 flex-col items-center justify-center gap-3 text-center"
          >
            <img :src="logoUrl" alt="SpaceView" class="size-16 rounded-2xl shadow-lg" />
            <h2 class="text-lg font-semibold tracking-tight">SpaceView</h2>
            <p class="max-w-sm text-sm text-muted-foreground">{{ t("idle.hint") }}</p>
          </div>
          <ScanLoading
            v-else-if="!result && phase === 'scanning'"
            class="flex-1"
            :dirs="progress.dirs"
            :files="progress.files"
            :bytes="progress.bytes"
            :cur="progress.cur"
          />

          <div v-if="phase === 'scanning' && result" class="scan-progress shrink-0" />

          <Tabs v-if="result" v-model="tab" class="flex min-h-0 flex-1 flex-col p-3">
            <div class="flex shrink-0 items-center gap-3">
              <span
                v-if="phase === 'scanning'"
                class="refresh-pulse hidden items-center gap-1.5 text-[11px] text-muted-foreground sm:inline-flex"
                :title="t('scanning.live')"
              >
                <span class="refresh-dot"></span>
                {{ t("loading.refresh") }}
              </span>
              <TabsList>
                <TabsTrigger value="files">{{ t("tabs.files") }}</TabsTrigger>
                <TabsTrigger value="extensions">{{ t("tabs.ext") }}</TabsTrigger>
                <TabsTrigger value="treemap">{{ t("tabs.treemap") }}</TabsTrigger>
              </TabsList>
            </div>

            <TabsContent value="files" data-tab-panel class="mt-2 min-h-0 flex-1">
              <TopFiles
                :rows="visibleFiles"
                :matched="matchedCount"
                :render-limit="RENDER_LIMIT"
                :sort-by="sortBy"
                :selected="selected"
                :focus-row="focusRow"
                @update:sort-by="sortBy = $event"
                @update:selected="selected = $event"
                @update:focus-row="focusRow = $event"
                @action="handleRowAction"
                @request-delete="confirmOpen = true"
              />
            </TabsContent>

            <TabsContent value="extensions" data-tab-panel class="mt-2 min-h-0 flex-1">
              <ExtensionStats :result="result" />
            </TabsContent>

            <TabsContent value="treemap" data-tab-panel class="mt-2 min-h-0 flex-1">
              <TreemapView
                :tree="result.tree"
                :drill="drill"
                :epoch="epoch"
                :dark="dark"
                @drill="drillInto"
                @back="backTo"
                @action="handleRowAction"
              />
            </TabsContent>
          </Tabs>
        </main>
      </div>

      <StatusBar
        data-enter
        class="mx-3 mb-3"
        :phase="phase"
        :paused="paused"
        :progress="progress"
        :result="result"
        :error="error"
        :deleting="deleting"
        @cancel-delete="cancelDelete"
      />

      <ConfirmDelete
        :open="confirmOpen"
        :paths="selected"
        @update:open="confirmOpen = $event"
        @confirm="handlePerformDelete"
      />
    </div>
</template>
