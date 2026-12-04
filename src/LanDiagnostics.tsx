import { useEffect, useRef, useState, type CSSProperties } from "react";
import { download, request } from "./api";
import "./lan-diagnostics.css";
import { collectAndDownload } from "./lanCapture";
import { LanManagement } from "./LanManagement";
import { LanRulesBroadcast } from "./LanRulesBroadcast";
import { LanTrustedNetworks } from "./LanTrustedNetworks";
import { confirmedPeers, visiblePresence, type PresenceDevice } from "./lanPresence";

type Peer = {
  id: string;
  address: string;
  name: string;
  reported_name: string;
  last_seen: number;
};
type State = {
  id: string;
  name: string;
  enabled: boolean;
  allowChanges?: boolean;
  peers: Peer[];
  pendingAddresses?: string[];
  pendingErrors?: Record<string, string>;
  listenerError?: string;
  legacySyncWarning?: string;
  discoveryError?: string;
  presenceServer?: string;
  presenceEnabled?: boolean;
  presenceDevices?: PresenceDevice[];
  presenceError?: string;
  port: number;
};
type Report = {
  deviceId: string;
  name: string;
  at: number;
  status?: string;
  selected?: string;
  version?: string;
  captureRunning?: boolean;
  captureCompletedAt?: number;
  captureId?: string;
  captureError?: string;
  schema?: number;
  history?: unknown;
};
export function LanDiagnostics() {
  const [configured, setConfigured] = useState<boolean>(),
    [confirmation, setConfirmation] = useState(""),
    [password, setPassword] = useState(""),
    [token, setToken] = useState("");
  const [state, setState] = useState<State>(),
    [localName, setLocalName] = useState(""),
    [presenceServer, setPresenceServer] = useState(""),
    [address, setAddress] = useState("");
  const [error, setError] = useState(""),
    [busy, setBusy] = useState(false),
    [report, setReport] = useState<Report>();
  const [tigerEggOpen, setTigerEggOpen] = useState(false);
  const [recovering, setRecovering] = useState(false);
  const [capturing, setCapturing] = useState<string>();
  const [savedPath, setSavedPath] = useState("");
  const [managedPeer, setManagedPeer] = useState<Peer>();
  const [cached, setCached] = useState(false),
    [online, setOnline] = useState<Record<string, boolean>>({});
  const [scanResults, setDiscovered] = useState<Peer[]>([]);
  const [discovering, setDiscovering] = useState(false);
  const discoveryBusy = useRef("");
  const liveToken = useRef("");
  const peers = useRef<Peer[]>([]);
  peers.current = state?.peers ?? [];
  useEffect(() => {
    void request<{ configured: boolean; loadError?: string }>("lan_info")
      .then((v) => {
        if (v.loadError) setError(v.loadError);
        else setConfigured(v.configured);
      })
      .catch((e) => setError(String(e)));
    return () => {
      const t = liveToken.current;
      liveToken.current = "";
      if (t) void request("lan_lock", { token: t }).catch(() => {});
    };
  }, []);
  const call = async <T,>(
    action: string,
    payload: Record<string, unknown> = {},
  ) => {
    const session = liveToken.current;
    const result = await request<T>(action, { ...payload, token: session });
    if (liveToken.current !== session) throw new Error("Просмотр закрыт");
    return result;
  };
  async function refresh(initial = false) {
    const t = liveToken.current;
    const s = await call<State>("lan_state");
    if (t !== liveToken.current) return;
    setState(s);
    if (initial) {
      setLocalName(s.name);
      setPresenceServer(s.presenceServer ?? "");
    }
    return s;
  }
  async function discover() {
    const session = liveToken.current;
    if (!session || discoveryBusy.current === session) return;
    discoveryBusy.current = session;
    setDiscovering(true);
    try {
      const found = new Map<string, Peer>();
      function publish() {
        if (liveToken.current === session) setDiscovered([...found.values()].sort((a,b) => a.name.localeCompare(b.name)));
      }
      async function broadcast() {
        try {
          const result = await call<{ peers: Peer[] }>("lan_discover");
          for (const peer of result.peers) found.set(peer.id, peer);
          if (result.peers.length) publish();
        } catch (e) {
          if (liveToken.current === session) setError(String(e));
        }
      }
      async function probeSaved() {
        const current = await refresh();
        if (!current || liveToken.current !== session) return;
        const saved = current.peers;
        let next = 0;
        async function worker() {
          while (liveToken.current === session && next < saved.length) {
            const peer = saved[next++];
            try {
              await fetchPeer(peer, false, false, true);
              if (!found.has(peer.id)) { found.set(peer.id, peer); publish(); }
            } catch { /* Offline peers remain in the saved list. */ }
          }
        }
        await Promise.all(Array.from({length: Math.min(3, saved.length)}, worker));
      }
      await Promise.all([broadcast(), probeSaved()]);
      publish();
    } catch (e) {
      if (liveToken.current === session) setError(String(e));
    } finally {
      if (discoveryBusy.current === session) { discoveryBusy.current = ""; setDiscovering(false); }
    }
  }
  async function run(task: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await task();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  async function fetchPeer(p: Peer, capture = false, display = true, savedOnly = false) {
    const t = liveToken.current;
    try {
      const r = await call<Report>("lan_fetch", {
        address: p.address,
        expectedId: p.id,
        capture,
        statusOnly: !display,
        savedOnly,
      });
      if (liveToken.current !== t) return;
      setOnline((v) => ({ ...v, [p.id]: true }));
      if (display) {
        setReport(r);
        setCached(false);
      }
    } catch (e) {
      if (liveToken.current === t) setOnline((v) => ({ ...v, [p.id]: false }));
      throw e;
    }
  }
  async function captureAndSave(p: Peer) {
    const session = liveToken.current;
    setCapturing(p.id); setSavedPath("");
    try {
      const result = await collectAndDownload(
        (capture, statusOnly) => call<Report>("lan_fetch", { address: p.address, expectedId: p.id, capture, statusOnly }),
        async report => {
          const saved = await call<{ path: string }>("lan_download", { report });
          setSavedPath(saved.path);
        },
        () => liveToken.current === session,
      );
      setReport(result); setCached(false);
      await refresh();
    } finally { setCapturing(undefined); }
  }
  useEffect(() => {
    if (!token) return;
    const timer = setTimeout(() => {
      liveToken.current = "";
      setToken("");
      setReport(undefined);
      setState(undefined);
      setOnline({});
      setDiscovered([]);
      setManagedPeer(undefined);
      setError("Срок доступа истёк. Введите пароль заново.");
      void request("lan_lock", { token }).catch(() => {});
    }, 1800000);
    return () => clearTimeout(timer);
  }, [token]);
  useEffect(() => {
    if (!token) return;
    const timer = setInterval(() => {
      void discover();
    }, 30000);
    let refreshing = false;
    const presenceTimer = setInterval(async () => {
      if (refreshing) return;
      refreshing = true;
      try { await refresh(); } catch { /* The next refresh retries while the panel is open. */ }
      finally { refreshing = false; }
    }, 2500);
    return () => {
      clearInterval(timer);
      clearInterval(presenceTimer);
    };
  }, [token]);
  const presence = state?.presenceDevices ?? [];
  const discovered = confirmedPeers(scanResults, state?.peers ?? [], online, presence);
  const { incoming, offline, direct } = visiblePresence(presence, discovered, state?.peers ?? []);
  if (!token)
    return (
      <section className="settings-section lan-diagnostics">
        <h2>Компьютеры в локальной сети</h2>
        <p>
          {configured === undefined ? (error || "Загружаем настройки доступа…") : recovering
            ? "Задайте общий пароль для этого ПК. Windows Hello попросит подтвердить смену."
            : configured
            ? "Введите пароль локальной сети, сохранённый на этом ПК."
            : "Задайте на этом ПК тот же пароль, что и на остальных компьютерах Atlas."}
        </p>
        <form
          className="lan-unlock-form"
          onSubmit={(e) => {
            e.preventDefault();
            if (configured === undefined) return;
            const passwordBytes = new TextEncoder().encode(password).length;
            if (passwordBytes < 8 || passwordBytes > 256) {
              setError("Пароль должен содержать от 8 до 256 байт.");
              return;
            }
            if ((!configured || recovering) && password !== confirmation) {
              setError("Введённые пароли различаются. Повторите пароль.");
              return;
            }
            void run(async () => {
              if (recovering) {
                await request("lan_recover_password", { password });
                setRecovering(false);
              }
              const v = await request<{ token: string }>("lan_unlock", {
                password, initialize: !configured,
              });
              liveToken.current = v.token;
              setPassword("");
              setConfirmation("");
              setToken(v.token);
              setConfigured(true);
              await refresh(true);
              void discover();
            });
          }}
        >
          <label htmlFor="lan-unlock-password">
            {recovering ? "Новый общий пароль" : configured ? "Пароль" : "Задайте общий пароль на этом ПК"}
          </label>
          <div className="lan-unlock-controls">
            <input
              id="lan-unlock-password"
              type="password"
              autoComplete={configured && !recovering ? "current-password" : "new-password"}
              maxLength={256}
              value={password}
              onChange={e => setPassword(e.target.value)}
              onKeyDown={e => {
                if (!recovering && password === "00000001" && e.altKey && e.key === "Enter") {
                  e.preventDefault();
                  setTigerEggOpen(true);
                }
              }}
              required
            />
            {(configured === false || recovering) && <label>
              Повторите пароль
              <input type="password" autoComplete="new-password" value={confirmation}
                onChange={e => setConfirmation(e.target.value)} required maxLength={256} />
            </label>}
            <button disabled={busy || configured === undefined} type="submit">
              {busy
                ? "Проверяем…"
                : recovering ? "Подтвердить через Windows Hello"
                : configured
                  ? "Открыть"
                  : "Сохранить пароль и открыть"}
            </button>
          </div>
        </form>
        {configured && <button type="button" disabled={busy} onClick={() => {
          setRecovering(!recovering); setPassword(""); setConfirmation(""); setError("");
        }}>{recovering ? "Вернуться ко входу" : "Восстановить доступ"}</button>}
        {configured !== undefined && <p role="alert">{error}</p>}
        <TigerEgg open={tigerEggOpen} onClose={() => setTigerEggOpen(false)} />
      </section>
    );
  if (!state) return <section className="settings-section lan-diagnostics">
    <h2>Компьютеры в локальной сети</h2>
    <p role="status">{error || "Загружаем сохранённые разрешения…"}</p>
    {error && <button disabled={busy} onClick={() => void run(async () => { await refresh(true); })}>Повторить</button>}
  </section>;
  return (
    <section className="settings-section lan-diagnostics">
      <div className="lan-heading">
        <h2>Компьютеры в локальной сети</h2>
        <button
          onClick={() => {
            const old = liveToken.current;
            liveToken.current = "";
            setToken("");
            setReport(undefined);
            setState(undefined);
            setOnline({});
            setDiscovered([]);
            setManagedPeer(undefined);
            void request("lan_lock", { token: old }).catch(() => {});
          }}
        >
          Закрыть доступ
        </button>
      </div>
      <p>
        Одинаковый пароль нужен на каждом ПК. Отчёты зашифрованы; просмотр не
        меняет VPN. Доступ к панели действует 30 минут.
      </p>
      <div className="lan-controls">
        <label>
          Имя этого компьютера
          <input
            value={localName}
            maxLength={80}
            onChange={(e) => setLocalName(e.target.value)}
          />
        </label>
        <button
          disabled={busy || !state}
          onClick={() =>
            void run(async () => {
              await call("lan_save", { name: localName });
              await refresh();
            })
          }
        >
          Сохранить имя
        </button>
        <label className="lan-toggle">
          <input
            type="checkbox"
            checked={state?.enabled ?? false}
            disabled={busy || !state}
            onChange={(e) => {
              const enabled = e.target.checked;
              void run(async () => {
                await call("lan_save", { enabled });
                await refresh();
              });
            }}
          />
          Разрешить другим Atlas читать диагностику этого ПК
        </label>
      </div>
      <p className="footnote">
        Для входящих подключений используется TCP {state?.port ?? 17943} и UDP
        17944 для поиска, только локальная сеть. Компьютер должен быть включён,
        Atlas — запущен; подключение VPN не обязательно.
      </p>
      <label className="lan-toggle">
        <input type="checkbox" checked={state?.allowChanges ?? false} disabled={busy || !state}
          onChange={e => { const allowChanges = e.target.checked; void run(async () => {
            await call("lan_save", { allowChanges }); await refresh();
          }); }} />
        Разрешить изменение настроек по локальной сети
      </label>
      <p className="footnote">Компьютеры с общим паролем смогут менять правила и подписки этого ПК при включённом обмене. Ссылки и ключи не показываются в списке.</p>
      <button
        disabled={busy}
        onClick={() =>
          void run(async () => {
            const v = await call<{ message: string }>("lan_firewall");
            setError(v.message);
          })
        }
      >
        Разрешить приём в брандмауэре Windows
      </button>
      <p className="footnote">
        Windows запросит права администратора. Новые правила разрешают приём для Atlas в частной
        локальной подсети. У существующих правил сохраняются выбранные профили и адреса.
      </p>
      <LanTrustedNetworks key={token} token={token} />
      <details>
        <summary>Поиск Atlas в других подсетях</summary>
        <form onSubmit={e => {
          e.preventDefault();
          void run(async () => {
            await call("lan_save", {presenceServer: presenceServer.trim()});
            setPresenceServer(presenceServer.trim());
            await refresh();
          });
        }}>
          <label>IP известного Atlas в другой подсети
            <input value={presenceServer} onChange={e => setPresenceServer(e.target.value)} placeholder="IPv4 известного компьютера" />
          </label>
          <button disabled={busy || !state || (presenceServer.trim() === (state.presenceServer ?? "") && (presenceServer.trim() !== "" || state.presenceEnabled === false))}>Сохранить адрес</button>
        </form>
        <p className="footnote">Atlas запоминает адреса других компьютеров после обмена. Сохраните пустое поле, чтобы отключить фоновую отправку.</p>
        {state?.presenceEnabled === false && <button disabled={busy} onClick={() => void run(async () => {
          await call("lan_save", {presenceServer:null}); await refresh();
        })}>Включить поиск без заданного IP</button>}
        {state?.presenceError && <p role="status">Нет связи с указанным ПК. {state.presenceError}</p>}
      </details>
      {state?.listenerError && (
        <p role="alert">Не удалось включить приём: {state.listenerError}</p>
      )}
      {state?.legacySyncWarning && <p role="status">{state.legacySyncWarning}</p>}
      {state?.enabled && state.discoveryError && (
        <p role="alert">
          Не удалось включить обнаружение: {state.discoveryError}
        </p>
      )}
      {state && <LanRulesBroadcast key={token} token={token}
        local={{ id: state.id, name: state.name || "Этот ПК", address: "Этот ПК" }} saved={state.peers}
        discovered={[...discovered, ...direct]} incomingOnly={incoming.filter(p => !p.reverse && p.via !== p.address)} pendingAddresses={state.pendingAddresses} />}
      <div className="lan-heading">
        <h3>Найдены в сети</h3>
        <button disabled={discovering} onClick={() => void discover()}>
          {discovering ? "Поиск…" : "Обновить список"}
        </button>
      </div>
      <p>
        Здесь появляются компьютеры с включённым обменом Atlas и одинаковым
        паролем. Atlas обновляет список автоматически, в том числе через подключения, открытые устройствами по Wi-Fi.
      </p>
      <div className="lan-peers">
        {discovered.map((p) => (
          <article className="lan-peer" key={p.id}>
            <div className="lan-peer-meta">
              <strong>{p.name}</strong>
              <span>На связи · {p.address}</span>
            </div>
            <button
              disabled={busy}
              onClick={() =>
                void run(async () => {
                  await fetchPeer(p);
                  await refresh();
                })
              }
            >
              Открыть диагностику
            </button>
          </article>
        ))}
        {incoming.map(p => (
          <article className="lan-peer" key={p.id}>
            <div className="lan-peer-meta">
              <strong>{p.name}</strong>
              <span>На связи · {p.address} · последняя регистрация {new Date(p.last_seen * 1000).toLocaleTimeString()}</span>
              {p.via !== p.address && <span>{p.reverse ? "Диагностика и управление по входящему соединению" : "Прямой доступ не подтверждён"} · {p.via}</span>}
            </div>
            {(p.reverse || p.via === p.address) && <button disabled={busy} onClick={() => void run(async () => {
              await fetchPeer({...p, reported_name: p.name}); await refresh();
            })}>Открыть диагностику</button>}
          </article>
        ))}
      </div>
      {offline.length > 0 && <details><summary>Ранее сообщали о себе ({offline.length})</summary>
        {offline.map(p => <div className="lan-peer" key={p.id}><strong>{p.name}</strong>
          <span>{p.address} · Нет свежего сообщения · {new Date(p.last_seen * 1000).toLocaleString()}</span>
          <button disabled={busy} onClick={() => void run(async () => {
            await call("lan_remove", {id:p.id}); await refresh();
          })}>Забыть</button></div>)}
      </details>}
      {!discovering && !discovered.length && !incoming.length && (
        <p>
          Ожидаем ответа других компьютеров Atlas. Поиск продолжится автоматически.
        </p>
      )}
      <details>
        <summary>Подключиться по IP вручную</summary>
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void run(async () => {
              const ip = address.trim();
              await call("lan_track_address", { address: ip });
              try {
                const known = peers.current.find(p => p.address === ip);
                const r = await call<Report>("lan_fetch", { address: ip, expectedId: known?.id, pendingOnly: !known });
                setReport(r); setCached(false);
                setOnline(v => ({...v, [r.deviceId]: true}));
              } finally {
                setAddress("");
                await refresh();
              }
            });
          }}
        >
          <label>
            Добавить компьютер по локальному IP
            <input
              placeholder="IPv4 компьютера"
              value={address}
              onChange={(e) => setAddress(e.target.value)}
              required
            />
          </label>
          <button disabled={busy}>Подключить</button>
        </form>
      </details>
      <p role="alert">{error}</p>
      <div className="lan-peers">
        {state?.pendingAddresses?.map(ip => (
          <article className="lan-peer" key={ip}>
            <strong>{ip}</strong>
            <span>Адрес сохранён. Atlas проверяет связь в фоне.</span>
            {state.pendingErrors?.[ip] && <span>{state.pendingErrors[ip]}</span>}
            <button disabled={busy} onClick={() => void run(async () => {
              await call("lan_forget_address", {address: ip}); await refresh();
            })}>Забыть адрес</button>
          </article>
        ))}
        {state?.peers.map((p) => (
          <PeerRow
            key={p.id}
            peer={p}
            busy={busy}
            online={online[p.id]}
            present={presence.some(device => device.id === p.id && device.online)}
            onRename={(name) =>
              void run(async () => {
                await call("lan_rename", { id: p.id, name });
                await refresh();
              })
            }
            onFetch={() =>
              void run(async () => {
                await fetchPeer(p);
                await refresh();
              })
            }
            onCapture={() =>
              void run(async () => {
                await captureAndSave(p);
              })
            }
            capturing={capturing === p.id}
            onManage={() => setManagedPeer(p)}
            onCached={() =>
              void run(async () => {
                setReport(await call<Report>("lan_cached", { id: p.id }));
                setCached(true);
              })
            }
            onRemove={() =>
              void run(async () => {
                await call("lan_remove", { id: p.id });
                if (report?.deviceId === p.id) setReport(undefined);
                await refresh();
              })
            }
          />
        ))}
      </div>
      <p role="status">{capturing ? "Собираем диагностику. Готовый отчёт автоматически сохранится в «Загрузки»." : savedPath ? `Отчёт сохранён: ${savedPath}` : ""}</p>
      {managedPeer && <LanManagement key={managedPeer.id} peer={managedPeer} token={token} onClose={() => setManagedPeer(undefined)} />}
      {!state?.peers.length && !state?.pendingAddresses?.length && !presence.length && !discovered.length && (
        <p>
          Компьютеры ещё не добавлены. Включите обмен в Atlas на другом ПК и
          нажмите «Обновить список».
        </p>
      )}
      {report && (
        <div className="lan-report">
          <h3>
            {state?.peers.find((p) => p.id === report.deviceId)?.name ??
              report.name}
          </h3>
          <p>
            {cached ? "Сохранённый отчёт" : "Полученный отчёт"} ·{" "}
            {new Date(report.at * 1000).toLocaleString()} · Atlas{" "}
            {report.version} · {report.status ?? "Нет состояния"}
          </p>
          <p>
            Выбранный сервер: {report.selected ?? "—"}.{" "}
            {report.captureRunning
              ? "Подробная диагностика ещё собирается. Этот отчёт пока неполный."
              : report.captureCompletedAt
                ? `Последний сбор: ${new Date(report.captureCompletedAt * 1000).toLocaleString()}`
                : ""}
          </p>
          <button
            disabled={report.captureRunning === true}
            onClick={() =>
              download(`atlas-lan-${report.deviceId}-${report.at}.json`, report)
            }
          >
            Скачать полученный отчёт
          </button>
          <details>
            <summary>История и подробности</summary>
            <pre>{JSON.stringify(report, null, 2)}</pre>
          </details>
        </div>
      )}
    </section>
  );
}

function TigerEgg({ open, onClose }: { open: boolean; onClose: () => void }) {
  useEffect(() => {
    if (!open) return;
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") onClose();
    };
    window.addEventListener("keydown", closeOnEscape);
    return () => window.removeEventListener("keydown", closeOnEscape);
  }, [open, onClose]);

  if (!open) return null;
  const confetti = Array.from({ length: 84 }, (_, index) => {
    const angle = (index * 137.5 * Math.PI) / 180;
    const distance = 120 + (index % 5) * 42;
    const style = {
      "--confetti-x": `${Math.cos(angle) * distance}px`,
      "--confetti-y": `${Math.sin(angle) * distance + 130}px`,
      "--confetti-rotation": `${(index * 83) % 720}deg`,
      "--confetti-color": ["#ffcf4a", "#ff6685", "#39d6be", "#8f83ff", "#ff914d"][index % 5],
      "--confetti-delay": `${(index % 9) * 35}ms`,
    } as CSSProperties;
    return <i className="tiger-confetti-piece" style={style} key={index} />;
  });

  return (
    <div className="tiger-egg-backdrop" onMouseDown={onClose}>
      <section
        className="tiger-egg-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="tiger-egg-title"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="tiger-confetti" aria-hidden="true">{confetti}</div>
        <button className="tiger-egg-close" type="button" onClick={onClose} aria-label="Закрыть">
          ×
        </button>
        <h2 id="tiger-egg-title">Ха, попалась!</h2>
        <img src="/lan-tiger.jpg" alt="Любопытный тигр" />
        <button className="tiger-egg-okay" type="button" onClick={onClose}>
          Ого!
        </button>
      </section>
    </div>
  );
}
function PeerRow({
  peer,
  busy,
  online,
  present,
  onRename,
  onFetch,
  onCapture,
  onCached,
  onRemove,
  onManage,
  capturing,
}: {
  peer: Peer;
  busy: boolean;
  online?: boolean;
  present: boolean;
  onRename: (name: string) => void;
  onFetch: () => void;
  onCapture: () => void;
  onCached: () => void;
  onRemove: () => void;
  onManage: () => void;
  capturing: boolean;
}) {
  const [name, setName] = useState(peer.name);
  useEffect(() => setName(peer.name), [peer.name]);
  return (
    <article className="lan-peer lan-saved-peer">
      <div className="lan-peer-name">
        <label>
          Имя компьютера
          <input
            value={name}
            maxLength={80}
            onChange={(e) => setName(e.target.value)}
          />
        </label>
        <button
          disabled={busy || name === peer.name}
          onClick={() => onRename(name)}
        >
          Сохранить имя
        </button>
      </div>
      <p>
        {peer.address} ·{" "}
        {online === true
          ? "На связи"
          : present ? "На связи по входящей регистрации" : online === false
            ? "Нет связи"
            : "Ещё не проверен"}{" "}
        · Последний ответ: {new Date(peer.last_seen * 1000).toLocaleString()}
      </p>
      <div className="lan-actions">
        <button disabled={busy} onClick={onFetch}>
          Открыть отчёт
        </button>
        <button disabled={busy} onClick={onCapture}>
          {capturing ? "Собирается…" : "Собрать и скачать"}
        </button>
        <button disabled={busy} onClick={onManage}>Правила и подписки</button>
        <button disabled={busy} onClick={onCached}>
          Последний сохранённый
        </button>
        <button className="lan-remove-peer" disabled={busy} onClick={onRemove}>
          Убрать из списка
        </button>
      </div>
    </article>
  );
}
