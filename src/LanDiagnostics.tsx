import { useEffect, useRef, useState, type CSSProperties } from "react";
import { download, request } from "./api";
import "./lan-diagnostics.css";
import { collectAndDownload } from "./lanCapture";
import { LanManagement } from "./LanManagement";
import { LanRulesBroadcast } from "./LanRulesBroadcast";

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
  listenerError?: string;
  discoveryError?: string;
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
  const [configured, setConfigured] = useState(false),
    [password, setPassword] = useState(""),
    [token, setToken] = useState("");
  const [state, setState] = useState<State>(),
    [localName, setLocalName] = useState(""),
    [address, setAddress] = useState("");
  const [error, setError] = useState(""),
    [busy, setBusy] = useState(false),
    [report, setReport] = useState<Report>();
  const [tigerEggOpen, setTigerEggOpen] = useState(false);
  const [capturing, setCapturing] = useState<string>();
  const [savedPath, setSavedPath] = useState("");
  const [managedPeer, setManagedPeer] = useState<Peer>();
  const [cached, setCached] = useState(false),
    [online, setOnline] = useState<Record<string, boolean>>({});
  const [discovered, setDiscovered] = useState<Peer[]>([]);
  const [discovering, setDiscovering] = useState(false);
  const discoveryBusy = useRef(false);
  const liveToken = useRef("");
  const peers = useRef<Peer[]>([]);
  peers.current = state?.peers ?? [];
  useEffect(() => {
    void request<{ configured: boolean; loadError?: string }>("lan_info")
      .then((v) => {
        setConfigured(v.configured);
        if (v.loadError) setError(v.loadError);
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
    if (initial) setLocalName(s.name);
  }
  async function discover() {
    if (discoveryBusy.current) return;
    discoveryBusy.current = true;
    setDiscovering(true);
    try {
      const result = await call<{ peers: Peer[] }>("lan_discover");
      setDiscovered(result.peers);
      await refresh();
    } catch (e) {
      if (liveToken.current) setError(String(e));
    } finally {
      discoveryBusy.current = false;
      setDiscovering(false);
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
  async function fetchPeer(p: Peer, capture = false, display = true) {
    const t = liveToken.current;
    try {
      const r = await call<Report>("lan_fetch", {
        address: p.address,
        expectedId: p.id,
        capture,
        statusOnly: !display,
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
      setError("Срок доступа истёк. Введите пароль заново.");
      void request("lan_lock", { token }).catch(() => {});
    }, 1800000);
    return () => clearTimeout(timer);
  }, [token]);
  useEffect(() => {
    if (!token) return;
    let cancelled = false,
      pending = false;
    const poll = async () => {
      if (pending) return;
      pending = true;
      try {
        await discover();
        for (const p of peers.current) {
          if (cancelled) break;
          try {
            await fetchPeer(p, false, false);
          } catch {
            /* Last received reports remain available. */
          }
        }
        if (!cancelled) await refresh();
      } catch (e) {
        if (!cancelled) setError(String(e));
      } finally {
        pending = false;
      }
    };
    const timer = setInterval(() => {
      void poll();
    }, 30000);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [token]);
  if (!token)
    return (
      <section className="settings-section lan-diagnostics">
        <h2>Компьютеры в локальной сети</h2>
        <p>
          Просмотр диагностики других Atlas защищён паролем. Отдельный сервер не
          нужен.
        </p>
        <form
          className="lan-unlock-form"
          onSubmit={(e) => {
            e.preventDefault();
            if (password === "00000001") {
              setPassword("");
              setError("");
              setTigerEggOpen(true);
              return;
            }
            void run(async () => {
              const v = await request<{ token: string }>("lan_unlock", {
                password,
              });
              liveToken.current = v.token;
              setPassword("");
              setToken(v.token);
              setConfigured(true);
              await refresh(true);
              void discover();
            });
          }}
        >
          <label htmlFor="lan-unlock-password">
            {configured ? "Пароль" : "Задайте общий пароль на этом ПК"}
          </label>
          <div className="lan-unlock-controls">
            <input
              id="lan-unlock-password"
              type="password"
              autoComplete={configured ? "current-password" : "new-password"}
              minLength={8}
              maxLength={256}
              value={password}
              onChange={(e) => {
                const value = e.target.value;
                if (value === "00000001") {
                  setPassword("");
                  setError("");
                  setTigerEggOpen(true);
                  return;
                }
                setPassword(value);
              }}
              required
            />
            <button disabled={busy} type="submit">
              {busy
                ? "Проверяем…"
                : configured
                  ? "Открыть"
                  : "Сохранить пароль и открыть"}
            </button>
          </div>
        </form>
        <p role="alert">{error}</p>
        <TigerEgg open={tigerEggOpen} onClose={() => setTigerEggOpen(false)} />
      </section>
    );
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
              await call("lan_save", {
                name: localName,
                enabled: state?.enabled,
              });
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
                await call("lan_save", { name: localName, enabled });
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
            await call("lan_save", { name: localName, enabled: state?.enabled, allowChanges }); await refresh();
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
        Windows запросит права администратора. Разрешение действует только для
        Atlas, частного профиля сети и локальной подсети.
      </p>
      {state?.listenerError && (
        <p role="alert">Не удалось включить приём: {state.listenerError}</p>
      )}
      {state?.enabled && state.discoveryError && (
        <p role="alert">
          Не удалось включить обнаружение: {state.discoveryError}
        </p>
      )}
      {state && <LanRulesBroadcast key={token} token={token}
        local={{ id: state.id, name: state.name || "Этот ПК", address: "Этот ПК" }} saved={state.peers} discovered={discovered} />}
      <div className="lan-heading">
        <h3>Найдены в сети</h3>
        <button disabled={discovering} onClick={() => void discover()}>
          {discovering ? "Поиск…" : "Обновить список"}
        </button>
      </div>
      <p>
        Здесь появляются компьютеры с включённым обменом Atlas и одинаковым
        паролем. Выберите имя — IP вводить не нужно.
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
      </div>
      {!discovering && !discovered.length && (
        <p>
          Компьютеры не найдены. На них должны быть включены обмен и приём в
          брандмауэре; функция поиска требует обновления Atlas на этих ПК.
        </p>
      )}
      <details>
        <summary>Подключиться по IP вручную</summary>
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void run(async () => {
              const r = await call<Report>("lan_fetch", {
                address: address.trim(),
              });
              setReport(r);
              setCached(false);
              setOnline((v) => ({ ...v, [r.deviceId]: true }));
              setAddress("");
              await refresh();
            });
          }}
        >
          <label>
            Добавить компьютер по локальному IP
            <input
              placeholder="192.168.1.25"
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
        {state?.peers.map((p) => (
          <PeerRow
            key={p.id}
            peer={p}
            busy={busy}
            online={online[p.id]}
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
      {!state?.peers.length && (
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
    <article className="lan-peer">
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
      <p>
        {peer.address} ·{" "}
        {online === true
          ? "На связи"
          : online === false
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
        <button disabled={busy} onClick={onRemove}>
          Убрать из списка
        </button>
      </div>
    </article>
  );
}
