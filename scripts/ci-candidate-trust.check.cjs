const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawnSync } = require("node:child_process");
const YAML = require("yaml");

test("release credentials are not passed to the PR signing step", () => {
  const workflow = id => YAML.parse(fs.readFileSync(".github/workflows/" + id + ".yml", "utf8"));
  const installer = workflow("pr-installer").jobs.installer.steps;
  const production = installer.find(s => s.env?.TAURI_SIGNING_PRIVATE_KEY);
  assert.match(production.if,/github.ref == 'refs\/heads\/main'/);
  assert.match(production.if,/github.event_name == 'push'/);
  const candidate = installer.find(s => s.run?.includes("New-CiCandidateTrust"));
  assert(!candidate.env);
  assert.match(candidate.run,/-Signed/);
  assert.match(candidate.if,/github.ref != 'refs\/heads\/main'/);
  const called = workflow("connected-upgrade").jobs["build-installer"];
  for (const value of Object.values(called.secrets)) {
    assert.match(value,/github.ref == 'refs\/heads\/main'/);
    assert.match(value,/github.event_name == 'push'/);
    assert.match(value,/\|\| ''/);
  }
  assert(!Object.values(workflow("release").jobs).some(job => job.secrets === "inherit"));
  const release = workflow("release");
  assert.equal(release.permissions.contents, "read");
  assert.equal(release.jobs["publish-windows"].permissions.contents, "write");
});

test("a disposable candidate signs and verifies bytes, restores baseline trust and cannot enter production", { skip: process.platform !== "win32" }, t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "atlas-ci-verification-"));
  t.after(() => fs.rmSync(dir, {recursive:true, force:true}));
  const shipped = fs.readFileSync("src-tauri/tauri.conf.json");
  fs.mkdirSync(path.join(dir,"src-tauri"));
  fs.writeFileSync(path.join(dir,"src-tauri/tauri.conf.json"), shipped);
  fs.mkdirSync(path.join(dir,"candidate-installer"));
  fs.writeFileSync(path.join(dir,"package.json"), JSON.stringify({name:"atlas-fixture",version:"1.0.0",scripts:{tauri:'node "'+require.resolve("@tauri-apps/cli/tauri.js")+'"'}}));
  fs.writeFileSync(path.join(dir,"sample.bin"), "Atlas CI synthetic data");
  const helper = path.resolve("scripts/ci-candidate-trust.ps1");
  const verifier = path.resolve("scripts/verify-installer.cjs");
  const script = [
    "$ErrorActionPreference='Stop'",
    ". $env:ATLAS_FIXTURE_HELPER",
    "New-CiCandidateTrust",
    "npm.cmd run tauri -- signer sign sample.bin | Out-Null",
    "if ($LASTEXITCODE -ne 0) {throw 'sign failed'}",
    "Copy-Item artifacts/release/ci-verification.pub candidate-installer/ci-verification.pub",
    "Copy-Item shipped.json src-tauri/tauri.conf.json -Force",
    "Invoke-WithCiCandidateTrust -FixtureMode $true -Action { node $env:ATLAS_FIXTURE_VERIFY sample.bin; if ($LASTEXITCODE -ne 0) {throw 'verify failed'} }",
    "$blocked=$false; try { Invoke-WithCiCandidateTrust -FixtureMode $false -Action { throw 'unexpected call' } } catch { $blocked=$_.Exception.Message -like '*CI trust root*' }",
    "if (-not $blocked) {throw 'fixture key was accepted for release'}",
    "exit 0",
  ].join("\n");
  fs.writeFileSync(path.join(dir,"shipped.json"), shipped);
  const result = spawnSync("pwsh.exe",["-NoProfile","-NonInteractive","-Command",script],
    {cwd:dir,encoding:"utf8",timeout:60000,windowsHide:true,env:{...process.env,GITHUB_ACTIONS:"true",GITHUB_REF:"refs/pull/42/merge",GITHUB_EVENT_NAME:"pull_request",RUNNER_TEMP:dir,
      TAURI_SIGNING_PRIVATE_KEY:"",TAURI_SIGNING_PRIVATE_KEY_PASSWORD:"",ATLAS_FIXTURE_HELPER:helper,ATLAS_FIXTURE_VERIFY:verifier}});
  assert.ifError(result.error);
  assert.equal(result.status,0,result.stderr);
  assert.deepEqual(fs.readFileSync(path.join(dir,"src-tauri/tauri.conf.json")),shipped);
});

