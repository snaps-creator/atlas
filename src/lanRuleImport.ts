import { request } from "./api";
import type { Group, Route, Snapshot, Subscription } from "./types";

export type LanPeer = { id: string; name: string; address: string };
export type ManagedSettings = { revision: number; status: string; groups: Group[]; subscriptions: Subscription[]; defaultRoute?: Route };
export type ManagementReply = { value: ManagedSettings; allowChanges: boolean };
export type PreparedRules = { groups: Group[]; defaultRoute: Route | null; warnings: string[] };

export function prepareRules(text: string, groups: Group[]) {
  return request<PreparedRules>("rules_prepare_remote", { text, groups });
}
export function managePeer(peer: LanPeer, token: string, operation: string, payload: Record<string, unknown>) {
  return request<ManagementReply>("lan_manage", { token, address: peer.address, expectedId: peer.id, operation, payload });
}
export function makeRulesPayload(rules: PreparedRules, current: Pick<ManagedSettings, "defaultRoute">) {
  return rules.defaultRoute && current.defaultRoute ? { groups: rules.groups, defaultRoute: rules.defaultRoute } : { groups: rules.groups };
}

export function remoteTargets(localId: string, saved: LanPeer[], discovered: LanPeer[]) {
  const targets = new Map(saved.map(p => [p.id, p]));
  for (const peer of discovered) targets.set(peer.id, { ...peer, name: targets.get(peer.id)?.name || peer.name });
  targets.delete(localId);
  return Array.from(targets.values());
}

export async function updateDeviceRules(
  peer: LanPeer, localId: string, token: string, text: string, parsed: PreparedRules,
  replace: boolean, isCurrent: () => boolean,
): Promise<string> {
  const local = peer.id === localId;
  let snap: Snapshot | undefined;
  let current: Pick<ManagedSettings, "groups" | "defaultRoute" | "revision">;
  if (local) {
    snap = await request<Snapshot>("snapshot");
    if (snap.revision === undefined) throw new Error("Atlas не вернул версию локальных настроек. Повторите обновление.");
    current = { groups: snap.settings.groups, defaultRoute: snap.settings.defaultRoute, revision: snap.revision };
  } else {
    const reply = await managePeer(peer, token, "view", {});
    if (!reply.allowChanges) return "Только просмотр — запись запрещена на этом ПК";
    current = reply.value;
  }
  const rules = replace || !current.groups.length ? parsed : await prepareRules(text, current.groups);
  const payload = makeRulesPayload(rules, current);
  const legacy = rules.defaultRoute && !current.defaultRoute ? " · маршрут по умолчанию задаётся на самом ПК" : "";
  const comparable = (groups: Group[]) => JSON.stringify(groups.map(({ name, description, enabled, route, rules }) => [name, description, enabled, route, rules]));
  if (comparable(payload.groups) === comparable(current.groups) &&
      (!payload.defaultRoute || payload.defaultRoute === current.defaultRoute)) return "Правила уже актуальны" + legacy;
  if (!isCurrent()) throw new Error("Сеанс закрыт");
  if (snap) {
    await request("save", { revision: current.revision, settings: { ...snap.settings, ...payload } });
  } else {
    await managePeer(peer, token, "rules_save", { ...payload, revision: current.revision });
  }
  return "Обновлено" + legacy;
}
