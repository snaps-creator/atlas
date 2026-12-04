import { describe, expect, it, vi } from "vitest";
import { unavailableProtection, protectionLabel, connectionProtection, startProtectionChecks } from "./protection";

it("starts after five seconds connected and repeats every five minutes", async () => {
  vi.useFakeTimers();
  try {
    const inspect = vi.fn(async () => {});
    expect(connectionProtection(true, "Connecting")?.secure).toBeNull();
    expect(connectionProtection(false, "Connected")?.secure).toBe(false);
    expect(connectionProtection(true, "Connected")).toBeNull();
    const disconnected = startProtectionChecks(false, inspect);
    vi.advanceTimersByTime(6000);
    expect(inspect).not.toHaveBeenCalled();
    disconnected.stop();
    const cancelled = startProtectionChecks(true, inspect);
    vi.advanceTimersByTime(4999);
    expect(inspect).not.toHaveBeenCalled();
    cancelled.stop();
    vi.advanceTimersByTime(1);
    expect(inspect).not.toHaveBeenCalled();
    const connected = startProtectionChecks(true, inspect);
    await vi.advanceTimersByTimeAsync(5000);
    expect(inspect).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(299999);
    expect(inspect).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(1);
    expect(inspect).toHaveBeenCalledTimes(2);
    connected.stop();
    await vi.advanceTimersByTimeAsync(300000);
    expect(inspect).toHaveBeenCalledTimes(2);
  } finally { vi.useRealTimers(); }
});

it("shares a manual check with the timer and stops a pending check from scheduling another", async () => {
  vi.useFakeTimers();
  try {
    let finish!: () => void;
    const inspect = vi.fn(() => new Promise<void>(resolve => { finish = resolve; }));
    const schedule = startProtectionChecks(true, inspect);
    const first = schedule.checkNow();
    await vi.advanceTimersByTimeAsync(6000);
    await schedule.checkNow();
    expect(inspect).toHaveBeenCalledTimes(1);
    finish();
    await first;
    await vi.advanceTimersByTimeAsync(294000);
    expect(inspect).toHaveBeenCalledTimes(2);
    schedule.stop();
    finish();
    await vi.advanceTimersByTimeAsync(600000);
    expect(inspect).toHaveBeenCalledTimes(2);
  } finally { vi.useRealTimers(); }
});

describe("protection uncertainty", () => {
  it("does not turn a busy check into an exposure or a fresh success", () => {
    const result = unavailableProtection({ secure: true, detail: "ok", checkedAt: 123 }, "Atlas занят, повторите операцию");
    expect(result.secure).toBeNull();
    expect(result.checkedAt).toBe(0);
    expect(result.lastConfirmedAt).toBe(123);
    expect(protectionLabel(result)).toBe("Защита не проверена");
    expect(unavailableProtection(result, "Сетевая служба занята").lastConfirmedAt).toBe(123);
  });
  it("does not invent a successful check after a failure", () => {
    const result = unavailableProtection({ secure: false, detail: "disconnected", checkedAt: 123 }, "timeout");
    expect(result.lastConfirmedAt).toBeUndefined();
    expect(result.secure).toBeNull();
    expect(protectionLabel({ secure: false, detail: "failed", checkedAt: 124 })).toBe("Данные не защищены");
  });
});
