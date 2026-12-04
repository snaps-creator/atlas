import { useEffect, useState } from "react";
import { request } from "./api";

type Scope = { networks: string[] };

export function LanTrustedNetworks({ token }: { token: string }) {
  const [saved, setSaved] = useState<string[]>();
  const [text, setText] = useState("");
  const [loading, setLoading] = useState(0);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const [message, setMessage] = useState("");
  useEffect(() => {
    let active = true;
    setError("");
    void request<Scope>("lan_trust_get", { token }).then(({ networks }) => {
      if (active) { setText(networks.join(", ")); setSaved(networks); }
    }).catch(e => { if (active) setError(String(e)); });
    return () => { active = false; };
  }, [token, loading]);

  async function save() {
    setSaving(true); setError(""); setMessage("");
    try {
      const networks = text.trim().split(/[\s,;]+/).filter(Boolean);
      const applied = await request<Scope>("lan_trust_set", { token, networks });
      setSaved(applied.networks);
      setText(applied.networks.join(", "));
      setMessage(applied.networks.length ? "Windows сохранил доверенные подсети." : "Дополнительный доступ отключён.");
    } catch (e) { setError(String(e)); }
    finally { setSaving(false); }
  }
  return <div className="lan-trusted-networks">
    <form onSubmit={e => { e.preventDefault(); void save(); }}>
      <label>Доверенные подсети IPv4
        <input value={text} onChange={e => { setText(e.target.value); setMessage(""); setError(""); }}
          placeholder="192.168.1.0/24, 192.168.2.0/24" maxLength={512}
          aria-describedby="lan-trust-help" disabled={!saved || saving} spellCheck={false} />
      </label>
      <button type="submit" disabled={saving || !saved}>
        {saving ? "Применяем…" : "Сохранить подсети"}
      </button>
    </form>
    <p className="footnote" id="lan-trust-help">Разрешает входящие подключения к Atlas из этих подсетей в частном профиле Windows. Чтобы отозвать дополнительный доступ, очистите список и сохраните. Windows запросит подтверждение администратора.</p>
    {error && <p role="alert">{error} {!saved && <button onClick={() => setLoading(n => n + 1)}>Повторить</button>}</p>}
    {message && <p role="status">{message}</p>}
  </div>;
}
