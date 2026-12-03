/**
 * Whether each source's view has drawn, as views report it with `useSourceReady`. The stream's
 * target reads it for the sources a `<Pending>` boundary waits on.
 */
export interface ViewReadiness {
  /** Records what a source's view reports; `undefined` when the view unmounts. */
  set(sourceId: string, ready: boolean | undefined): void;
  /**
   * Calls `report` with the source's readiness now (not ready until its view says otherwise) and
   * whenever it changes, until the returned function is called.
   */
  watch(sourceId: string, report: (ready: boolean) => void): () => void;
}

/** Creates the view readiness of one `<Stream>`. */
export function createViewReadiness(): ViewReadiness {
  const reported = new Map<string, boolean>();
  const watchers = new Map<string, Set<(ready: boolean) => void>>();
  return {
    set(sourceId, ready) {
      // Record the report, and tell the watchers only when ready or not ready changed.
      const before = reported.get(sourceId) === true;
      if (ready === undefined) reported.delete(sourceId);
      else reported.set(sourceId, ready);
      const after = ready === true;
      if (before === after) return;
      for (const report of [...(watchers.get(sourceId) ?? [])]) report(after);
    },
    watch(sourceId, report) {
      const list = watchers.get(sourceId) ?? new Set();
      watchers.set(sourceId, list);
      list.add(report);
      report(reported.get(sourceId) === true);
      return () => {
        list.delete(report);
        if (list.size === 0) watchers.delete(sourceId);
      };
    },
  };
}
