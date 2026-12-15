// Isolated Windows integration fixture. No real TUN, external DNS or credentials.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { randomUUID } = require("node:crypto");
const { once } = require("node:events");
const { Resolver } = require("node:dns/promises");
const { setTimeout: delay } = require("node:timers/promises");
const { mkdtemp, writeFile, rm } = require("node:fs/promises");
const { tmpdir } = require("node:os");
const path = require("node:path");
const udp = require("node:dgram");
const net = require("node:net");

test("same Mihomo process: VPN -> DIRECT -> VPN does not reuse the previous DNS answer",
  {skip: process.platform !== "win32", timeout: 25000}, async (t) => {
  const host = "127.0.0.1";
  const office = udp.createSocket("udp4");
  office.bind(0,host);
  await once(office,"listening");
  t.after(()=>office.close());
  const seen = [];
  office.on("message",(query,peer)=>{
    let end = 12;
    const labels=[];
    while (end < query.length && query[end]) {
      const size=query[end++];
      if (size>63 || end+size>query.length) return;
      labels.push(query.toString("ascii",end,end+size));
      end+=size;
    }
    if(end+5>query.length || query.readUInt16BE(end+1)!==1) return;
    seen.push(labels.join("."));
    const answer=Buffer.from(query.subarray(0,end+5));
    answer.set([0x81,0x80,0,1,0,1,0,0,0,0],2);
    office.send(Buffer.concat([answer,Buffer.from([192,12,0,1,0,1,0,0,1,44,0,4,192,168,1,78])]),peer.port,host);
  });
  const probe=udp.createSocket("udp4");
  probe.bind(0,host);
  await once(probe,"listening");
  const dnsPort=probe.address().port;
  probe.close();
  const reservation=net.createServer().listen(0,host);
  await once(reservation,"listening");
  const control=host+":"+reservation.address().port;
  reservation.close();
  const secret=randomUUID();
  const home=await mkdtemp(path.join(tmpdir(),"atlas-dns-check-"));
  const binary=path.resolve(__dirname,"../src-tauri/resources/Atlas.Core.exe");
  const file=path.join(home,"config.yaml");
  const write=async direct=>{
    const protectedNames=["DOMAIN,secure.office.test","DOMAIN,block.office.test"];
    const localNames=["DOMAIN,anchor.test","DOMAIN-SUFFIX,office.test"];
    if(!direct) protectedNames.push("DOMAIN,site.office.test");
    const provider=payload=>({type:"inline",behavior:"classical",payload});
    const config={
      tun:{enable:false}, "external-controller":control, secret,
      "log-level":"error", "allow-lan":false,
      proxies:[{name:"test-vpn",type:"socks5",server:host,port:9}],
      "proxy-groups":[{name:"ATLAS",type:"select",proxies:["test-vpn"]}],
      "rule-providers":{protected:provider(protectedNames),local:provider(localNames)},
      dns:{enable:true,listen:host+":"+dnsPort,"enhanced-mode":"fake-ip","fake-ip-range":"198.19.0.1/16",
        "fake-ip-filter-mode":"rule","fake-ip-filter":["RULE-SET,protected,fake-ip","RULE-SET,local,real-ip","MATCH,fake-ip"],
        "nameserver-policy":{"rule-set:protected":["127.0.0.1:9"],"rule-set:local":[host+":"+office.address().port]},
        "direct-nameserver-follow-policy":true, "direct-nameserver":["127.0.0.1:9"],
        nameserver:["127.0.0.1:9"],"default-nameserver":["127.0.0.1:9"]},
      rules:["DOMAIN,block.office.test,REJECT","DOMAIN,secure.office.test,ATLAS",
        ...(!direct?["DOMAIN,site.office.test,ATLAS"]:[]),"DOMAIN-SUFFIX,office.test,DIRECT","MATCH,REJECT"]
    };
    await writeFile(file,JSON.stringify(config));
  };
  await write(false);
  const child=spawn(binary,["-d",home,"-f",file],{windowsHide:true,stdio:"ignore"});
  const done=once(child,"close");
  t.after(async()=>{
    if(child.exitCode===null) child.kill();
    await done;
    await rm(home,{recursive:true,force:true});
  });
  const api=(resource,method="GET")=>fetch("http://"+control+resource,{
    method,headers:{authorization:"Bearer "+secret,"content-type":"application/json"},
    body:method==="PUT"?JSON.stringify({path:file}):undefined,signal:AbortSignal.timeout(3000)
  });
  for(let i=0;i<60;i++){
    if((await api("/version").catch(()=>null))?.ok) break;
    await delay(80);
  }
  assert.equal((await api("/version")).ok,true);
  const resolver=new Resolver({timeout:1200,tries:2});
  resolver.setServers([host+":"+dnsPort]);
  const a=async name=>(await resolver.resolve4(name+".office.test"))[0];
  const synthetic=/^198\.19\./;
  assert.match(await a("site"),synthetic);
  for (const direct of [true,false]) {
    await write(direct);
    const res=await api("/configs?force=true","PUT");
    assert.ok(res.ok,await res.text());
    assert.equal(child.exitCode,null);
    assert.match(await a("secure"),synthetic);
    assert.match(await a("block"),synthetic);
    if(direct) assert.equal(await a("site"),"192.168.1.78");
    else assert.match(await a("site"),synthetic);
  }
  assert.deepEqual(seen,["site.office.test"]);
});
