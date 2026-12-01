import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { AlphaSlider } from "./AlphaSlider";

function status(alpha: number) {
  return Response.json({ alpha, running: true, total_requests: 12 });
}

function deferredResponse() {
  let resolve!: (response: Response) => void;
  const promise = new Promise<Response>((done) => { resolve = done; });
  return { promise, resolve };
}

function slider() {
  return screen.getByRole<HTMLInputElement>("slider", { name: "Zipfian alpha" });
}

function change(alpha: string) {
  fireEvent.change(slider(), { target: { value: alpha } });
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

it.each([
  ["an HTTP rejection", () => Promise.resolve(new Response(null, { status: 400 }))],
  ["a network error", () => Promise.reject(new TypeError("offline"))],
] as const)("restores the confirmed alpha after %s and accepts a retry", async (_, fail) => {
  const fetch = vi.fn()
    .mockResolvedValueOnce(status(0.75))
    .mockImplementationOnce(fail)
    .mockResolvedValueOnce(status(1.15));
  vi.stubGlobal("fetch", fetch);
  await act(async () => { render(<AlphaSlider />); });

  await act(async () => { change("1.2"); });
  expect(slider().value).toBe("0.75");
  expect(screen.getByRole("alert").textContent).toMatch(/could not update/i);
  await act(async () => { change("1.2"); });
  expect(slider().value).toBe("1.15");
  expect(screen.queryByRole("alert")).toBeNull();
});

it("serializes rapid changes and ignores a poll that returns after the last acknowledgment", async () => {
  vi.useFakeTimers();
  const stalePoll = deferredResponse();
  const firstWrite = deferredResponse();
  const lastWrite = deferredResponse();
  const writes: number[] = [];
  let polls = 0;
  vi.stubGlobal("fetch", vi.fn((url: string, init?: RequestInit) => {
    if (url === "/status") return ++polls === 1 ? Promise.resolve(status(0.8)) : stalePoll.promise;
    writes.push(JSON.parse(String(init?.body)).alpha);
    return writes.length === 1 ? firstWrite.promise : lastWrite.promise;
  }));
  await act(async () => { render(<AlphaSlider />); });
  await act(async () => { await vi.advanceTimersByTimeAsync(2000); });
  expect(polls).toBe(2);

  change("0.95");
  change("1.15");
  change("1.55");
  expect(writes).toEqual([0.95]);
  expect(slider().value).toBe("1.55");
  await act(async () => { firstWrite.resolve(status(0.95)); });
  expect(writes).toEqual([0.95, 1.55]);
  expect(slider().value).toBe("1.55");
  await act(async () => { lastWrite.resolve(status(1.55)); });
  await act(async () => { stalePoll.resolve(status(0.8)); });
  expect(slider().value).toBe("1.55");
  expect(slider().getAttribute("aria-busy")).toBe("false");
});

it("drops queued writes when the control unmounts", async () => {
  const active = deferredResponse();
  const fetch = vi.fn().mockResolvedValueOnce(status(0.8)).mockReturnValue(active.promise);
  vi.stubGlobal("fetch", fetch);
  const view = render(<AlphaSlider />);
  await act(async () => {});
  change("1.1");
  change("1.2");
  view.unmount();
  expect(fetch.mock.calls[1][1].signal.aborted).toBe(true);
  await act(async () => { active.resolve(status(1.1)); });
  expect(fetch).toHaveBeenCalledTimes(2);
});

it("can retry a stalled write after its deadline", async () => {
  vi.useFakeTimers();
  const fetch = vi.fn()
    .mockResolvedValueOnce(status(0.8))
    .mockImplementationOnce((_: string, init: RequestInit) => new Promise<Response>((_, reject) => {
      init.signal?.addEventListener("abort", () => reject(new Error("aborted")));
    }))
    .mockResolvedValueOnce(status(1.2));
  vi.stubGlobal("fetch", fetch);
  await act(async () => { render(<AlphaSlider />); });
  change("1.2");
  await act(async () => { await vi.advanceTimersByTimeAsync(5000); });
  expect(slider().value).toBe("0.8");
  expect(screen.getByRole("alert")).toBeTruthy();
  await act(async () => { change("1.2"); });
  expect(slider().value).toBe("1.2");
  expect(screen.queryByRole("alert")).toBeNull();
});
