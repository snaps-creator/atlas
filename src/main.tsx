import { SettingsQueue } from "./settingsQueue";
import { serverDisplayName } from "./serverDisplayName";
import { SubscriptionCard } from "./SubscriptionCard";
import { allSubscriptions, sourceLabels, validSubscriptionInput, serverSelectionPayload, isServerSelected, isFavorite } from "./subscriptionSource";
import type { SubscriptionSource } from "./types";
import { diagnosticEvent } from "./diagnosticEvents";
import React, { useEffect, useState, useCallback, useRef } from "react";
import { createRoot } from "react-dom/client";
import { check } from "@tauri-apps/plugin-updater";
import { getVersion } from "@tauri-apps/api/app";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { startUpdatePolling } from "./updatePolling";
import {
  Activity,
  ArrowUpRight,
  Check,
  ChevronRight,
  Compass,
  Download,
  Globe2,
  LayoutDashboard,
  LoaderCircle,
  Plus,
  Power,
  RefreshCw,
  Search,
  Server,
  Settings2,
  Shield,
  SlidersHorizontal,
  Star,
  Stethoscope,
  Wifi,
  X,
  FileText,
} from "lucide-react";
import { request, download, bytes, native } from "./api";
import { RouteSelect } from "./RuleEditor";
import type { Snapshot, Settings, Connection } from "./types";
import "./style.css";

import { RulesPanel } from "./RulesPanel";
import { RuleChecks } from "./RuleChecks";
import { DashboardTools } from "./DashboardTools";
import { trafficRate, type TrafficSample } from "./traffic";
import { ServerCard } from "./ServerCard";
import { ActiveServer, ConnectionIndicator, connectionStatus } from "./ActiveServer";
import { LanDiagnostics } from "./LanDiagnostics";
import { usePoolRecovery } from "./usePoolRecovery";
import { ConnectionRules, connectionRoute } from "./ConnectionRules";
import "flag-icons/css/flag-icons.min.css";
import { latencyRank, type Latency } from "./latency";
import { matchingLatencies, startLatencyPolling, type LatencySnapshot } from "./latencyPolling";
import { ServerRefreshButton } from "./ServerRefreshButton";
import { watchVisibleServers } from "./visibleServerPriority";
import "./frosted.css";
import "./layout.css";
type AvailableUpdate = NonNullable<Awaited<ReturnType<typeof check>>>;
type UpdateStatus = "idle" | "downloading" | "installing" | "error";
import { type ProtectionStatus, unavailableProtection, protectionLabel, connectionProtection, startProtectionChecks, PROTECTION_INTERVAL_MS } from "./protection";

const nav = [
  ["Dashboard", LayoutDashboard],
  ["Servers", Server],
  ["Rules", SlidersHorizontal],
  ["Connections", Activity],
  ["DNS", Globe2],
  ["Subscriptions", Download],
  ["Diagnostics", Stethoscope],
  ["Logs", FileText],
  ["Settings", Settings2],
  ["Updates", RefreshCw],
] as const;
const pageNames: Record<string, string> = {
  Dashboard: "Главная",
  Servers: "Серверы",
  Rules: "Правила",
  Connections: "Подключения",
  DNS: "DNS",
  Subscriptions: "Подписки",
  Diagnostics: "Диагностика",
  Logs: "Журнал",
  Settings: "Настройки",
  Updates: "Обновления",
};
function App() {
  const [versionLabel, setVersionLabel] = useState("");
  useEffect(() => {
    if (!native) return;
    void getVersion()
      .then(async (version) => {
        const beta = /^1\.0\.0-beta\.(\d+(?:\.\d+)*)$/.exec(version);
        const alpha = /^(\d+\.\d+\.\d+)-alpha(?:\..*)?$/.exec(version);
        const label = version === "4.0.1" ? "4.0.1 monster" : alpha ? `Alpha ${alpha[1]}` : beta ? `Beta ${beta[1]}` : version;
        setVersionLabel(label);
        await getCurrentWindow().setTitle("atlas");
      })
      .catch((reason) => console.warn("Не удалось прочитать версию Atlas", reason));
  }, []);
  const [page, setPage] = useState("Dashboard");
  const [data, setData] = useState<Snapshot | null>(null);
  const { health: poolHealth, checkPool } = usePoolRecovery(data);
  const [error, setError] = useState("");
  const [pendingOperations, setPendingOperations] = useState(0);
  const busy = pendingOperations > 0;
  const [disconnecting, setDisconnecting] = useState(false);
  const [, settingsChanged] = useState(0);
  const settingsQueue = useRef<SettingsQueue | null>(null);
  if (!settingsQueue.current) settingsQueue.current = new SettingsQueue(
    () => request<Snapshot>("snapshot"),
    (settings, revision) => request<Snapshot>("save", { settings, revision }),
    snapshot => setData(current => current && (current.revision ?? 0) > (snapshot.revision ?? 0) ? current : snapshot),
    () => settingsChanged(value => value + 1),
  );
  const [reportBusy, setReportBusy] = useState(false);
  const [reportSaved, setReportSaved] = useState(false);
  const [query, setQuery] = useState("");
  const [adding, setAdding] = useState(false);
  const [source, setSource] = useState<SubscriptionSource>("URL");
  const [url, setUrl] = useState("");
  const [name, setName] = useState("");
  const [latencies, setLatencies] = useState<Record<string, Latency>>({});
  const [testingAll, setTestingAll] = useState(false);
  const latencyWake = useRef<() => void>(()=>{});
  const visibleServerNames = useRef<string[]>([]);
  const [connections, setConnections] = useState<Connection[]>([]);
  const [traffic, setTraffic] = useState({ up: 0, down: 0 });
  const [samples, setSamples] = useState<TrafficSample[]>([]);
  const [memory, setMemory] = useState<number | null>(null);
  const [trafficError, setTrafficError] = useState("");
  const [inspection, setInspection] = useState<Connection | null>(null);
  const [checks, setChecks] = useState<
    { name: string; ok: boolean | null; detail: string }[]
  >([]);
  const [publicIp, setPublicIp] = useState("");
  const [dnsText, setDnsText] = useState("");
  const [onlyFavorites, setOnlyFavorites] = useState(false);
  const [logLevel, setLogLevel] = useState("ALL");
  const [sortLatency, setSortLatency] = useState(true);
  const protectionGeneration = useRef(0);
  const protectionSchedule = useRef<ReturnType<typeof startProtectionChecks> | null>(null);
  const diagnosticJob = useRef<Promise<void> | null>(null);
  const [availableUpdate, setAvailableUpdate] =
    useState<AvailableUpdate | null>(null);
  const [updateStatus, setUpdateStatus] = useState<UpdateStatus>("idle");
  const [updateProgress, setUpdateProgress] = useState(0);
  const [updateError, setUpdateError] = useState("");
  const checkUpdatesNow = useRef<(() => Promise<void>) | null>(null);
  const [updateCheckStatus, setUpdateCheckStatus] = useState<"idle" | "checking" | "current" | "available" | "error">("idle");
  const [updateCheckError, setUpdateCheckError] = useState("");
  const [updateCheckedAt, setUpdateCheckedAt] = useState<number | null>(null);
  const [protectionChecking, setProtectionChecking] = useState(false);
  const [protection, setProtection] = useState<ProtectionStatus>({
    secure: null,
    detail: "Ожидаем состояние подключения.",
    checkedAt: 0,
  });
  const [selectorServer, setSelectorServer] = useState<string | null>(null);
  const activeEvidence = data?.recovery?.active;
  const activeServer = data?.running
    ? data.recovery?.switchedTo || selectorServer ||
      (activeEvidence && activeEvidence.ageMs < 30000 ? activeEvidence.name : null) || null
    : null;
  const refreshPending = useRef(false);
  const refresh = useCallback(async () => {
    if (refreshPending.current) return;
    refreshPending.current = true;
    try {
      const snapshot = await request<Snapshot>("snapshot");
      setData(current => current && (current.revision ?? 0) > (snapshot.revision ?? 0) ? current : snapshot);
    } catch (e) {
      if (!String(e).includes("Atlas занят")) setError(String(e));
    } finally {
      refreshPending.current = false;
    }
  }, []);
  useEffect(() => {
    void refresh();
    const timer = setInterval(() => {
      void refresh();
    }, 2500);
    return () => clearInterval(timer);
  }, [refresh]);
  const updateBusy = useRef(false);
  useEffect(() => {
    if (!native) return;
    const polling = startUpdatePolling(
      async () => {
        void diagnosticEvent("updater", "check_started");
        const update=await check({ timeout: 15000 });
        void diagnosticEvent("updater", update ? "available" : "current", update?.version ?? "");
        return update;
      },
      (update) => {
        setAvailableUpdate(update);
        setUpdateCheckStatus("available");
        setUpdateCheckedAt(Date.now());
      },
      (reason) => {
        setUpdateCheckStatus("error");
        setUpdateCheckError(String(reason));
        void diagnosticEvent("updater", "check_failed", reason);
        setUpdateCheckedAt(Date.now());
      },
      {
        shouldCheck: () => !updateBusy.current,
        onStart: () => { setUpdateCheckStatus("checking"); setUpdateCheckError(""); },
        onCurrent: () => { setAvailableUpdate(null); setUpdateCheckStatus("current"); setUpdateCheckedAt(Date.now()); },
      },
    );
    checkUpdatesNow.current = polling.checkNow;
    return () => { polling(); checkUpdatesNow.current = null; };
  }, []);
  useEffect(() => {
    if (data) document.documentElement.dataset.theme = data.settings.theme;
  }, [data?.settings.theme]);
  const protectionKey = data
    ? [
        data.running,
        data.status,
        data.revision,
        activeServer,
        data.recovery?.networkEpoch,
        data.recovery?.sessionId,
        data.diagnosticEpoch,
      ].join(";")
    : "disconnected";
  async function inspectTraffic(generation: number) {
    // A server change may overlap a previous probe. Never apply the old
    // verdict to the new network, or run two full sets of probes at once.
    if (diagnosticJob.current) await diagnosticJob.current;
    if (generation !== protectionGeneration.current || diagnosticJob.current) return;
    setProtectionChecking(true);
    const job = (async () => {
      try {
        const result = await request<{checks: typeof checks; protection: ProtectionStatus}>("diagnostics", {includeProtection:true});
        if (generation === protectionGeneration.current) {
          setChecks(result.checks);
          setProtection(result.protection);
        }
      } catch (reason) {
        if (generation === protectionGeneration.current) {
          setChecks([]);
          setProtection(previous => unavailableProtection(previous, reason));
        }
      } finally {
        if (generation === protectionGeneration.current) setProtectionChecking(false);
      }
    })();
    diagnosticJob.current = job;
    try { await job; } finally { if (diagnosticJob.current === job) diagnosticJob.current = null; }
  }
  useEffect(() => {
    const generation = ++protectionGeneration.current;
    setProtectionChecking(false);
    setChecks([]);
    const pending = connectionProtection(data?.running ?? false, data?.status);
    setProtection(pending ?? { secure: null, detail: "Ожидаем проверки защиты.", checkedAt: 0 });
    const schedule = startProtectionChecks(pending === null, () => inspectTraffic(generation));
    protectionSchedule.current = schedule;
    return () => {
      ++protectionGeneration.current;
      schedule.stop();
      protectionSchedule.current = null;
    };
  }, [protectionKey]);
  useEffect(() => {
    if (!protection.checkedAt) return;
    const expiry = setTimeout(() => {
      setChecks([]);
      setProtection(previous => ({
        secure: null, detail: "Срок действия результата проверки истёк.",
        checkedAt: 0, lastConfirmedAt: previous.secure === true ? previous.checkedAt : previous.lastConfirmedAt,
      }));
    }, Math.max(0, protection.checkedAt * 1000 + PROTECTION_INTERVAL_MS - Date.now()));
    return () => clearTimeout(expiry);
  }, [protection.checkedAt]);
  useEffect(() => {
    setQuery("");
    if (page === "DNS" && data)
      setDnsText(data.settings.dns.servers.join("\n"));
  }, [page]);
  useEffect(() => {
    setSamples([]);
    setTraffic({ up: 0, down: 0 });
    setMemory(null);
    setTrafficError("");
    if (!data?.running) return;
    let alive = true;
    let pending = false;
    let previous: { time: number; up: number; down: number } | null = null;
    const poll = async () => {
      if (pending) return;
      pending = true;
      try {
        const r = await request<{
          connections: Connection[];
          uploadTotal: number;
          downloadTotal: number;
          memory?: number;
        }>("connections");
        if (alive) {
          setConnections(r.connections ?? []);
          const time = Date.now();
          const sample = trafficRate(previous, { time, up: r.uploadTotal, down: r.downloadTotal });
          if (sample) {
            setSamples(old => [...old.filter(point => point.time >= time - 600000), sample]);
          }
          previous = { time, up: r.uploadTotal, down: r.downloadTotal };
          setTraffic({ up: r.uploadTotal, down: r.downloadTotal });
          setMemory(r.memory ?? null);
          setTrafficError("");
        }
      } catch (e) {
        if (alive && !String(e).includes("занят")) setTrafficError(String(e));
      } finally {
        pending = false;
      }
    };
    void poll();
    const t = setInterval(poll, 2500);
    return () => {
      alive = false;
      clearInterval(t);
    };
  }, [data?.running]);
  async function act(action: string, payload?: unknown) {
    if (action === "disconnect") setDisconnecting(true);
    if (action === "connect") setProtection(connectionProtection(false, "Connecting")!);
    setPendingOperations(count => count + 1);
    setError("");
    try {
      const r = await request<Snapshot>(action, payload);
      if (r?.settings) setData(current => current && (current.revision ?? 0) > (r.revision ?? 0) ? current : r);
      return r;
    } catch (e) {
      setError(String(e));
      throw e;
    } finally {
      if (action === "disconnect") setDisconnecting(false);
      setPendingOperations(count => Math.max(0, count - 1));
    }
  }
  async function save(next: Settings) {
    if (!data) return;
    setError("");
    try { await settingsQueue.current!.push(s!, next); }
    catch (error) { setError(String(error)); throw error; }
  }
  function run(f: () => Promise<unknown>) {
    void f().catch(() => {});
  }
  async function installUpdate() {
    if (!availableUpdate || updateBusy.current) return;
    updateBusy.current = true;
    setUpdateStatus("downloading"); setUpdateProgress(0); setUpdateError("");
    let unlisten: UnlistenFn | undefined;
    try {
      unlisten = await listen<{ stage: string; message?: string; percent?: number }>("atlas-update-progress", ({ payload }) => {
        if (payload.stage === "downloading" && typeof payload.percent === "number" && Number.isInteger(payload.percent)
            && payload.percent >= 0 && payload.percent <= 100 && payload.percent % 5 === 0) setUpdateProgress(payload.percent);
        if (payload.stage === "installing") { setUpdateProgress(100); setUpdateStatus("installing"); }
        if (payload.stage === "error" || payload.stage === "complete") {
          updateBusy.current = false; unlisten?.();
          setUpdateStatus(payload.stage === "error" ? "error" : "idle");
          setUpdateError(payload.message ?? "");
        }
      });
      await request("update_install", { version: availableUpdate.version });
    } catch (error) {
      unlisten?.(); updateBusy.current = false;
      setUpdateStatus("error"); setUpdateError(String(error));
    }
  }
  const s = data ? settingsQueue.current.overlay(data.settings) : undefined;
  const subscriptions = allSubscriptions(s);
  const servers = subscriptions.flatMap((v) => v.servers);
  const connected = data?.running ?? false;
  const phase = data?.recovery?.phase;
  const indicator = connectionStatus(data, s?.selected === "AUTO" || s?.selected === "FAILOVER",
    s?.routingMode === "direct", activeServer, activeServer ? latencies[activeServer] : undefined);
  const transferStatus = s?.routingMode === "direct" ? "Прямой режим"
    : !phase ? "Подключено" : phase === "CONNECTED_HEALTHY" ? "Передача через VPN подтверждена"
    : phase === "WAITING_RETRY" || phase === "RECOVERY_FAILED" ? "Подтверждённый путь пока не найден"
    : phase && ["DEGRADED", "SCANNING", "SWITCHING", "REFRESHING_SUBSCRIPTIONS", "RESCANNING"].includes(phase)
      ? "Восстановление VPN" : "Подключено · проверяем передачу";
  const recovering = connected && s?.routingMode !== "direct" && phase !== "CONNECTED_HEALTHY";
  const connecting = data?.status === "Connecting";
  const initializing = data?.status === "Initializing";
  const canDisconnect = connected || connecting || data?.guardActive || data?.desiredConnected;
  const protectedPause = data?.status === "ProtectedPause";
  const header = (
    _eyebrow: string,
    title: string,
    _description: string,
    action?: React.ReactNode,
  ) => (
    <div className="page-head">
      <div>
        <h1>{pageNames[page] ?? title}</h1>
      </div>
      {action}
    </div>
  );
  const search = (
    <div className="search">
      <Search size={16} />
      <input
        aria-label="Поиск"
        placeholder="Поиск"
        value={query}
        onChange={(e) => setQuery(e.target.value)}
      />
    </div>
  );
  const empty = (title: string, text: string, button?: React.ReactNode) => (
    <div className="empty">
      <Compass size={38} strokeWidth={1} />
      <h2>{title}</h2>
      <p>{text}</p>
      {button}
    </div>
  );
  const addButton = (
    <button className="primary" disabled={busy} onClick={() => setAdding(true)}>
      <Plus size={16} />
      Добавить подписку
    </button>
  );
  const identities = Object.fromEntries(servers.map(node => [node.name, node.probeId]));
  const identitiesRef = useRef(identities);
  identitiesRef.current = identities;
  const latencyContext = JSON.stringify(identities);
  useEffect(() => {
    if (!native) return;
    const polling = startLatencyPolling(()=>request<LatencySnapshot>("latency_state",{priority:document.visibilityState === "visible" ? visibleServerNames.current : []}), snapshot=>{
      setLatencies(matchingLatencies(snapshot,identitiesRef.current));
      setSelectorServer(snapshot.selected ?? null);
      setTestingAll(snapshot.pending.length > 0);
    });
    latencyWake.current=()=>void polling.wake();
    let disposed=false, unlisten:UnlistenFn|undefined;
    void listen("latency-updated",()=>void polling.wake()).then(stop=>{if(disposed)stop();else unlisten=stop;}).catch(()=>{});
    const wake=()=>void polling.wake();
    window.addEventListener("focus",wake);
    document.addEventListener("visibilitychange",wake);
    return ()=>{disposed=true;polling.stop();unlisten?.();window.removeEventListener("focus",wake);document.removeEventListener("visibilitychange",wake);};
  }, []);
  useEffect(() => {
    latencyWake.current();
    if (native && page === "Servers") void request("refresh_due").catch(()=>{});
  }, [page,latencyContext,data?.running]);
  useEffect(() => {
    if (page !== "Servers") {visibleServerNames.current=[];return;}
    const grid=document.querySelector(".server-grid");
    if (!grid) return;
    return watchVisibleServers(grid,names=>{visibleServerNames.current=names;latencyWake.current();});
  },[page,latencyContext]);
  async function testAll() {
    setSortLatency(true);
    setTestingAll(true);
    try {await request("latency_batch");latencyWake.current();}
    catch(error) {setTestingAll(false);setError(String(error));}
  }
  async function test(name:string) {
    try {await request("latency",{name});latencyWake.current();}
    catch(error) {setError(String(error));}
  }
  return (
    <div className="app">
      <aside>
        <a
          className="brand"
          href="#"
          onClick={(e) => {
            e.preventDefault();
            setPage("Dashboard");
          }}
        >
          <span className="brand-icon">
            <Compass size={25} />
          </span>
          atlas<span className="brand-dot">.</span>
        </a>
        <div className="workspace">
          <ActiveServer connected={connected} name={activeServer} status={indicator} />
          <button
            role="switch"
            aria-label="Подключение VPN"
            aria-checked={connected}
            title={data?.error ?? undefined}
            className={`toggle ${connected ? "on" : ""}`}
            disabled={
              busy ||
              !data ||
              (!connected && !data?.guardActive && !servers.length)
            }
            onClick={() =>
              run(() =>
                act(connected || data?.guardActive || data?.desiredConnected ? "disconnect" : "connect"),
              )
            }
          >
            <span />
          </button>
        </div>
        <div className="nav-label">УПРАВЛЕНИЕ</div>
        <nav>
          {nav.map(([p, Icon]) => (
            <button
              key={p}
              className={page === p ? "active" : ""}
              onClick={() => setPage(p)}
            >
              <Icon size={18} strokeWidth={1.7} />
              <span>{pageNames[p]}</span>
              {p === "Subscriptions" && !!subscriptions.length && (
                <small>{subscriptions.length}</small>
              )}
            </button>
          ))}
        </nav>
        <div className="sidebar-bottom">
          <div
            className={`privacy ${protection.secure === null ? "unknown" : protection.secure ? "protected" : "unprotected"}`}
            title={protection.detail}
            aria-live="polite"
          >
            <Shield size={15} />
            <span>
              <span className="protection-heading">
                {protectionLabel(protection)}
                {protectionChecking && data?.running && data.status === "Connected" && (
                  <RefreshCw
                    size={12}
                    className="spin protection-check-spinner"
                    aria-label="Проверка защиты"
                  />
                )}
              </span>
              <small>{protection.detail}</small>
              {protection.secure === null && protection.lastConfirmedAt && (
                <small>Последнее подтверждение: {new Date(protection.lastConfirmedAt * 1000).toLocaleString("ru-RU")}</small>
              )}
            </span>
          </div>
          <div className="version">
            <span>atlas by TLQ</span>
            {availableUpdate ? (
              <button
                className="sidebar-update"
                title={updateError || `Обновить до Atlas ${availableUpdate.version}`}
                disabled={updateStatus === "downloading" || updateStatus === "installing"}
                onClick={() => { setPage("Updates"); void installUpdate(); }}
              >
                {updateStatus === "downloading" ? "Загрузка…" : updateStatus === "installing" ? "Установка…" : "Обновить"}
              </button>
            ) : <span>{versionLabel}</span>}
          </div>
        </div>
      </aside>
      <div className="content">
        <header className="topbar">
          <span>
            Атлас <ChevronRight size={13} /> <strong>{pageNames[page]}</strong>
          </span>
          <span className="top-status">
            <ConnectionIndicator status={indicator} />
          </span>
        </header>
        <main>
          {page === "Updates" && (
            <>
              {header("", "Обновления", "")}
              <section className="settings-section update-settings">
                <h2>Текущая версия</h2>
                <p>{versionLabel || "Версия недоступна"}</p>
                <p>Автоматическая проверка при запуске и каждые 6 часов.</p>
                <button
                  disabled={!native || updateCheckStatus === "checking" || updateStatus === "downloading" || updateStatus === "installing"}
                  onClick={() => void checkUpdatesNow.current?.()}
                >
                  <RefreshCw size={16} className={updateCheckStatus === "checking" ? "spin" : undefined} />
                  {updateCheckStatus === "checking" ? "Проверяем…" : "Проверить обновления"}
                </button>
                <p role="status" aria-live="polite">
                  {updateCheckStatus === "checking" ? "Проверяем GitHub…"
                    : updateCheckStatus === "current" ? "Установлена последняя версия."
                    : updateCheckStatus === "available" ? `Доступна новая версия: ${availableUpdate?.version}.`
                    : updateCheckStatus === "error" ? "Не удалось проверить обновления. Проверьте подключение к GitHub и повторите попытку."
                    : "Проверка ещё не выполнена."}
                </p>
                {updateCheckError && <details className="update-error-details"><summary>Подробности ошибки</summary><p>{updateCheckError}</p></details>}
                <p>Последняя проверка: {updateCheckedAt ? new Date(updateCheckedAt).toLocaleString("ru-RU") : "ещё не выполнялась"}</p>
              </section>
            </>
          )}
          {page === "Updates" && availableUpdate && (
            <section className="update-banner" aria-live="polite">
              <div className="update-copy">
                <Download size={18} />
                <div>
                  <strong>Доступно обновление Atlas {availableUpdate.version}</strong>
                  <p>
                    {updateStatus === "downloading"
                      ? (updateProgress === 100 ? "Загружено 100%. Проверяем подпись установщика…" : `Загрузка обновления: ${updateProgress}%`)
                      : updateStatus === "installing"
                        ? "Установка обновления…"
                        : updateError || "Можно скачать и установить новую версию."}
                  </p>
                  {(updateStatus === "downloading" || updateStatus === "installing") && (
                    <div className="update-progress" role="progressbar" aria-label="Загрузка обновления"
                      aria-valuemin={0} aria-valuemax={100} aria-valuenow={updateProgress}>
                      <span style={{ width: `${updateProgress}%` }} />
                    </div>
                  )}
                </div>
              </div>
              <button
                className="primary"
                disabled={updateStatus === "downloading" || updateStatus === "installing"}
                onClick={() => void installUpdate()}
              >
                {updateStatus === "downloading" || updateStatus === "installing" ? (
                  <LoaderCircle className="spin" size={16} />
                ) : (
                  <Download size={16} />
                )}
                {updateStatus === "error" ? "Повторить" : "Обновить"}
              </button>
            </section>
          )}
          {page === "Rules" && s && header("", "Правила", "")}
          <RuleChecks
            revision={data?.revision}
            diagnosticEpoch={data?.diagnosticEpoch}
            key={s?.routingMode ?? "rule"}
            settings={s}
            connected={connected}
            visible={page === "Rules"}
            refresh={refresh}
          />
          {data?.guardActive && !connected && (
            <div className="alert" role="alert">
              <span>VPN недоступен. Защита блокирует сеть.</span>
              <button
                disabled={busy}
                onClick={() => run(() => act("disconnect"))}
              >
                Отключить защиту
              </button>
            </div>
          )}
          {data?.status === "CleanupError" && (
            <div className="alert" role="alert">
              <span>{data.error ?? "Очистка сети Atlas не завершена."}</span>
              <button disabled={busy} onClick={() => run(() => act("disconnect"))}>
                Повторить безопасное восстановление
              </button>
            </div>
          )}
          {data?.controlError && <div className="alert" role="status"><span>{data.controlError}</span></div>}
          {error && (
            <div role="alert" className="alert">
              <span>{error}</span>
              <button aria-label="Закрыть ошибку" onClick={() => setError("")}>
                <X size={16} />
              </button>
            </div>
          )}
          {!data ? (
            <>
              {header(
                "ATLAS FOR WINDOWS",
                "Всё начинается с подключения.",
                "Ваше пространство для безопасного и управляемого интернета.",
              )}
              {empty(
                native ? "Загрузка приложения…" : "Откройте приложение Atlas",
                native
                  ? "Подключаемся к локальным службам."
                  : "Управление VPN доступно в установленном Windows-приложении.",
              )}
            </>
          ) : (
            <>
              {page === "Dashboard" && (
                <>
                  {header(
                    "YOUR NETWORK, YOUR RULES",
                    "Интернет. На ваших условиях.",
                    "Одно подключение. Полный контроль над каждым маршрутом.",
                    <button onClick={() => setPage("Diagnostics")}>
                      <Stethoscope size={16} />
                      Диагностика
                    </button>,
                  )}
                  <section
                    className={`connection-hero ${connected ? "is-connected" : ""}`}
                  >
                    <div className="hero-top">
                      <span className="badge">
                        <i className={connected ? "dot online" : "dot"} />
                        {initializing ? "ПОДГОТОВКА…" : connecting ? "ПОДКЛЮЧЕНИЕ…" : data.status === "Stopping" ? "ОТКЛЮЧЕНИЕ…" : connected
                          ? (recovering ? "ПРОВЕРКА И ВОССТАНОВЛЕНИЕ" : "ТУННЕЛЬ ЗАПУЩЕН")
                          : protectedPause
                            ? "ЗАЩИЩЁННАЯ ПАУЗА"
                          : data.status === "Error"
                            ? "ОШИБКА ПОДКЛЮЧЕНИЯ"
                            : "ГОТОВ К ПОДКЛЮЧЕНИЮ"}
                      </span>
                      <span className="muted">
                        {s?.mode === "tun"
                          ? "Вся система · TUN"
                          : "Системный прокси"}{" "}
                        <Shield size={14} />
                      </span>
                    </div>
                    <div className="hero-main">
                      <button
                        aria-label={
                          connecting ? "Отменить подключение" : connected || protectedPause ? "Отключить VPN" : "Подключить VPN"
                        }
                        className="power"
                        disabled={initializing || disconnecting || data.status === "Disconnecting" || (!canDisconnect && (busy || !servers.length || data.status === "CleanupError"))}
                        onClick={() =>
                          run(() =>
                            act(
                              connected || connecting || data?.guardActive || data?.desiredConnected
                                ? "disconnect"
                                : "connect",
                            ),
                          )
                        }
                      >
                        {busy ? (
                          <LoaderCircle className="spin" size={32} />
                        ) : (
                          <Power size={32} strokeWidth={1.4} />
                        )}
                      </button>
                      <div>
                        <h2>{initializing ? "Подготовка сети…" : connecting ? "Подключение…" : data.status === "WaitingForNetwork" ? "Ожидание сети…" : data.status === "Stopping" ? "Отключение…" : connected ? transferStatus : protectedPause ? "Защищённая пауза" : "Отключено"}</h2>
                        <p>
                          {connected
                            ? protection.detail
                            : protectedPause
                              ? "VPN восстанавливается; прямой обход заблокирован. Нажмите «Отключить», чтобы вернуть обычную сеть."
                            : "Выберите сервер и подключитесь"}
                        </p>
                        {recovering && data.recovery?.knownIngressHosts !== undefined && data.recovery.knownIngressHosts < 2 &&
                          <p>В профилях нет двух известных разных точек входа VPN.</p>}
                      </div>
                      <button
                        className="primary connect-btn"
                        disabled={initializing || disconnecting || data.status === "Disconnecting" || (!canDisconnect && (busy || !servers.length || data.status === "CleanupError"))}
                        onClick={() =>
                          run(() =>
                            act(
                              connected || connecting || data?.guardActive || data?.desiredConnected
                                ? "disconnect"
                                : "connect",
                            ),
                          )
                        }
                      >
                        {connecting || (!connected && data?.desiredConnected) ? "Отменить" : connected || protectedPause ? "Отключить" : "Подключить"}
                        <ArrowUpRight size={17} />
                      </button>
                    </div>
                    <div className="hero-details">
                      <div>
                        <small>ТЕКУЩИЙ СЕРВЕР</small>
                        <button
                          className="text-button"
                          onClick={() => setPage("Servers")}
                        >
                          <Globe2 size={16} />
                          {s?.selected === "AUTO"
                            ? "Автоматический выбор"
                            : s?.selected && serverDisplayName(s.selected)}
                          <ChevronRight size={14} />
                        </button>
                      </div>
                      <div>
                        <small>ПУБЛИЧНЫЙ IP</small>
                        <button
                          className="text-button"
                          disabled={!connected}
                          onClick={() =>
                            run(async () => {
                              try {
                                setPublicIp(
                                  (await request<{ ip: string }>("public_ip"))
                                    .ip,
                                );
                              } catch (e) {
                                setError(String(e));
                              }
                            })
                          }
                        >
                          {publicIp || "Проверить IP"}
                          <ArrowUpRight size={14} />
                        </button>
                      </div>
                      <div>
                        <small>ВРЕМЯ СЕССИИ</small>
                        <span>
                          {connected
                            ? `${Math.floor(data.duration / 3600)
                                .toString()
                                .padStart(
                                  2,
                                  "0",
                                )}:${Math.floor(data.duration / 60) % 60 < 10 ? "0" : ""}${Math.floor(data.duration / 60) % 60}:${(data.duration % 60).toString().padStart(2, "0")}`
                            : "—"}
                        </span>
                      </div>
                    </div>
                  </section>
                  <DashboardTools connected={connected} settings={s} revision={data?.revision} diagnosticEpoch={data?.diagnosticEpoch} busy={busy} save={save} samples={samples} traffic={traffic} memory={memory} connections={connections.length} error={trafficError} />
                  <section className="section">
                    <div className="default-route">
                      <span>
                        <Globe2 size={15} />
                        Остальной трафик
                      </span>
                      <span>Если ни одно правило не совпало</span>
                      {s && (
                        <RouteSelect
                          value={s.defaultRoute}
                          onChange={(r) =>
                            run(() => save({ ...s, defaultRoute: r }))
                          }
                        />
                      )}
                    </div>
                  </section>
                  {!servers.length && (
                    <div className="onboarding">
                      <div>
                        <span className="eyebrow">ПЕРВЫЙ ШАГ</span>
                        <h2>Добавьте вашу подписку.</h2>
                        <p>
                          Добавьте HTTPS-подписку или VLESS-ключ. Atlas
                          загрузит и проверит серверы.
                        </p>
                      </div>
                      {addButton}
                    </div>
                  )}
                </>
              )}
              {page === "Servers" && (
                <>
                  {header(
                    "GLOBAL NETWORK",
                    "Найдите свой маршрут.",
                    "Серверы из ваших подписок. Доступность проверяется через Mihomo.",
                    <ServerRefreshButton count={servers.length} checking={testingAll} onRefresh={() => void testAll()} />,
                  )}
                  <div className="toolbar">
                    {search}
                    <button
                      className={onlyFavorites ? "selected" : ""}
                      onClick={() => setOnlyFavorites(!onlyFavorites)}
                    >
                      <Star size={16} />
                      Избранное
                    </button>
                    <button onClick={() => setSortLatency(!sortLatency)}>
                      {sortLatency ? "Задержка ↑" : "По порядку"}
                    </button>
                  </div>
                  <div className="auto-options">
                    {(["AUTO", "FAILOVER"] as const).map((n) => (
                      <button
                        key={n}
                        className={(s?.selectedNodeId ?? s?.selected) === n ? "selected" : ""}
                        onClick={() =>
                          s && run(() => act("select", serverSelectionPayload(n)))
                        }
                      >
                        <Wifi size={20} />
                        <span>
                          <strong>
                            {n === "AUTO"
                              ? "Автоматический выбор"
                              : "Резервное переключение"}
                          </strong>
                          <small>
                            Текущий сервер — каждые 10 с · поиск выше {s?.autoSearchPingMs ?? 150} мс
                          </small>
                        </span>
                        {(s?.selectedNodeId ?? s?.selected) === n && <Check size={17} />}
                      </button>
                    ))}
                  </div>
                  {s && !["AUTO", "FAILOVER"].includes(s.selectedNodeId ?? s.selected) && (
                    <p className="server-selection-note">
                      Ручной выбор: сервер закреплён. Для автоматической замены при отказе включите «Резервное переключение».
                    </p>
                  )}
                  {servers.length ? (
                    <div className="server-grid">                      {servers
                        .filter(
                          (n) =>
                            n.name
                              .toLowerCase()
                              .includes(query.toLowerCase()) &&
                            (!onlyFavorites || isFavorite(s?.favorites ?? [], n)),
                        )
                        .sort((a, b) =>
                          sortLatency
                            ? latencyRank(latencies[a.name]) - latencyRank(latencies[b.name])
                            : 0,
                        )
                        .map((n) => (
                          <ServerCard
                            key={n.nodeId ?? n.name} server={n}
                            selected={isServerSelected(s, n) || (connected && activeServer === n.name)}
                            favorite={isFavorite(s?.favorites ?? [], n)}
                            latency={latencies[n.name]} disabled={busy}
                            testing={latencies[n.name]?.pending === true || latencies[n.name]?.status === "testing"}
                            onSelect={() => s && run(() => act("select", serverSelectionPayload(n)))}
                            onTest={() => run(() => test(n.name))}
                            onFavorite={() => s && run(() => act("favorite", { nodeId: n.nodeId, enabled: !isFavorite(s.favorites, n) }))}
                          />
                        ))}
                    </div>
                  ) : (
                    empty(
                      "Нет серверов",
                      "Добавьте URL-подписку или VLESS-ключ.",
                      addButton,
                    )
                  )}
                  <p className="footnote">
                    Для измерения задержки запустите подключение. Показатели не
                    рассчитываются и не подставляются заранее.
                  </p>
                </>
              )}
              {page === "Rules" && s && (
                <RulesPanel settings={s} save={save} refresh={refresh} />
              )}
              {page === "Subscriptions" && (
                <>
                  {header(
                    "YOUR PROVIDERS",
                    "Одна ссылка. Вся сеть.",
                    "Секретные URL хранятся в Windows Credential Manager.",
                    addButton,
                  )}
                  {subscriptions.length ? (
                    <div className="list">
                      {subscriptions.map((sub) => (
                        <div className="subscription-entry" key={sub.id}>
                          <span className="subscription-type-badge">{sourceLabels[sub.source ?? "URL"].title}</span>
                          <SubscriptionCard sub={sub}
                          refreshing={data?.refreshingSubscriptions?.includes(sub.id) ?? false}
                          canDelete={!busy && !connected}
                          rename={async (name) => {
                            await request<Snapshot>("subscription_rename", { id: sub.id, name });
                            await refresh();
                          }}
                          saveUserAgent={async (userAgent) => {
                            await request<Snapshot>("subscription_user_agent", { id: sub.id, userAgent });
                            await refresh();
                          }}
                          refresh={async () => {
                            await request<Snapshot>("subscription_refresh", { id: sub.id });
                            await refresh();
                          }}
                          remove={() => run(() => act("subscription_delete", { id: sub.id }))}
                          />
                        </div>
                      ))}
                    </div>
                  ) : (
                    empty(
                      "Нет подписок",
                      "Добавьте URL-подписку или VLESS-ключ.",
                      addButton,
                    )
                  )}
                </>
              )}
              {page === "Connections" && (
                <>
                  {header(
                    "LIVE ACTIVITY",
                    "У каждого соединения есть история.",
                    "Нажмите на соединение, чтобы увидеть сработавшее правило.",
                  )}
                  {search}
                  {!connected ? (
                    empty(
                      "Соединение не запущено",
                      "Подключитесь, чтобы просматривать текущий трафик.",
                    )
                  ) : connections.length ? (
                    <div className="table-wrap">
                      <table>
                        <thead>
                          <tr>
                            <th>Приложение</th>
                            <th>Домен / IP</th>
                            <th>Протокол</th>
                            <th>IP</th>
                            <th>↓ / ↑</th>
                            <th>Правило</th>
                            <th>Маршрут</th>
                            <th>Сервер</th>
                          </tr>
                        </thead>
                        <tbody>
                          {connections
                            .filter((c) =>
                              JSON.stringify(c.metadata)
                                .toLowerCase()
                                .includes(query.toLowerCase()),
                            )
                            .map((c) => (
                              <tr
                                tabIndex={0}
                                key={c.id}
                                onClick={() => setInspection(c)}
                                onKeyDown={(e) =>
                                  e.key === "Enter" && setInspection(c)
                                }
                              >
                                <td>{c.metadata.process || "—"}</td>
                                <td>
                                  <strong>{c.metadata.host || "—"}</strong>
                                  <small>{c.metadata.destinationIP}</small>
                                </td>
                                <td>{c.metadata.network.toUpperCase()}</td>
                                <td>
                                  {c.metadata.destinationIP
                                    ? c.metadata.destinationIP.includes(":")
                                      ? "IPv6"
                                      : "IPv4"
                                    : "—"}
                                </td>
                                <td>
                                  {bytes(c.download)} / {bytes(c.upload)}
                                </td>
                                <td>
                                  {c.rule}
                                  <small>{c.rulePayload}</small>
                                </td>
                                <td>{connectionRoute(c)}</td>
                                <td>
                                  {c.chains
                                    .filter(
                                      (v) =>
                                        ![
                                          "ATLAS",
                                          "AUTO",
                                          "FAILOVER",
                                          "DIRECT",
                                          "REJECT",
                                        ].includes(v),
                                    )
                                    .join(" → ") || "—"}
                                </td>
                              </tr>
                            ))}
                        </tbody>
                      </table>
                    </div>
                  ) : (
                    empty("Ожидаем трафик", "Откройте сайт или приложение.")
                  )}
                </>
              )}
              {page === "DNS" && s && (
                <>
                  {header(
                    "NAME RESOLUTION",
                    "Начните с правильного адреса.",
                    "Настройте DNS, который использует Mihomo.",
                  )}
                  <section className="settings-section">
                    <h2>DNS-серверы</h2>
                    <p>
                      IP-адреса, DNS over HTTPS или DNS over TLS. По одному
                      адресу на строку.
                    </p>
                    <textarea
                      value={dnsText}
                      onChange={(e) => setDnsText(e.target.value)}
                      rows={4}
                    />
                    <Toggle
                      title="IPv6"
                      text="Разрешить IPv6 в ядре и DNS"
                      value={s.dns.ipv6}
                      onChange={(v) =>
                        run(() => save({ ...s, dns: { ...s.dns, ipv6: v } }))
                      }
                    />
                    <Toggle
                      title="Fake-IP"
                      text="Сопоставлять домены с виртуальными IP для маршрутизации"
                      value={s.dns.fakeIp}
                      onChange={(v) =>
                        run(() => save({ ...s, dns: { ...s.dns, fakeIp: v } }))
                      }
                    />
                    <div className="actions">
                      <button
                        onClick={() =>
                          setDnsText(
                            "https://1.1.1.1/dns-query\nhttps://dns.google/dns-query",
                          )
                        }
                      >
                        По умолчанию
                      </button>
                      <button
                        className="primary"
                        disabled={busy}
                        onClick={() =>
                          run(() =>
                            save({
                              ...s,
                              dns: {
                                ...s.dns,
                                servers: dnsText
                                  .split("\n")
                                  .map((x) => x.trim())
                                  .filter(Boolean),
                              },
                            }),
                          )
                        }
                      >
                        Применить DNS
                      </button>
                    </div>
                    <p className="footnote">
                      В режиме системного прокси приложения могут выполнять
                      собственные DNS-запросы вне Mihomo. Этот режим не
                      обеспечивает системную защиту от DNS-утечек.
                    </p>
                  </section>
                </>
              )}
              {page === "Diagnostics" && (
                <>
                  {header(
                    "NETWORK HEALTH",
                    "Проверьте соединение.",
                    "",
                    <button
                      className="primary"
                      disabled={busy || protectionChecking}
                      onClick={() => { void protectionSchedule.current?.checkNow(); }}
                    >
                      <Stethoscope size={16} />
                      Запустить проверку
                    </button>,
                  )}
                  <section className="settings-section">
                    <h2>Отчёт для разбора сбоя</h2>
                    <p className={poolHealth.phase === "all_timeout" || poolHealth.phase === "local_error" || poolHealth.phase === "degraded" ? "pool-error" : ""} role="status">{poolHealth.text}</p>
                    <button disabled={!connected || poolHealth.phase === "checking" || poolHealth.phase === "refreshing"} onClick={checkPool}>Проверить все подписки и восстановить</button>
                    <p>История до сбоя, журналы ядра, маршруты, DNS, DHCP и фильтры Windows. При сохранении выполняются короткие сетевые проверки через разные пути и выборку VPN-узлов. Сохраните отчёт во время сбоя, до перезагрузки.</p>
                    <p className="footnote">Ключи и ссылки подписок скрываются. Локальные IP-адреса и названия адаптеров остаются в отчёте.</p>
                    <button disabled={reportBusy} onClick={async () => {
                      setReportBusy(true);
                      setReportSaved(false);
                      try {
                        const result = await request<{ saved: boolean }>("diagnostics_export", { poolHealth });
                        setReportSaved(result.saved);
                      } catch (error) {
                        setError(String(error));
                      } finally {
                        setReportBusy(false);
                      }
                    }}>
                      {reportBusy ? "Собираем отчёт…" : "Скачать отчёт TXT"}
                    </button>
                    <p role="status">{reportSaved ? "Отчёт сохранён." : reportBusy ? "Выберите файл для сохранения. Сбор данных — до 90 секунд; недоступные проверки будут отмечены в TXT." : ""}</p>
                  </section>
                  <LanDiagnostics />
                  {checks.length ? (
                    <div className="list">
                      {checks.map((c) => (
                        <div className="diagnostic-row" data-result={c.ok === null ? "unknown" : c.ok ? "success" : "failure"} key={c.name}>
                          <span className={c.ok ? "checkmark" : "failed"}>
                            {c.ok === null ? (
                              "—"
                            ) : c.ok ? (
                              <Check size={19} />
                            ) : (
                              <X size={19} />
                            )}
                          </span>
                          <div>
                            <strong>{c.name}</strong>
                            <small>{c.detail}</small>
                          </div>
                          <span>
                            {c.ok === null
                              ? "Не подтверждено"
                              : c.ok
                                ? "Успешно"
                                : "Проблема"}
                          </span>
                        </div>
                      ))}
                    </div>
                  ) : (
                    empty(
                      "Понятный ответ вместо догадок",
                      "Проверка ядра, туннеля, IPv4/IPv6, UDP и перехвата DNS. Для проверки сетевого пути используются внешние контрольные адреса.",
                    )
                  )}
                </>
              )}
              {page === "Logs" && (
                <>
                  {header(
                    "ACTIVITY LOG",
                    "Что происходит внутри.",
                    "События приложения. URL подписок и учётные данные не записываются.",
                    <div className="actions">
                      <button
                        onClick={() => download("atlas-logs.json", data.logs)}
                      >
                        <Download size={16} />
                        Экспорт
                      </button>
                      <button onClick={() => run(() => act("clear_logs"))}>
                        Очистить
                      </button>
                    </div>,
                  )}
                  <div className="toolbar">
                    {search}
                    <select
                      value={logLevel}
                      onChange={(e) => setLogLevel(e.target.value)}
                    >
                      {["ALL", "INFO", "WARNING", "ERROR", "DEBUG"].map((l) => (
                        <option key={l} value={l}>
                          {{
                            ALL: "Все",
                            INFO: "Информация",
                            WARN: "Предупреждения",
                            ERROR: "Ошибки",
                          }[l] ?? l}
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="log-view">
                    {data.logs
                      .filter(
                        (l) =>
                          (logLevel === "ALL" || l.level === logLevel) &&
                          l.message.toLowerCase().includes(query.toLowerCase()),
                      )
                      .map((l, i) => (
                        <div key={i}>
                          <time>
                            {new Date(l.time * 1000).toLocaleTimeString()}
                          </time>
                          <span className={`log-${l.level}`}>
                            {{
                              INFO: "Информация",
                              WARN: "Предупреждение",
                              ERROR: "Ошибка",
                            }[l.level] ?? l.level}
                          </span>
                          <span>{l.message}</span>
                        </div>
                      ))}
                    {!data.logs.length && (
                      <p className="muted">Событий пока нет.</p>
                    )}
                  </div>
                </>
              )}
              {page === "Settings" && s && (
                <>
                  {header(
                    "MAKE IT YOURS",
                    "Всё под вашим контролем.",
                    "Настройки сохраняются локально и применяются после проверки.",
                  )}
                  <section className="settings-section">
                    <h2>Режим подключения</h2>
                    <div className="setting-row">
                      <div>
                        <strong>Сетевой стек</strong>
                        <p>Mixed использует TCP Windows; gVisor обрабатывает TCP внутри ядра. Для смены отключите VPN.</p>
                      </div>
                      <select
                        aria-label="Сетевой стек"
                        value={s.tunStack ?? "gvisor"}
                        disabled={connected || busy || data.status === "Connecting" || data.status === "Disconnecting"}
                        onChange={(e) => run(() => save({ ...s, tunStack: e.target.value as "gvisor" | "mixed" }))}
                      >
                        <option value="gvisor">gVisor</option>
                        <option value="mixed">Mixed</option>
                      </select>
                    </div>
                    <select
                      aria-label="Режим подключения"
                      value={s.mode}
                      disabled={connected || busy}
                      onChange={(e) =>
                        run(() => save({ ...s, mode: e.target.value }))
                      }
                    >
                      <option value="tun">Вся система · TUN</option>
                    </select>
                  </section>
                  <section className="settings-section">
                    <h2>Внешний вид</h2>
                    <div className="setting-row">
                      <div>
                        <strong>Тема оформления</strong>
                        <p>Светлая, тёмная или системная</p>
                      </div>
                      <select
                        value={s.theme}
                        onChange={(e) =>
                          run(() => save({ ...s, theme: e.target.value }))
                        }
                      >
                        <option value="system">Системная</option>
                        <option value="light">Светлая</option>
                        <option value="dark">Тёмная</option>
                      </select>
                    </div>
                  </section>
                  <section className="settings-section">
                    <h2>Автопереключение</h2>
                    <div className="setting-row">
                      <div>
                        <strong>Искать быстрее при пинге выше</strong>
                        <p>Порог в мс для автоматического выбора и резервного переключения.</p>
                      </div>
                      <input
                        aria-label="Порог поиска более быстрого сервера, мс"
                        type="number" min={1} max={5000} step={1}
                        onKeyDown={e => { if (e.key === "Enter") e.currentTarget.blur(); }}
                        key={s.autoSearchPingMs ?? 150}
                        defaultValue={s.autoSearchPingMs ?? 150}
                        onBlur={(e) => {
                          const value = e.currentTarget.valueAsNumber;
                          if (!Number.isInteger(value) || value < 1 || value > 5000) {
                            e.currentTarget.value = String(s.autoSearchPingMs ?? 150);
                            return;
                          }
                          if (value !== s.autoSearchPingMs)
                            run(() => save({ ...s, autoSearchPingMs: value }));
                        }}
                      />
                    </div>
                    {connected && ["AUTO", "FAILOVER"].includes(s.selected) && s.routingMode !== "direct" &&
                      data.recovery?.active?.name === activeServer && data.recovery?.active?.alive && data.recovery.active.ageMs < 30000 && data.recovery.active.delay != null &&
                      <p>Последняя проверка службы — {data.recovery.active.delay} мс. Подтверждений превышения — {Math.min(data.recovery.active.slowSamples ?? 0, data.recovery.active.requiredSlowSamples ?? 3)} из {data.recovery.active.requiredSlowSamples ?? 3}.</p>}
                    <p>В карточке сервера показан отдельный HTTP-замер. Для автовыбора служба каждые 10 секунд проверяет задержку, чередуя два HTTPS-адреса. После трёх подтверждений превышения она ищет сервер с задержкой в пределах порога включительно и проверяет передачу данных. Если замены нет, текущее соединение сохраняется. При тайм-ауте поиск начинается сразу.</p>
                  </section>
                  <section className="settings-section">
                    <h2>Запуск</h2>
                    {data.startupStatus?.error && <p className="error">{data.startupStatus.error}</p>}
                    {data.startupStatus?.desired && !data.startupStatus.effective && <p className="error">
                      {data.startupStatus.disabledByWindows ? "Автозапуск отключён в Windows. Включите его в Диспетчере задач, если хотите запускать Atlas автоматически." : "Регистрация автозапуска не подтверждена."}
                    </p>}
                    <Toggle
                      title="Запускать с Windows"
                      text="Автозапуск после входа в вашу учётную запись"
                      value={s.startup.launchWithWindows}
                      onChange={(v) =>
                        run(() =>
                          save({
                            ...s,
                            startup: { ...s.startup, launchWithWindows: v },
                          }),
                        )
                      }
                    />
                    <Toggle
                      title="Подключаться при запуске"
                      text="Подключаться к VPN при каждом запуске Atlas"
                      value={s.startup.autoConnect}
                      onChange={(v) =>
                        run(() =>
                          save({
                            ...s,
                            startup: { ...s.startup, autoConnect: v },
                          }),
                        )
                      }
                    />
                    <Toggle
                      title="Запускать в трее"
                      text="Запускать без показа главного окна"
                      value={s.startup.startInTray}
                      onChange={(v) =>
                        run(() =>
                          save({
                            ...s,
                            startup: { ...s.startup, startInTray: v },
                          }),
                        )
                      }
                    />
                    <Toggle
                      title="Восстанавливать подключение"
                      text="Восстановить ранее активный VPN, если вы не нажимали «Отключить»"
                      value={s.startup.restoreConnection}
                      onChange={(v) =>
                        run(() =>
                          save({
                            ...s,
                            startup: { ...s.startup, restoreConnection: v },
                          }),
                        )
                      }
                    />
                    <div className="setting-row">
                      <div>
                        <strong>Задержка автоподключения</strong>
                        <p>Ожидание после готовности приложения; ручное подключение — без задержки</p>
                      </div>
                      <select
                        value={s.startup.delaySeconds}
                        onChange={(e) =>
                          run(() =>
                            save({
                              ...s,
                              startup: {
                                ...s.startup,
                                delaySeconds: Number(e.target.value),
                              },
                            }),
                          )
                        }
                      >
                        {[0, 1, 3, 5, 10, 15, 30].map((n) => (
                          <option key={n} value={n}>
                            {n} сек.
                          </option>
                        ))}
                      </select>
                    </div>
                  </section>
                  <section className="settings-section">
                    <h2>Резервные копии</h2>
                    <p>
                      Перед изменениями сохраняются предыдущие настройки. До 20
                      версий, защищённых Windows DPAPI.
                    </p>
                    <div className="actions">
                      <button
                        disabled={busy}
                        onClick={() => run(() => act("rollback"))}
                      >
                        <RefreshCw size={16} />
                        Восстановить предыдущую версию
                      </button>
                      <button
                        onClick={() =>
                          run(async () =>
                            download(
                              "atlas-settings.json",
                              await request("export"),
                            ),
                          )
                        }
                      >
                        <Download size={16} />
                        Экспорт без секретов
                      </button>
                    </div>
                  </section>
                  <section className="settings-section">
                    <h2>Об этой сборке</h2>
                    <p>Atlas {versionLabel} · Mihomo 1.19.29 · сборка {data?.buildId ?? "неизвестна"}</p>
                  </section>
                </>
              )}
            </>
          )}
        </main>
        <footer className="main-footer">
          <span>
            <Shield size={13} />
            Локально. Приватно. Под вашим контролем.
          </span>
          <span>Ядро Mihomo</span>
        </footer>
      </div>
      {adding && (
        <div className="overlay">
          <section
            className="dialog"
            role="dialog"
            aria-modal="true"
            aria-label="Новая подписка"
          >
            <div className="section-head">
              <h2>Добавить подписку</h2>
              <button aria-label="Закрыть" onClick={() => setAdding(false)}>
                <X size={18} />
              </button>
            </div>
            <label>
              Тип подписки
              <select autoFocus value={source} disabled={busy}
                onChange={e => { setSource(e.target.value as SubscriptionSource); setUrl(""); setError(""); }}>
                <option value="URL">URL-подписка</option>
                <option value="VLESS">VLESS-ключ</option>
              </select>
            </label>
            <p>{sourceLabels[source].hint}</p>
            <label>
              Название
              <input
                disabled={busy}
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="Моя подписка"
              />
            </label>
            <label>
              {sourceLabels[source].input}
              <input
                type="password"
                autoComplete="off"
                spellCheck={false}
                disabled={busy}
                value={url}
                onChange={(e) => setUrl(e.target.value)}
                placeholder={sourceLabels[source].placeholder}
                aria-invalid={!!url.trim() && !validSubscriptionInput(source, url)}
              />
            </label>
            <p className="footnote">
              <Shield size={14} />
              Ссылка или ключ хранится в диспетчере учётных данных Windows.
              Никому не передавайте эти данные.
            </p>
            {error && <p className="error">{error}</p>}
            <footer>
              <button onClick={() => setAdding(false)}>Отмена</button>
              <button
                disabled={busy || !validSubscriptionInput(source, url) || !name.trim()}
                className="primary"
                onClick={() =>
                  run(async () => {
                    if (!validSubscriptionInput(source, url) || !name.trim()) return;
                    await act("subscription_add", { name: name.trim(), url: url.trim(), source });
                    setUrl("");
                    setName("");
                    setAdding(false);
                  })
                }
              >
                {busy ? (
                  <>
                    <LoaderCircle size={16} className="spin" />
                    Проверка…
                  </>
                ) : (
                  "Добавить подписку"
                )}
              </button>
            </footer>
          </section>
        </div>
      )}
      {inspection && (
        <div className="overlay">
          <section
            className="dialog"
            role="dialog"
            aria-label="Маршрут соединения"
            aria-modal="true"
          >
            <div className="section-head">
              <h2>Почему этот маршрут?</h2>
              <button aria-label="Закрыть" onClick={() => setInspection(null)}>
                <X size={18} />
              </button>
            </div>
            {Object.entries({
              Запрос:
                inspection.metadata.host || inspection.metadata.destinationIP,
              Процесс: inspection.metadata.process || "Не определён",
              Путь: inspection.metadata.processPath || "Не определён",
              "Сработавшее правило": `${inspection.rule}: ${inspection.rulePayload}`,
              Группа:
                s?.groups.find(
                  (g) =>
                    g.enabled &&
                    g.rules.some(
                      (r) =>
                        r.value === inspection.rulePayload &&
                        r.kind.replaceAll("-", "").toLowerCase() ===
                          inspection.rule.replaceAll("-", "").toLowerCase(),
                    ),
                )?.name || "По умолчанию",
              Маршрут: inspection.chains.join(" → "),
              Начало: new Date(inspection.start).toLocaleString(),
            }).map(([k, v]) => (
              <div className="setting-row" key={k}>
                <span className="muted">{k}</span>
                <strong>{v}</strong>
              </div>
            ))}
            {s && (
              <ConnectionRules
                connection={inspection}
                settings={s}
                save={save}
                onDone={() => {
                  setInspection(null);
                  setPage("Rules");
                }}
              />
            )}
            <footer>
              <button
                onClick={() =>
                  run(async () => {
                    await request("close_connection", { id: inspection.id });
                    setInspection(null);
                  })
                }
              >
                Закрыть соединение
              </button>
            </footer>
          </section>
        </div>
      )}
    </div>
  );
}
function Toggle({
  title,
  text,
  value,
  onChange,
}: {
  title: string;
  text: string;
  value: boolean;
  onChange: (v: boolean) => void;
}) {
  return (
    <div className="setting-row">
      <div>
        <strong>{title}</strong>
        <p>{text}</p>
      </div>
      <button
        role="switch"
        aria-checked={value}
        aria-label={title}
        className={`toggle ${value ? "on" : ""}`}
        onClick={() => onChange(!value)}
      >
        <span />
      </button>
    </div>
  );
}
createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
