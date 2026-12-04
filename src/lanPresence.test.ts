import { describe, expect, it } from "vitest";
import { confirmedPeers, visiblePresence, type PresenceDevice } from "./lanPresence";

describe("LAN presence", () => {
  it("shows a successful manual contact immediately and uses the registered route once available", () => {
    const saved = { id:"laptop", address:"192.168.42.111", name:"TEST-LAPTOP" };
    const nat: PresenceDevice = { ...saved, via:"192.168.41.53", reverse:true, online:true, last_seen:10 };
    expect(confirmedPeers([], [saved], {laptop:true}, [])).toEqual([saved]);
    expect(confirmedPeers([], [saved], {laptop:false}, [])).toEqual([]);
    const scan = confirmedPeers([saved], [saved], {laptop:true}, [nat]);
    expect(scan).toEqual([]);
    expect(visiblePresence([nat], scan, [saved]).direct).toEqual([nat]);
  });
  it("keeps both Wi-Fi identities behind one router and expires each independently", () => {
    const first: PresenceDevice = { id:"a", name:"A", address:"192.168.42.11", via:"192.168.41.53", last_seen:123, online:true };
    const second = {...first, id:"b", name:"B", address:"192.168.42.12"};
    expect(visiblePresence([first, second], [], []).incoming).toHaveLength(2);
    const rows = visiblePresence([{...first, online:false}, second], [], []);
    expect(rows.incoming.map(p => p.id)).toEqual(["b"]);
    expect(rows.offline.map(p => p.id)).toEqual(["a"]);
    expect(rows.direct).toEqual([]);
    expect(visiblePresence([{...second, reverse:true}], [], []).direct.map(p => p.id)).toEqual(["b"]);
  });
  it("deduplicates confirmed discoveries and retains the user's alias and new address", () => {
    const now: PresenceDevice = {id:"laptop", name:"PC", address:"192.168.42.9", via:"192.168.42.9", online:true, last_seen:1};
    const saved = {...now, name:"Рабочий", address:"192.168.42.111"};
    expect(visiblePresence([now], [now], [saved]).incoming).toEqual([]);
    expect(visiblePresence([now], [], [saved]).direct).toEqual([{...now, name:"Рабочий"}]);
  });
});
