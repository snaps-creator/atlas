import { serverDisplayName } from "./serverDisplayName";
import { freshLatency, type Latency, type ProxyHealth } from "./latency";
import type { Snapshot } from "./types";

type Proxies = Record<string, ProxyHealth & { now?: string; testUrl?:string }>;
export function selectedLatency(proxies: Proxies): Latency | undefined {
  const server = resolveServer(proxies);
  if (!server) return;
  return freshLatency(proxies[server]?.atlasHealth ?? undefined);
}
export function resolveServer(proxies: Proxies): string | null {
  let name = "ATLAS";
  const visited = new Set<string>();
  while (proxies[name]?.now) {
    if (visited.has(name)) return null;
    visited.add(name);
    name = proxies[name].now!;
  }
  return visited.size && proxies[name] ? name : null;
}

type Tone = "blue" | "yellow" | "orange" | "red" | "neutral";
export type ConnectionStatus = { tone: Tone; text: string };

export function connectionStatus(snapshot: Pick<Snapshot, "running" | "status" | "desiredConnected" | "guardActive" | "controlError" | "recovery"> | null,
  automatic: boolean, direct: boolean, name: string | null, latency?: Latency): ConnectionStatus {
  const checking: ConnectionStatus = { tone: "yellow", text: "Проверяем связь" };
  const connecting: ConnectionStatus = { tone: "yellow", text: "Подключение…" };
  const offline: ConnectionStatus = { tone: "red", text: "Нет соединения" };
  const searching: ConnectionStatus = { tone: "orange", text: "Ищем замену" };
  const off: ConnectionStatus = { tone: "neutral", text: "Выключено" };
  const unknown: ConnectionStatus = { tone: "neutral", text: "Нет данных" };
  if (!snapshot) return connecting;
  if (snapshot.status === "Stopping") return off;
  if (["ProtectedPause", "Error", "WaitingForNetwork"].includes(snapshot.status) &&
      (snapshot.desiredConnected || snapshot.guardActive || snapshot.running)) return offline;
  if (!snapshot.running) return snapshot.desiredConnected || ["Connecting", "Initializing"].includes(snapshot.status) ? connecting : off;
  if (direct) return off;
  if (snapshot.controlError) return unknown;
  const recovery = snapshot.recovery;
  if (!recovery) return connecting;
  const active = recovery.active;
  const current = active && active.name === name && active.ageMs < 30000 ? active : undefined;
  if (["WAITING_RETRY", "RECOVERY_FAILED"].includes(recovery.phase)) return offline;
  if (recovery.switchedTo && ["VERIFYING", "TRANSFER_PENDING"].includes(recovery.phase)) return checking;
  if (automatic && ["SCANNING", "RESCANNING", "SWITCHING", "REFRESHING_SUBSCRIPTIONS"].includes(recovery.phase)) return searching;
  if (current?.alive === false) return automatic ? searching : offline;
  if (recovery.phase === "DEGRADED" && recovery.operationId) return automatic ? searching : offline;
  const established = recovery.establishedNode ?? (recovery.phase === "CONNECTED_HEALTHY"
    ? (recovery.confirmedNode === undefined ? current?.name : recovery.confirmedNode) : null);
  if (!name || name !== established) return connecting;
  if (!current?.alive && recovery.confirmedNode !== name) return unknown;
  const ping = freshLatency(latency);
  const delay = ping?.status === "ok" || ping?.status === "high_latency" ? ping.delay
    : (!ping || ping.status === "stale") && current?.alive ? current.delay : null;
  return { tone: "blue", text: delay == null ? "—" : `${delay} мс` };
}

export function ConnectionIndicator({ status }: { status: ConnectionStatus }) {
  const connected = status.tone === "blue";
  const hint = connected ? (status.text === "—" ? "Подключено, задержка ещё не измерена" : "Подключено") : undefined;
  return <span className={`connection-indicator connection-${status.tone}`} title={hint}>
    <i aria-hidden="true" />{connected && <span className="visually-hidden">{hint}. </span>}{status.text}
  </span>;
}

export function ActiveServer({ connected, name, status }: { connected: boolean; name: string | null; status: ConnectionStatus }) {
  return <div className="active-server" title={name ? serverDisplayName(name) : undefined}>
    <strong>{connected && name ? serverDisplayName(name) : "—"}</strong>
    <ConnectionIndicator status={status} />
  </div>;
}
