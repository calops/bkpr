import { setTimeout, clearTimeout } from 'node:timers';

/** A bounded native quota refresh, cancelled with its publisher generation. */
export interface UsagePoller {
  /** Coalesce a native refresh trigger with at most one pending refresh. */
  refresh(): void;
}

/** Read native quota APIs off interaction callbacks; false suspends periodic reads. */
export function createUsagePoller(signal: AbortSignal,
  read: (signal: AbortSignal) => Promise<boolean>, failed: () => void): UsagePoller {
  let timer: NodeJS.Timeout | undefined;
  let running = false;
  let pending = false;
  const clear = (): void => { clearTimeout(timer); timer = undefined; };
  signal.addEventListener('abort', clear, { once: true });
  const run = async (): Promise<void> => {
    if (running || signal.aborted) return;
    running = true;
    let periodic = false;
    try {
      do {
        pending = false;
        try {
          periodic = await read(AbortSignal.any([signal, AbortSignal.timeout(20000)]));
        } catch {
          if (!signal.aborted) failed();
          periodic = true;
        }
      } while (pending && !signal.aborted);
    } finally {
      running = false;
      if (periodic && !signal.aborted) {
        // Omp's native default quota cache TTL; never invalidate or change its policy.
        timer = setTimeout(() => { timer = undefined; void run(); }, 300000);
        timer.unref?.();
      }
    }
  };
  return { refresh() {
    if (signal.aborted) return;
    clear();
    pending = true;
    void run();
  } };
}
