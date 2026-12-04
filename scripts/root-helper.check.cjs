const { test } = require('node:test');
const assert = require('node:assert/strict');
const { verifyImports } = require('./verify-root-helper.cjs');
const { sourceInventory, verifyInventory, verifyCompilerInputs } = require('./root-installer-inputs.cjs');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
test('bootstrap accepts Windows libraries and rejects redistributable or sibling dependencies', () => {
  verifyImports(['KERNEL32.dll', 'USERENV.dll', 'api-ms-win-crt-runtime-l1-1-0.dll']);
  for (const external of ['VCRUNTIME140.dll', 'VCRUNTIME140_1.dll', 'MSVCP140.dll', 'libcef.dll', 'libssl.dll']) {
    assert.throws(() => verifyImports(['kernel32.dll', external]), /external DLL/);
  }
  assert.throws(() => verifyImports([]), /no inspectable/);
});

test('bootstrap receipt covers the embedded LAN script and the native icon', () => {
  const root = path.resolve(__dirname, '..');
  const sources = sourceInventory(root);
  const script = sources.find(item => item.path === 'src-tauri/src/lan_trust.ps1');
  assert.ok(script?.embeddedSha256);
  assert.ok(sources.some(item => item.path === 'src-tauri/icons/icon.ico'));
  verifyInventory(sources, sources);
  assert.throws(() => verifyInventory(sources, sources.filter(item => item !== script)), /Rebuild/);
  assert.throws(() => verifyInventory(sources, sources.map(item => item === script ? {...item, embeddedSha256:'00'} : item)), /Rebuild/);
  assert.throws(() => verifyInventory(sources, [...sources, script]), /Duplicate/);
});

test('unlisted compiler inputs fail even in a directory containing spaces', t => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'atlas source test '));
  t.after(() => fs.rmSync(root, {recursive:true, force:true}));
  const dep = path.join(root, 'atlas.d');
  const escaped = name => path.join(root, name).replace(/ /g, '\\ ');
  const listed = [{path:'main.rs'}];
  fs.writeFileSync(dep, `atlas.exe: ${escaped('main.rs')}\n`);
  verifyCompilerInputs(root, dep, listed);
  fs.writeFileSync(dep, `atlas.exe: ${escaped('main.rs')} ${escaped('new.ps1')}\n`);
  assert.throws(() => verifyCompilerInputs(root, dep, listed), /Unrecorded/);
});
