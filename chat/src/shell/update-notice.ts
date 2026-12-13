import { onScopeDispose, watch } from "vue";
import { failedChunks } from "@/lib/app-chunk";
import { toast } from "@/ui/toaster";
import { useServiceWorkerUpdate } from "./service-worker-update";

const NOTICE_ID = "app-refresh";

// Mounted once above the account boundary, including during sign-in.
export function useUpdateNotice() {
  const { canApplyUpdate, applyUpdate } = useServiceWorkerUpdate();
  const dismiss = () => toast.dismiss(NOTICE_ID);
  watch([canApplyUpdate, failedChunks], ([available, chunks]) => {
    if (!available) {
      dismiss();
      return;
    }
    const failed = chunks.size > 0;
    toast({
      id: NOTICE_ID,
      title: failed ? "Part of the app couldn’t load" : "Update ready",
      description: failed
        ? "Check your connection, then refresh to load the latest version."
        : "Refresh now or later in Settings under About.",
      action: { label: "Refresh", onClick: () => { void applyUpdate(); } },
      tone: failed ? "warning" : "neutral",
      duration: failed ? Infinity : 10_000,
    });
  }, { immediate: true });
  onScopeDispose(dismiss);
}
