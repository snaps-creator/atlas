import { useEffect, useRef, useState } from "react";
import { request } from "./api";
import { prepareRules, remoteTargets, updateDeviceRules, type LanPeer } from "./lanRuleImport";

type Result = { peer: LanPeer; status: string; failed?: boolean };
export function LanRulesBroadcast({ token, local, saved, discovered, incomingOnly = [], pendingAddresses = [] }: {
  token: string; local: LanPeer; saved: LanPeer[]; discovered: LanPeer[]; incomingOnly?: LanPeer[]; pendingAddresses?: string[];
}) {
  const [includeLocal, setIncludeLocal] = useState(true), [replace, setReplace] = useState(false);
  const [busy, setBusy] = useState(false), [results, setResults] = useState<Result[]>([]);
  const [notice, setNotice] = useState(""), [error, setError] = useState("");
  const pending = useRef(false), live = useRef(false);
  useEffect(() => { live.current = true; return () => { live.current = false; }; }, []);
  function mark(peer: LanPeer, status: string, failed = false) {
    if (live.current) setResults(rows => rows.map(row => row.peer.id === peer.id ? { peer, status, failed } : row));
  }
  async function apply() {
    if (pending.current) return;
    pending.current = true; setBusy(true); setError(""); setNotice("");
    try {
      const text = await request<string | null>("rules_open_file");
      if (text === null || !live.current) return;
      const parsed = await prepareRules(text, []);
      let found = discovered;
      try {
        const fresh = await request<{ peers: LanPeer[] }>("lan_discover", { token });
        found = [...discovered, ...fresh.peers];
      } catch (e) {
        if (live.current) setNotice("Поиск устройств не завершился. Использован текущий список. " + String(e));
      }
      if (!live.current) return;
      const peers = remoteTargets(local.id, saved, found);
      if (includeLocal) peers.push(local);
      const indirect = incomingOnly.filter(p => !peers.some(peer => peer.id === p.id));
      const unconfirmed = pendingAddresses.filter(address => ![...peers, ...indirect].some(peer => peer.address === address)).map(address => ({
        peer: {id: "pending:" + address, name: address, address: ""}, status: "Адрес сохранён. Устройство ещё не ответило, YAML не отправлен."
      }));
      for (const peer of indirect) unconfirmed.push({peer, status: "ПК на связи. Прямой адрес для отправки YAML не подтверждён."});
      if (!peers.length && unconfirmed.length) { setResults(unconfirmed); return; }
      if (!peers.length) { setResults([]); setNotice("В списке нет устройств для обновления."); return; }
      const warnings = [...parsed.warnings];
      if (replace) warnings.unshift(`Заменить все правила из YAML на устройствах (${peers.length})?\n${peers.map(p => p.name).join(", ")}`);
      if (warnings.length && !window.confirm(warnings.join("\n\n") + (replace ? "" : "\n\nПродолжить импорт?"))) return;
      setResults([...peers.map(peer => ({ peer, status: "В очереди" })), ...unconfirmed]);
      let next = 0;
      async function worker() {
        while (live.current && next < peers.length) {
          const peer = peers[next++];
          mark(peer, "Проверка…");
          try {
            mark(peer, await updateDeviceRules(peer, local.id, token, text!, parsed, replace, () => live.current));
          } catch (e) { mark(peer, String(e), true); }
        }
      }
      await Promise.all(Array.from({ length: Math.min(3, peers.length) }, worker));
    } catch (e) { if (live.current) setError(String(e)); }
    finally { pending.current = false; if (live.current) setBusy(false); }
  }
  return <section className="lan-broadcast" aria-labelledby="lan-broadcast-title">
    <h3 id="lan-broadcast-title">Общие правила устройств</h3>
    <div className="lan-broadcast-controls">
      <button disabled={busy} onClick={() => void apply()}>{busy ? "Обновление YAML…" : "Обновить YAML на всех устройствах"}</button>
      <label htmlFor="lan-broadcast-mode">При импорте</label>
      <select id="lan-broadcast-mode" disabled={busy} value={replace ? "replace" : "merge"} onChange={e => setReplace(e.target.value === "replace")}>
        <option value="merge">Дополнить правила</option><option value="replace">Заменить все правила</option>
      </select>
      <label className="lan-toggle"><input type="checkbox" disabled={busy} checked={includeLocal} onChange={e => setIncludeLocal(e.target.checked)} />Включить этот ПК</label>
    </div>
    {error && <p role="alert">{error}</p>}{notice && <p role="status">{notice}</p>}
    {results.length > 0 && <ul className="lan-broadcast-results" aria-label="Результаты обновления YAML">
      {results.map(({peer, status, failed}) => <li key={peer.id}><strong>{peer.name}</strong><span>{peer.address}</span><span className={failed ? "lan-error" : undefined}>{status}</span></li>)}
    </ul>}
  </section>;
}
