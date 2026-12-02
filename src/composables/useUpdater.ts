/** 自动更新状态机:检查 → 下载 → 安装 → 重启。
 *  对应后端 tauri-plugin-updater,更新清单来自 GitHub Release 的 latest.json。
 *  状态放在模块顶层,保证页面切换后弹窗与进度不丢失。 */
import { ref } from "vue";
import { isTauri } from "@tauri-apps/api/core";
import type { DownloadEvent, Update } from "@tauri-apps/plugin-updater";

/** 展示在更新弹窗里的版本信息 */
export interface UpdateInfo {
  /** 服务端最新版本,如 0.2.0 */
  version: string;
  /** 当前运行版本 */
  currentVersion: string;
  /** 更新说明(latest.json 的 notes) */
  notes: string;
  /** 发布时间(RFC 3339),可选 */
  date: string;
}

export const checking = ref(false);
export const available = ref(false);
export const dialogOpen = ref(false);
export const downloading = ref(false);
export const progress = ref(0);
export const error = ref("");
export const info = ref<UpdateInfo | null>(null);

/** 待安装的更新句柄,持有 Rust 侧资源,不用时必须 close */
let pendingUpdate: Update | null = null;
/** 防止并发检查/安装 */
let busy = false;
/** 自动检查每次应用进程只执行一次 */
let autoChecked = false;

/** 释放上一次检查结果占用的 Rust 资源 */
function releasePending(): void {
  if (pendingUpdate) {
    void pendingUpdate.close();
    pendingUpdate = null;
  }
}

/** 检查更新。
 *  @param manual 是否为用户手动触发;手动触发时返回错误文案供 UI 提示。
 *  @returns found 表示是否发现新版本 */
export async function checkForUpdates(
  manual = false,
): Promise<{ found: boolean; error?: string }> {
  if (busy) return { found: false };
  // 浏览器预览(vite dev)没有原生 IPC,直接跳过
  if (!isTauri()) {
    return { found: false, error: manual ? "unsupported" : undefined };
  }

  busy = true;
  checking.value = true;
  error.value = "";
  try {
    const { check } = await import("@tauri-apps/plugin-updater");
    const update = await check();
    if (!update) {
      releasePending();
      available.value = false;
      info.value = null;
      return { found: false };
    }

    releasePending();
    pendingUpdate = update;
    info.value = {
      version: update.version,
      currentVersion: update.currentVersion,
      notes: update.body?.trim() || "",
      date: update.date ?? "",
    };
    available.value = true;
    dialogOpen.value = true;
    return { found: true };
  } catch (e) {
    const message = e instanceof Error ? e.message : String(e);
    error.value = message;
    return { found: false, error: message };
  } finally {
    checking.value = false;
    busy = false;
  }
}

/** 下载并安装更新,完成后重启应用。
 *  Windows 安装器会在 install 阶段自动退出进程,relaunch 负责重新拉起。 */
export async function installUpdate(): Promise<void> {
  if (!pendingUpdate || downloading.value) return;
  downloading.value = true;
  progress.value = 0;
  error.value = "";

  let total = 0;
  let received = 0;
  try {
    await pendingUpdate.downloadAndInstall((event: DownloadEvent) => {
      switch (event.event) {
        case "Started":
          total = event.data.contentLength ?? 0;
          break;
        case "Progress":
          received += event.data.chunkLength;
          // 留 1% 给安装阶段,避免下载完就显示 100% 却还没落盘
          progress.value =
            total > 0 ? Math.min(99, Math.round((received / total) * 100)) : 0;
          break;
        case "Finished":
          progress.value = 99;
          break;
      }
    });
    progress.value = 100;

    const { relaunch } = await import("@tauri-apps/plugin-process");
    await relaunch();
  } catch (e) {
    error.value = e instanceof Error ? e.message : String(e);
    downloading.value = false;
    throw e;
  }
}

/** 启动后延迟静默检查一次,避免抢占首屏扫描交互 */
export function autoCheckOnce(delayMs = 1500): void {
  if (autoChecked) return;
  autoChecked = true;
  window.setTimeout(() => {
    void checkForUpdates(false);
  }, delayMs);
}
