import type { LanPeer } from "./lanRuleImport";

export type PresenceDevice = LanPeer & { via: string; last_seen: number; online: boolean; reverse?: boolean };

export function confirmedPeers<T extends LanPeer>(
  scan: T[], saved: T[], online: Record<string, boolean>, presence: PresenceDevice[],
): T[] {
  const registered = new Set(presence.filter(device => device.online).map(device => device.id));
  const peers = new Map(scan.filter(peer => !registered.has(peer.id)).map(peer => [peer.id, peer]));
  for (const peer of saved) {
    if (online[peer.id] && !registered.has(peer.id) && !peers.has(peer.id)) peers.set(peer.id, peer);
  }
  return [...peers.values()].sort((a, b) => a.name.localeCompare(b.name));
}

export function visiblePresence(devices: PresenceDevice[], discovered: LanPeer[], saved: LanPeer[]) {
  const foundIds = new Set(discovered.map(peer => peer.id));
  const savedNames = new Map(saved.map(peer => [peer.id, peer.name]));
  const incoming: PresenceDevice[] = [], offline: PresenceDevice[] = [];
  for (const device of devices) {
    if (foundIds.has(device.id)) continue;
    if (device.online) {
      incoming.push({ ...device, name: savedNames.get(device.id) ?? device.name });
    } else if (!savedNames.has(device.id)) {
      offline.push(device);
    }
  }
  return { incoming, offline, direct: incoming.filter(device => device.reverse || device.address === device.via) };
}
