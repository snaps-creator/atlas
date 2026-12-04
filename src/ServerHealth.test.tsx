import { expect, test } from "vitest";
import { renderToStaticMarkup } from "react-dom/server";
import { ServerCard } from "./ServerCard";
import { ActiveServer, ConnectionIndicator, connectionStatus } from "./ActiveServer";
import { beginLatency, mergeLatency, expireLatencies, retainNodeLatencies, latencyDetails, LATENCY_FRESH_MS, type Latency } from "./latency";
import { selectedLatency } from "./ActiveServer";

const render = (latency: Latency) => ({
  card:renderToStaticMarkup(<ServerCard server={{name:"fixture",type:"socks5",probeId:"revision"}}
    selected favorite={false} disabled={false} testing={latency.status === "testing"} latency={latency}
    onSelect={()=>{}} onFavorite={()=>{}} onTest={()=>{}} />),
  active:renderToStaticMarkup(<ActiveServer connected name="fixture" status={connectionStatus({running:true, status:"Connected", guardActive:false, recovery:{phase:"CONNECTED_HEALTHY",confirmedNode:"fixture"}},true,false,"fixture",latency)} />),
});
test("карточка и активный сервер согласованы: успех, обрыв, устаревание, восстановление", () => {
  const ok:Latency={status:"ok",delay:56,attempts:1,measuredAt:Date.now()};
  const good=render(ok);
  expect(good.card).toContain("server-card-delay fast");expect(good.active).toContain("56 мс");
  for (const state of ["unreachable","error","testing","stale"] as const) {
    // Even a malformed failed record containing an old numeric delay is safe.
    const result=render({...ok,status:state});
    expect(result.card).not.toContain("server-card-delay fast");expect(result.active).not.toContain("56 мс");
  }
  const stale=render({...ok,measuredAt:Date.now()-LATENCY_FRESH_MS-1});
  expect(stale.card).not.toContain("server-card-delay fast");expect(stale.active).not.toContain("56 мс");
  expect(render({...ok,measuredAt:Date.now()}).active).toContain("56 мс");
});
test("ошибка UDP и пользовательского соединения не подменяет результат TCP-теста", () => {
  const value:Latency={status:"ok",delay:56,attempts:1,measuredAt:Date.now(),
    connection:{status:"error",transport:"udp",observedAt:Date.now(),error:"STUN не ответил"}};
  expect(render(value).card).toContain("server-card-delay fast");
  expect(latencyDetails(value)).toContain("STUN не ответил");
  expect(latencyDetails(value)).toContain("пользовательские соединения не проверены");
});

test("timeout остаётся в реальных компонентах при повторной проверке, рендере и открытии Servers", () => {
  const now=Date.now();
  const ok:Latency={status:"ok",delay:56,attempts:1,startedAt:now-1000,measuredAt:now-900,operationId:1};
  const timeout:Latency={status:"unreachable",delay:null,attempts:1,startedAt:now-500,measuredAt:now-100,
    operationId:2,errorKind:"timeout",error:"Mihomo API: HTTP 504"};
  let value=mergeLatency(ok,timeout);
  value=beginLatency(value,now);
  value=expireLatencies({fixture:value},now+20_000).fixture;
  value=retainNodeLatencies({fixture:value},{fixture:"same"},{fixture:"same"}).fixture;
  for (let renderIndex=0;renderIndex<3;renderIndex++) {
    const ui=render(value);
    expect(ui.card).toContain("Таймаут");expect(ui.active).toContain("Подключено");
    expect(ui.card).not.toContain("server-card-delay fast");expect(ui.active).not.toContain("56 мс");
  }
  expect(value.pending).toBe(true);
  expect(mergeLatency(value,ok)).toEqual(value);
  const current=selectedLatency({ATLAS:{now:"fixture"},fixture:{alive:true,history:[{time:new Date().toISOString(),delay:56}],atlasHealth:value}})!;
  expect(render(current).active).toContain("Подключено");
  expect(render({...current, measuredAt:now-180_000}).active).toContain("Подключено");
  const recovered=mergeLatency(current,{status:"ok",delay:81,attempts:1,startedAt:now+1,measuredAt:now+2,operationId:3,pending:false});
  expect(render(recovered).active).toContain("81 мс");
  expect(mergeLatency(recovered,timeout)).toEqual(recovered);
  expect(retainNodeLatencies({fixture:recovered},{fixture:"old"},{fixture:"new"})).toEqual({});
});

test("transport failure использует существующую ошибку проверки, не выдумывает timeout", () => {
  const ui=render({status:"error",errorKind:"proxy_or_transport",error:"HTTP 503",delay:null,attempts:1});
  expect(ui.card).toContain("Ошибка проверки");expect(ui.active).toContain("Подключено");expect(ui.active).not.toContain("Ошибка проверки");
  expect(ui.card).not.toContain("Таймаут");expect(ui.active).not.toContain("Таймаут");
});

test("один и тот же индикатор в шапке и под выбранным сервером для всех состояний", () => {
  for (const [phase, alive, automatic, tone, text] of [
    ["CONNECTED_HEALTHY", true, true, "blue", "48 мс"],
    ["TRANSFER_PENDING", true, true, "yellow", "Подключение…"],
    ["DEGRADED", false, false, "red", "Нет соединения"],
    ["DEGRADED", false, true, "orange", "Ищем замену"],
    ["SCANNING", true, true, "orange", "Ищем замену"],
    ["VERIFYING", false, true, "yellow", "Проверяем связь"],
    ["WAITING_RETRY", false, true, "red", "Нет соединения"],
    ["RESCANNING", false, true, "orange", "Ищем замену"],
    ["RECOVERY_FAILED", false, true, "red", "Нет соединения"],
  ] as const) {
    const status = connectionStatus({running:true,status:"Connected",guardActive:true,
      recovery:{phase,switchedTo:phase==="VERIFYING"?"fixture":null,active:{name:"fixture",ageMs:1,alive,delay:48}}},automatic,false,"fixture",
      {status:"ok",delay:48,attempts:1,measuredAt:Date.now()});
    expect(status).toEqual({text,tone});
    expect(renderToStaticMarkup(<ActiveServer connected name="fixture" status={status} />))
      .toContain(renderToStaticMarkup(<ConnectionIndicator status={status} />));
  }
  const session = {running:true,status:"Connected",guardActive:true,recovery:{phase:"CONNECTED_HEALTHY",confirmedNode:"old"}};
  expect(connectionStatus(session,true,false,"new").tone).toBe("yellow");
  expect(connectionStatus({...session,running:false,status:"Disconnected",guardActive:false},true,false,null).text).toBe("Выключено");
});

test("routine monitoring keeps the established link visible and only a changed selector shows verification", () => {
  const state = {running:true, status:"Connected", guardActive:false};
  const label = (phase: string, establishedNode: string | null, switchedTo: string | null = null) =>
    connectionStatus({...state, recovery:{phase,establishedNode,confirmedNode:null,switchedTo,
      active:{name:"current",ageMs:1,alive:true,delay:null}}}, true, false, "current").text;
  expect(label("TRANSFER_PENDING", "current")).toBe("—");
  expect(label("TRANSFER_PENDING", null)).toBe("Подключение…");
  expect(label("CONNECTED_HEALTHY", "old")).toBe("Подключение…");
  expect(label("VERIFYING", "current")).toBe("—");
  expect(label("VERIFYING", "old", "current")).toBe("Проверяем связь");
  expect(label("TRANSFER_PENDING", null, "current")).toBe("Проверяем связь");
});

test("a generated route without a catalog card uses only its own live monitor RTT", () => {
  const name="node · защита";
  const status=(peer: string, ageMs: number, alive=true) => connectionStatus({
    running:true, status:"Connected", guardActive:true, recovery:{phase:"CONNECTED_HEALTHY",confirmedNode:name,
      active:{name:peer,ageMs,alive,delay:74}}},true,false,name).text;
  expect(status(name, 29999)).toBe("74 мс");
  expect(status(name, 30000)).toBe("—");
  expect(status("node", 1)).toBe("—");
  expect(status(name, 1, false)).not.toContain("74 мс");
});
