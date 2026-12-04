const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const cp = require("node:child_process");
const YAML = require("yaml");
test("only the small online entry point may be distributed through the Git tree", () => {
  const r = cp.spawnSync("git", ["ls-files", "--cached"], { encoding: "utf8" });
  assert.equal(r.status, 0);
  const forbidden = r.stdout
    .split(/\r?\n/)
    .filter(
      (p) =>
        /^installer\//i.test(p) ||
        (/\.exe(?:\.sig)?$/i.test(p) && p !== "Install Atlas.exe" && !p.startsWith("src-tauri/resources/")),
    );
  assert.deepEqual(forbidden, []);
  assert(fs.statSync("Install Atlas.exe").size < 25 * 1024 * 1024);
  assert(
    !fs.existsSync(".gitattributes") ||
      !/filter=lfs/.test(fs.readFileSync(".gitattributes", "utf8")),
  );
});
test("main pushes publish automatically; manual retries and signed verification remain gated", () => {
  const workflow = YAML.parse(
    fs.readFileSync(".github/workflows/release.yml", "utf8"),
  );
  assert(workflow.on.workflow_dispatch);
  assert.deepEqual(workflow.on.push.branches, ["main"]);
  assert(!workflow.on.pull_request && !workflow.on.pull_request_target);
  assert.match(workflow.jobs["publish-windows"].if, /refs\/heads\/main/);
  assert.match(workflow.jobs["publish-windows"].if, /inputs.confirmation/);
  assert.match(workflow.jobs["publish-windows"].if, /github.event_name == 'push'/);
  assert.match(workflow.jobs["publish-windows"].if, /needs.release-readiness.outputs.version/);
  const script = fs.readFileSync("scripts/publish-verified-update.ps1", "utf8");
  for (const requirement of [
    "workflow_dispatch",
    "'push'",
    "ATLAS_RELEASE_AUTHORIZATION",
    "ATLAS_BUILD_ID",
    "GITHUB_SHA",
    "prepare-release.cjs",
    "test-packaged-installer.ps1",
  ])
    assert(script.includes(requirement));
});
test("one public full installer is paired with metadata and temporary CI evidence", () => {
  const version = JSON.parse(fs.readFileSync("package.json")).version;
  assert.match(version, /^\d+\.\d+\.\d+$/);
  const build = fs.readFileSync("scripts/build-release-installer.ps1", "utf8");
  assert(build.includes("Atlas-Setup-${version}.exe"));
  assert(build.includes("verify-transactional-installer.ps1"));
  const pr = YAML.parse(
    fs.readFileSync(".github/workflows/pr-installer.yml", "utf8"),
  );
  assert(
    pr.jobs.installer.steps.some((s) =>
      s.with?.path?.includes("Atlas-Setup-*.exe"),
    ),
  );
});

test("the Windows updater checks metadata without enabling archive installation", () => {
  const manifest = fs.readFileSync("src-tauri/Cargo.toml", "utf8");
  const updater = manifest.split(/\r?\n/).find(line => line.startsWith("tauri-plugin-updater ="));
  assert.match(updater, /default-features\s*=\s*false/);
  assert.match(updater, /"rustls-tls"/);
  assert.match(updater, /"system-proxy"/);
  assert.doesNotMatch(updater, /"zip"/);
  const { permissions } = JSON.parse(fs.readFileSync("src-tauri/capabilities/default.json"));
  assert.deepEqual(permissions.filter(permission => permission.startsWith("updater:")), ["updater:allow-check"]);
});

test("external GitHub Actions are pinned to immutable revisions", () => {
  for (const file of fs.readdirSync(".github/workflows").filter(name => name.endsWith(".yml"))) {
    const { jobs } = YAML.parse(fs.readFileSync(".github/workflows/" + file, "utf8"));
    for (const job of Object.values(jobs)) {
      for (const item of [job, ...(job.steps || [])]) {
        if (!item.uses || item.uses.startsWith("./")) continue;
        assert.match(item.uses, /@[0-9a-f]{40}$/, file + " → " + item.uses);
      }
    }
  }
});
