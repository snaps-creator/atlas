import { useEffect, useRef, useState } from "react";
import { request } from "./api";
import { RouteSelect } from "./RuleEditor";
import type { Group, Subscription, SubscriptionSource } from "./types";
import { makeRulesPayload, managePeer, prepareRules, type LanPeer as Peer, type ManagementReply as Reply } from "./lanRuleImport";

type Payload = Record<string, unknown>;
type Perform = (operation: string, payload?: Payload) => Promise<boolean>;
const newRule = () => ({ kind: "DOMAIN-SUFFIX", value: "", noResolve: false });

export function LanManagement({ peer, token, onClose }: { peer: Peer; token: string; onClose: () => void }) {
  const [data, setData] = useState<Reply>();
  const [groups, setGroups] = useState<Group[]>([]);
  const [busy, setBusy] = useState(false), [error, setError] = useState("");
  const [message, setMessage] = useState(""), [query, setQuery] = useState("");
  const [subscriptionsOpen, setSubscriptionsOpen] = useState(false);
  const [replace, setReplace] = useState(false), [newId, setNewId] = useState("");
  const pending = useRef(false), live = useRef(true), rulesRevision = useRef(0);

  async function run(action: () => Promise<boolean>) {
    if (pending.current) return false;
    pending.current = true; setBusy(true); setError(""); setMessage("");
    try { return await action(); }
    catch (e) { if (live.current) setError(String(e)); return false; }
    finally { pending.current = false; if (live.current) setBusy(false); }
  }
  async function send(operation: string, payload: Payload = {}) {
    const revision = operation === "rules_save" ? rulesRevision.current : data?.value.revision;
    const reply = await managePeer(peer, token, operation, { ...payload, revision });
    if (!live.current) return false;
    if (operation === "view" || operation === "rules_save" || !dirty) {
      setGroups(structuredClone(reply.value.groups));
      rulesRevision.current = reply.value.revision;
    } else if (data?.value.revision === rulesRevision.current && JSON.stringify(data.value.groups) === JSON.stringify(reply.value.groups)) {
      rulesRevision.current = reply.value.revision;
    }
    setData(reply);
    if (operation !== "view") setMessage("Изменения сохранены на ПК «" + peer.name + "».");
    return true;
  }
  const perform: Perform = (operation, payload) => run(() => send(operation, payload));
  useEffect(() => {
    live.current = true; void perform("view");
    return () => { live.current = false; };
  }, []);
  const writable = data?.allowChanges === true;
  const disabled = busy || !writable;
  const dirty = JSON.stringify(groups) !== JSON.stringify(data?.value.groups ?? []);
  const permission = `На ПК «${peer.name}» откройте «Диагностика» и включите «Разрешить изменение настроек по локальной сети». Затем нажмите «Обновить с ПК».`;
  const count = groups.reduce((n, g) => n + g.rules.length, 0);

  function importYaml() {
    if (disabled || !data) return;
    void run(async () => {
      const text = await request<string | null>("rules_open_file");
      if (text === null || !live.current) return false;
      const result = await prepareRules(text, replace ? [] : groups);
      if (!live.current) return false;
      const quantity = result.groups.reduce((n, group) => n + group.rules.length, 0);
      const notes = [...result.warnings];
      const payload = makeRulesPayload(result, data.value);
      if (result.defaultRoute && !data.value.defaultRoute) notes.push("Эта версия удалённого Atlas принимает только список правил. Маршрут по умолчанию останется прежним.");
      const confirmation = [
        ...(replace ? [`Заменить правила на ПК «${peer.name}»? После импорта будет правил: ${quantity}.`] : []),
        ...(dirty ? [replace ? "Несохранённые правки в панели будут заменены." : "Будут применены и текущие правки в панели."] : []),
        ...result.warnings,
      ];
      if (confirmation.length && !window.confirm(confirmation.join("\n\n") + (replace ? "" : "\n\nПродолжить импорт?"))) return false;
      if (!await send("rules_save", payload)) return false;
      setQuery(""); setNewId("");
      setMessage(`YAML применён на ПК «${peer.name}». Правил: ${quantity}.` + (notes.length ? " " + notes.join(" ") : ""));
      return true;
    });
  }
  function updateGroup(id: string, change: Partial<Group>) {
    setGroups(current => current.map(g => g.id === id ? { ...g, ...change } : g));
  }
  function deleteGroup(id: string) { setGroups(current => current.filter(g => g.id !== id)); }
  function addRule() {
    const id = crypto.randomUUID();
    setQuery(""); setNewId(id);
    setGroups(current => [{ id, name: "Новое правило", description: "", enabled: true, route: "PROXY", rules: [newRule()] }, ...current]);
  }
  const feedback = <>{error && <p role="alert">{error}</p>}{message && <p role="status">{message}</p>}</>;
  return <section className="lan-management" aria-label={`Настройки ${peer.name}`}>
    <div className="lan-heading"><h3>Правила и подписки · {peer.name}</h3><button onClick={() => {
      if (!dirty || window.confirm("Закрыть настройки и отменить несохранённые правки?")) onClose();
    }} disabled={busy}>Закрыть настройки</button></div>
    <p>{peer.address} · {data?.value.status ?? "Подключение…"}</p>
    {data && !writable && <p className="footnote">Только просмотр. {permission}</p>}
    <div className="lan-actions">
      <button disabled={!data || busy} onClick={() => { setError(""); setMessage(""); setSubscriptionsOpen(true); }}>Подписки ({data?.value.subscriptions.length ?? 0})</button>
      <button disabled={busy} onClick={() => {
        if (!dirty || window.confirm("Сбросить несохранённые правки и получить настройки с ПК?")) void perform("view");
      }}>Обновить с ПК</button>
    </div>
    {!subscriptionsOpen && feedback}
    {data && <>
      <h4>Правила ({count})</h4>
      <div className="lan-actions lan-rule-tools">
        <button disabled={disabled} onClick={importYaml}>Импортировать YAML…</button>
        <label>При импорте<select value={replace ? "replace" : "merge"} disabled={disabled} onChange={e => setReplace(e.target.value === "replace")}>
          <option value="merge">Дополнить правила</option><option value="replace">Заменить все правила</option>
        </select></label>
        <button disabled={disabled} onClick={addRule}>Добавить правило</button>
        <button disabled={disabled || !dirty} onClick={() => void perform("rules_save", { groups })}>Сохранить правила на ПК</button>
      </div>
      {writable && !data.value.defaultRoute && <p className="footnote">На этой версии удалённого Atlas из YAML импортируется список правил. Маршрут по умолчанию задаётся на самом ПК.</p>}
      <label>Найти правило<input value={query} onChange={e => setQuery(e.target.value)} /></label>
      {groups.filter(g => !query || `${g.name} ${g.rules.map(r => r.value).join(" ")}`.toLowerCase().includes(query.toLowerCase())).map(g =>
        <details key={g.id} open={g.id === newId ? true : undefined}>
          <summary>{g.name} · {g.rules.length} · {g.enabled ? "Включено" : "Выключено"}</summary>
          <fieldset disabled={disabled}>
            <div className="lan-actions">
              <label>Название группы<input maxLength={128} value={g.name} onChange={e => updateGroup(g.id, { name: e.target.value })} /></label>
              <label>Маршрут<RouteSelect value={g.route} onChange={route => updateGroup(g.id, { route })} /></label>
              <label className="lan-toggle"><input type="checkbox" checked={g.enabled} onChange={e => updateGroup(g.id, { enabled: e.target.checked })} />Включена</label>
            </div>
            {g.rules.map((rule, index) => <div className="lan-actions lan-rule" key={index}>
              <label>Тип правила<select value={rule.kind} onChange={e => updateGroup(g.id, { rules: g.rules.map((r, i) => i === index ? { ...r, kind: e.target.value } : r) })}>
                {[...new Set([rule.kind, "DOMAIN", "DOMAIN-SUFFIX", "DOMAIN-KEYWORD", "IP-CIDR", "IP-CIDR6", "PROCESS-NAME", "PROCESS-DOMAIN"])].map(kind => <option key={kind}>{kind}</option>)}
              </select></label>
              <label className="lan-rule-value">Значение<input autoFocus={g.id === newId && index === 0} value={rule.value} onChange={e => updateGroup(g.id, { rules: g.rules.map((r, i) => i === index ? { ...r, value: e.target.value } : r) })} /></label>
              <label className="lan-toggle"><input type="checkbox" checked={rule.noResolve} onChange={e => updateGroup(g.id, { rules: g.rules.map((r, i) => i === index ? { ...r, noResolve: e.target.checked } : r) })} />Без DNS</label>
              <button onClick={() => g.rules.length === 1 ? deleteGroup(g.id) : updateGroup(g.id, { rules: g.rules.filter((_, i) => i !== index) })}>Удалить правило</button>
            </div>)}
            <div className="lan-actions"><button onClick={() => updateGroup(g.id, { rules: [...g.rules, newRule()] })}>Добавить правило в группу</button>
              <button onClick={() => { if (window.confirm(`Удалить группу «${g.name}» и её правила?`)) deleteGroup(g.id); }}>Удалить группу</button></div>
          </fieldset>
        </details>)}
      {dirty && <button disabled={disabled} onClick={() => void perform("rules_save", { groups })}>Сохранить изменения на ПК</button>}
      {subscriptionsOpen && <SubscriptionsDialog peer={peer} subscriptions={data.value.subscriptions} disabled={disabled}
        busy={busy} permission={writable ? "" : permission} perform={perform} onClose={() => setSubscriptionsOpen(false)} feedback={feedback} />}
    </>}
  </section>;
}

function SubscriptionsDialog({ peer, subscriptions, disabled, busy, permission, perform, onClose, feedback }: {
  peer: Peer; subscriptions: Subscription[]; disabled: boolean; busy: boolean; permission: string;
  perform: Perform; onClose: () => void; feedback: React.ReactNode;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const [source, setSource] = useState<SubscriptionSource>("URL");
  const [url, setUrl] = useState(""), [name, setName] = useState("");
  useEffect(() => {
    const dialog = ref.current!;
    dialog.showModal();
    return () => dialog.close();
  }, []);
  return <dialog ref={ref} className="lan-subscriptions-dialog" aria-labelledby="lan-subscriptions-title"
    onCancel={e => { e.preventDefault(); if (!busy) onClose(); }}>
    <div className="lan-heading"><h3 id="lan-subscriptions-title">Подписки · {peer.name}</h3><button autoFocus disabled={busy} onClick={onClose}>Закрыть</button></div>
    {permission && <p className="footnote">Только просмотр. {permission}</p>}
    {feedback}
    <form onSubmit={async e => {
      e.preventDefault();
      if (!disabled && await perform("subscription_add", { source, url: url.trim(), name: name.trim() || "Подписка" })) { setUrl(""); setName(""); }
    }}>
      <fieldset disabled={disabled}><legend>Добавить подписку</legend>
        <div className="lan-actions">
          <label>Тип<select value={source} onChange={e => setSource(e.target.value as SubscriptionSource)}><option value="URL">HTTPS-подписка</option><option value="VLESS">VLESS-ключ</option></select></label>
          <label>Название<input value={name} onChange={e => setName(e.target.value)} maxLength={128} /></label>
          <label>{source === "URL" ? "Ссылка HTTPS" : "Ключ VLESS"}<input type="password" autoComplete="off" value={url} onChange={e => setUrl(e.target.value)} required /></label>
          <button type="submit" disabled={!url.trim()}>Добавить на ПК</button>
        </div>
      </fieldset>
    </form>
    {subscriptions.length === 0 && <p>На этом ПК пока нет подписок.</p>}
    {subscriptions.map(sub => <RemoteSubscription key={sub.id} sub={sub} disabled={disabled} perform={perform} />)}
  </dialog>;
}
function RemoteSubscription({ sub, disabled, perform }: { sub: Subscription; disabled: boolean; perform: Perform }) {
  const [name, setName] = useState(sub.name), [url, setUrl] = useState("");
  const [agent, setAgent] = useState(sub.options?.userAgentOverride ?? "");
  useEffect(() => { setName(sub.name); }, [sub.name]);
  useEffect(() => { setAgent(sub.options?.userAgentOverride ?? ""); }, [sub.options?.userAgentOverride]);
  return <article className="lan-subscription">
    <div className="lan-heading"><strong>{sub.name}</strong><div className="lan-actions">
      {sub.source !== "VLESS" && <button disabled={disabled} onClick={() => void perform("subscription_refresh", { id: sub.id })}>Обновить</button>}
      <button disabled={disabled} onClick={() => { if (window.confirm(`Удалить подписку «${sub.name}» на удалённом ПК?`)) void perform("subscription_delete", { id: sub.id }); }}>Удалить</button>
    </div></div>
    <p className="footnote">{sub.servers.length} серверов · {sub.maskedUrl} · {sub.updatedAt ? `Обновлена ${new Date(sub.updatedAt * 1000).toLocaleString()}` : "Ещё не обновлялась"}</p>
    {sub.error && <p role="alert">{sub.error}</p>}
    <details><summary>{sub.source === "VLESS" ? "Изменить подписку или заменить ключ" : "Изменить подписку"}</summary>
      <fieldset disabled={disabled}>
        <label>Название<input maxLength={128} value={name} onChange={e => setName(e.target.value)} /></label>
        <button disabled={!name.trim() || name === sub.name} onClick={() => void perform("subscription_rename", { id: sub.id, name: name.trim() })}>Сохранить название</button>
        <label>Новая ссылка или ключ<input type="password" autoComplete="off" value={url} onChange={e => setUrl(e.target.value)} /></label>
        <button disabled={!url.trim()} onClick={async () => { if (await perform("subscription_replace", { id: sub.id, url: url.trim() })) setUrl(""); }}>Заменить и загрузить</button>
        {sub.source !== "VLESS" && <><label>User-Agent<input value={agent} maxLength={512} onChange={e => setAgent(e.target.value)} /></label>
          <button disabled={agent === (sub.options?.userAgentOverride ?? "")} onClick={() => void perform("subscription_user_agent", { id: sub.id, userAgent: agent })}>Сохранить User-Agent</button></>}
      </fieldset>
    </details>
  </article>;
}
