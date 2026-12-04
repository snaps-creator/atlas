// node scripts/bench-transfer-ui.cjs <baseline-dist> <candidate-dist>
// ATLAS_PLAYWRIGHT and ATLAS_CHROME may point to existing local installations.
const {chromium} = require(process.env.ATLAS_PLAYWRIGHT || 'playwright-core');
const path = require('node:path');
const fs = require('node:fs');
const assert = require('node:assert/strict');
const builds = process.argv.slice(2).map(p=>path.resolve(p));
async function run() {
  assert.equal(builds.length,2);
  const browser=await chromium.launch({executablePath:process.env.ATLAS_CHROME,headless:true});
  try {
    for (const profiles of [4,400]) for(let round=0;round<5;round++) {
      for(const index of [round%2,1-round%2]) {
        const page=await browser.newPage({viewport:{width:1440,height:900}});
        await page.route('**/*',route=>{
          const url=new URL(route.request().url());
          if(url.hostname!=='atlas.test') return route.abort();
          const file=path.join(builds[index],decodeURIComponent(url.pathname==='/'?'index.html':url.pathname));
          if(!fs.existsSync(file)) return route.abort();
          const types={'.html':'text/html','.js':'text/javascript','.css':'text/css','.svg':'image/svg+xml','.woff2':'font/woff2'};
          return route.fulfill({path:file,contentType:types[path.extname(file)]});
        });
        await page.addInitScript(count=>{
          const servers=Array.from({length:count},(_,i)=>({type:'socks5',name:'profile-'+i,server:'127.0.0.1',port:2000+i}));
          const settings={selected:'AUTO',subscriptions:[{id:'bench',name:'Bench',source:'url',servers,updatedAt:0,maskedUrl:''}],
            groups:[],defaultRoute:'DIRECT',mode:'tun',routingMode:'rule',theme:'dark',favorites:[],startup:{},dns:{servers:[]},tunStack:'mixed'};
          const snapshot={status:'Disconnected',settings,logs:[],running:false,revision:1,duration:0};
          let id=0;
          window.isTauri=true;
          window.__TAURI_EVENT_PLUGIN_INTERNALS__={unregisterListener(){}};
          window.__TAURI_INTERNALS__={metadata:{currentWindow:{label:'main'},currentWebview:{label:'main'}},
            transformCallback(){return ++id},unregisterCallback(){},invoke:async(cmd,arg={})=>{
              if(cmd==='plugin:app|version')return '3.3.2';
              if(cmd==='request' && arg.action==='snapshot')return snapshot;
              if(cmd==='request' && arg.action==='latency_state')return {values:{},pending:[]};
              return null;
            }};
        },profiles);
        await page.goto('http://atlas.test',{waitUntil:'domcontentloaded'});
        const nav=page.getByRole('button',{name:'Серверы',exact:true});
        await nav.waitFor({timeout:10000});
        const readyMs=await page.evaluate(()=>performance.now());
        const navMs=await nav.evaluate(async el=>{
          const start=performance.now();
          el.click();
          await new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)));
          return performance.now()-start;
        });
        assert.equal(await page.locator('.server-card-select').count(),profiles);
        console.log(JSON.stringify({profiles,after:!!index,round,readyMs,navMs}));
        await page.close();
      }
    }
  } finally {await browser.close();}
}
run().catch(error=>{console.error(error);process.exitCode=1;});
