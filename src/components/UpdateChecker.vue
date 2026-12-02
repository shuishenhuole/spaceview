<script setup lang="ts">
/** 顶栏更新入口:启动后静默检查,发现新版本时标题栏出现小圆点并弹窗提示。
 *  同时支持手动检查;下载与安装进度在弹窗内实时展示。 */
import { onMounted } from "vue";
import { DownloadIcon, LoaderCircleIcon, RefreshCwIcon } from "@lucide/vue";

import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Progress as ProgressBar } from "@/components/ui/progress";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { setMessage } from "@/composables/useToast";
import {
  autoCheckOnce,
  available,
  checkForUpdates,
  checking,
  dialogOpen,
  downloading,
  error,
  info,
  installUpdate,
  progress,
} from "@/composables/useUpdater";
import { t } from "@/i18n";

onMounted(() => autoCheckOnce());

/** 手动检查:区分"已是最新"与"检查失败"两种反馈 */
async function onCheck(): Promise<void> {
  const result = await checkForUpdates(true);
  if (result.error) {
    setMessage(
      result.error === "unsupported"
        ? t("update.unsupported")
        : t("update.failed", result.error),
    );
  } else if (!result.found) {
    setMessage(t("update.upToDate"));
  }
}

/** 安装失败时保持弹窗打开,让用户可以重试或稍后再说 */
async function onInstall(): Promise<void> {
  try {
    await installUpdate();
  } catch {
    setMessage(t("update.installFailed", error.value));
  }
}
</script>

<template>
  <Tooltip>
    <TooltipTrigger as-child>
      <Button
        variant="ghost"
        size="icon-sm"
        class="relative"
        :disabled="checking"
        @click="onCheck"
      >
        <LoaderCircleIcon v-if="checking" class="size-4 animate-spin" />
        <RefreshCwIcon v-else class="size-4" />
        <span
          v-if="available && !checking"
          class="absolute top-0.5 right-0.5 size-1.5 rounded-full bg-destructive"
        />
      </Button>
    </TooltipTrigger>
    <TooltipContent>
      {{ checking ? t("toolbar.checkingUpdate") : t("toolbar.checkUpdate") }}
    </TooltipContent>
  </Tooltip>

  <Dialog :open="dialogOpen" @update:open="(v) => (dialogOpen = v)">
    <DialogContent class="sm:max-w-md" :show-close-button="!downloading">
      <DialogHeader>
        <DialogTitle class="flex items-center gap-2">
          <DownloadIcon class="size-4 text-brand" />
          {{ t("update.title") }}
        </DialogTitle>
        <DialogDescription class="text-xs">
          {{
            t(
              "update.version",
              info?.version ?? "",
              info?.currentVersion ?? "",
            )
          }}
        </DialogDescription>
      </DialogHeader>

      <div
        class="custom-scroll max-h-40 overflow-auto rounded-lg bg-muted/50 p-3 text-xs leading-relaxed whitespace-pre-wrap"
      >
        {{ info?.notes || t("update.notesEmpty") }}
      </div>

      <div v-if="downloading" class="space-y-1.5">
        <ProgressBar :model-value="progress" class="w-full" />
        <p class="text-xs text-muted-foreground">
          {{ t("update.progress", progress) }}
        </p>
      </div>

      <p v-if="error" class="text-xs text-destructive">{{ error }}</p>
      <p v-else-if="!downloading" class="text-[11px] text-muted-foreground">
        {{ t("update.restartHint") }}
      </p>

      <DialogFooter>
        <Button
          variant="outline"
          :disabled="downloading"
          @click="dialogOpen = false"
        >
          {{ t("update.later") }}
        </Button>
        <Button :disabled="downloading" @click="onInstall">
          <LoaderCircleIcon v-if="downloading" class="size-4 animate-spin" />
          {{ downloading ? t("update.installing") : t("update.install") }}
        </Button>
      </DialogFooter>
    </DialogContent>
  </Dialog>
</template>
