import { useEffect, useRef, useState } from "react";

interface LoadGenStatus {
  alpha: number;
  total_requests: number;
}

async function fetchStatus(path: string, options: RequestInit & { signal: AbortSignal }): Promise<LoadGenStatus> {
  const request = new AbortController();
  const cancel = () => request.abort();
  if (options.signal.aborted) cancel();
  options.signal.addEventListener("abort", cancel, { once: true });
  const timeout = setTimeout(cancel, 5000);
  try {
    const response = await fetch(path, { ...options, signal: request.signal });
    if (!response.ok) throw new Error(`Load generator returned ${response.status}`);
    const status: LoadGenStatus = await response.json();
    if (!Number.isFinite(status?.alpha) || !Number.isFinite(status?.total_requests)) {
      throw new Error("Invalid load generator status");
    }
    return status;
  } finally {
    clearTimeout(timeout);
    options.signal.removeEventListener("abort", cancel);
  }
}

export function AlphaSlider() {
  const [confirmed, setConfirmed] = useState<LoadGenStatus | null>(null);
  const [draft, setDraft] = useState<number | null>(null);
  const [connected, setConnected] = useState(false);
  const [failed, setFailed] = useState(false);
  const queued = useRef<number | null>(null);
  const activeWrite = useRef<AbortController | null>(null);
  const revision = useRef(0);

  useEffect(() => {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      if (!activeWrite.current) {
        const startedAt = revision.current;
        const status = await fetchStatus("/status", { signal: controller.signal }).catch(() => null);
        if (!controller.signal.aborted && startedAt === revision.current) {
          setConnected(status !== null);
          if (status) setConfirmed(status);
        }
      }
      if (!controller.signal.aborted) timer = setTimeout(poll, 2000);
    };
    void poll();
    return () => {
      clearTimeout(timer);
      controller.abort();
      activeWrite.current?.abort();
      activeWrite.current = null;
      queued.current = null;
    };
  }, []);

  const handleChange = async (event: React.ChangeEvent<HTMLInputElement>) => {
    const value = event.target.valueAsNumber;
    revision.current += 1;
    queued.current = value;
    setDraft(value);
    setFailed(false);
    if (activeWrite.current) return;

    const controller = new AbortController();
    activeWrite.current = controller;
    while (queued.current !== null) {
      const alpha = queued.current;
      queued.current = null;
      try {
        const status = await fetchStatus("/control", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ alpha }),
          signal: controller.signal,
        });
        if (controller.signal.aborted) return;
        setConfirmed(status);
        setConnected(true);
      } catch {
        if (controller.signal.aborted) return;
        if (queued.current === null) setFailed(true);
      }
    }
    activeWrite.current = null;
    setDraft(null);
  };
  const alpha = draft ?? confirmed?.alpha;

  return (
    <div className="rounded-xl bg-slate-800/50 p-4 border border-slate-700/50">
      <div className="flex items-center justify-between mb-2">
        <h2 className="text-sm font-medium text-slate-400">
          Zipfian Alpha ({"\u03B1"})
        </h2>
        {connected && confirmed ? (
          <span className="text-xs text-emerald-400">
            {confirmed.total_requests.toLocaleString()} reqs
          </span>
        ) : (
          <span className="text-xs text-amber-400">loadgen offline</span>
        )}
      </div>
      <div className="flex items-center gap-4">
        <input
          aria-label="Zipfian alpha"
          aria-busy={draft !== null}
          disabled={!connected}
          type="range"
          min="0.1"
          max="2.0"
          step="0.05"
          value={alpha ?? 0.8}
          onChange={handleChange}
          className="flex-1 h-2 rounded-lg appearance-none cursor-pointer accent-blue-500 bg-slate-600"
        />
        <span className="text-lg font-mono font-bold text-blue-400 w-12 text-right">
          {alpha?.toFixed(2) ?? "—"}
        </span>
      </div>
      <div className="flex justify-between text-xs text-slate-500 mt-1 px-1">
        <span>0.1 (uniform)</span>
        <span>2.0 (very skewed)</span>
      </div>
      {draft !== null && <p role="status" className="text-xs text-slate-400 mt-2">Saving alpha…</p>}
      {failed && <p role="alert" className="text-sm text-red-400 mt-2">Could not update alpha. Try again.</p>}
      <p className="text-xs text-slate-500 mt-2">
        Higher {"\u03B1"} concentrates traffic on fewer items. Compare policy
        hit rates under the same workload.
      </p>
    </div>
  );
}
