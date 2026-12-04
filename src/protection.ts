export type ProtectionStatus = {
  secure: boolean | null;
  detail: string;
  checkedAt: number;
  lastConfirmedAt?: number;
};

export function connectionProtection(running: boolean, status?: string): ProtectionStatus | null {
  if (running && status === "Connected") return null;
  const pending = !status || status === "Connecting" || status === "Disconnecting";
  return { secure: pending ? null : false,
    detail: pending ? "Ожидаем завершения подключения. Защита ещё не проверена." : "Atlas не подключён.",
    checkedAt: 0 };
}

export const PROTECTION_INTERVAL_MS = 5 * 60 * 1000;

export function startProtectionChecks(connected: boolean, inspect: () => Promise<void>) {
  let stopped = false;
  let running = false;
  let timer: ReturnType<typeof setTimeout> | undefined;

  async function checkNow() {
    if (stopped || running) return;
    clearTimeout(timer);
    running = true;
    const nextCheck = Date.now() + PROTECTION_INTERVAL_MS;
    try {
      await inspect();
    } finally {
      running = false;
      if (connected && !stopped) {
        timer = setTimeout(checkNow, Math.max(0, nextCheck - Date.now()));
      }
    }
  }

  // Give the newly connected local controller time to finish starting.
  if (connected) timer = setTimeout(checkNow, 5000);
  return { checkNow, stop() { stopped = true; clearTimeout(timer); } };
}

export function unavailableProtection(previous: ProtectionStatus, reason: unknown): ProtectionStatus {
  const busy = String(reason).includes("занят");
  return {
    secure: null,
    detail: busy ? "Проверка временно недоступна. Повторите её в диагностике." : `Не удалось выполнить проверку: ${String(reason)}`,
    checkedAt: 0,
    lastConfirmedAt: previous.secure === true ? previous.checkedAt : previous.lastConfirmedAt,
  };
}

export function protectionLabel(status: ProtectionStatus): string {
  return status.secure === null ? "Защита не проверена" : status.secure ? "Данные защищены" : "Данные не защищены";
}
