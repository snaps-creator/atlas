import { beforeEach, describe, expect, it, vi } from "vitest";
import { request } from "./api";
import { remoteTargets, updateDeviceRules, type PreparedRules } from "./lanRuleImport";
import type { Group } from "./types";
vi.mock("./api", () => ({ request: vi.fn() }));
const api = vi.mocked(request);
const local = { id: "home", name: "Home", address: "Этот ПК" };
const peer = { id: "one", name: "Maria", address: "192.0.2.1" };
const group: Group = { id: "new", name: "Work", description: "", enabled: true, route: "PROXY",
  rules: [{ kind: "DOMAIN", value: "example.com", noResolve: false }] };
const rules: PreparedRules = { groups: [group], defaultRoute: "DIRECT", warnings: [] };
const view = { revision: 41, groups: [], status: "Connected", subscriptions: [] };
const run = (p = peer, isCurrent = () => true, replace = false) => updateDeviceRules(p, local.id, "token", "rules: []", rules, replace, isCurrent);
beforeEach(() => api.mockReset());
describe("LAN YAML distribution", () => {
  it("uses one recipient per identity, keeps the alias and prefers the discovered address", () => {
    expect(remoteTargets(local.id, [local, peer], [{...peer, name: "office", address: "192.0.2.2"}])).toEqual([{...peer, address: "192.0.2.2"}]);
  });
  it("respects peer consent and sends a revision-bound rules-only write to legacy peers", async () => {
    api.mockResolvedValueOnce({allowChanges:false, value:view});
    expect(await run()).toContain("Только просмотр");
    expect(api).toHaveBeenCalledTimes(1);
    api.mockResolvedValueOnce({allowChanges:true, value:view}).mockResolvedValueOnce({});
    expect(await run()).toContain("маршрут по умолчанию");
    expect(api).toHaveBeenLastCalledWith("lan_manage", {token:"token", address:peer.address, expectedId:peer.id, operation:"rules_save", payload:{groups:[group], revision:41}});
  });
  it("leaves an identical ruleset intact on retries and stops writes after logout", async () => {
    api.mockResolvedValueOnce({allowChanges:true,value:{...view, groups:[{...group,id:"existing"}], defaultRoute:"DIRECT"}});
    expect(await run(peer,()=>true,true)).toBe("Правила уже актуальны");
    api.mockResolvedValueOnce({allowChanges:true,value:view});
    await expect(run(peer,()=>false)).rejects.toThrow("Сеанс закрыт");
    expect(api).toHaveBeenCalledTimes(2);
  });
  it("keeps each peer's groups when merging and applies a supported default route", async () => {
    const old = {...group, id:"old", name:"Other"};
    api.mockResolvedValueOnce({allowChanges:true,value:{...view,groups:[old],defaultRoute:"BLOCK"}})
      .mockResolvedValueOnce({...rules,groups:[old,group]}).mockResolvedValueOnce({});
    await run();
    expect(api).toHaveBeenNthCalledWith(2,"rules_prepare_remote",{text:"rules: []",groups:[old]});
    expect(api).toHaveBeenLastCalledWith("lan_manage",expect.objectContaining({payload:{revision:41,groups:[old,group],defaultRoute:"DIRECT"}}));
  });
  it("applies the file locally against the current revision and preserves the other settings", async () => {
    const settings={groups:[],defaultRoute:"BLOCK",routingMode:"rule",subscriptions:[{id:"sub"}]};
    api.mockResolvedValueOnce({settings,revision:12}).mockResolvedValueOnce({});
    await run(local);
    expect(api).toHaveBeenLastCalledWith("save",{revision:12,settings:{...settings,groups:[group],defaultRoute:"DIRECT"}});
  });
});
