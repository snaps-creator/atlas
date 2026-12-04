const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");

// The release verifier checks package.version separately against the receipt.
const fixed = [
  "scripts/build-root-installer.ps1", "scripts/initialize-msvc.ps1",
  "scripts/root-installer-inputs.cjs", "scripts/root-installer/Program.cs",
  "scripts/root-installer/Cargo.lock", "scripts/root-installer/Cargo.toml",
  "scripts/root-installer/build.rs", "src-tauri/icons/icon.ico", "src-tauri/src/updater_main.rs",
];

function sourceInventory(root) {
  const seen = new Map();
  const embedded = new Set();
  function visit(relative) {
    const normalized = path.posix.normalize(relative);
    if (normalized.startsWith("../") || path.isAbsolute(normalized)) throw Error("Source outside repository");
    if (seen.has(normalized)) return;
    const data = fs.readFileSync(path.join(root, normalized));
    // Keep byte-exact digests for binary resources. Source files retain the
    // historical receipt's UTF-8 BOM and CRLF normalization.
    const isText = /\.(?:rs|ps1|json|toml|lock|cs|cjs)$/.test(normalized);
    const content = isText ? data.toString("utf8").replace(/^\uFEFF/, "").replace(/\r\n/g, "\n") : data;
    seen.set(normalized, crypto.createHash("sha256").update(content).digest("hex"));
    if (!normalized.endsWith(".rs")) return;
    const parent = path.posix.dirname(normalized);
    for (const mod of content.matchAll(/^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;/gm)) {
      const directory = normalized === "src-tauri/src/updater_main.rs" || path.posix.basename(normalized) === "mod.rs"
        ? parent : normalized.slice(0, -3);
      const base = path.posix.join(directory, mod[1]);
      const choices = [base + ".rs", path.posix.join(base, "mod.rs")].filter(p => fs.existsSync(path.join(root, p)));
      if (choices.length !== 1) throw Error("Ambiguous or missing module " + base);
      visit(choices[0]);
    }
    for (const include of content.matchAll(/\binclude_(?:str|bytes)!\s*\(\s*"([^"]+)"/g)) {
      const member = path.posix.join(parent, include[1]);
      embedded.add(member);
      visit(member);
    }
  }
  for (const file of fixed) visit(file);
  return [...seen].sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0)
    .map(([source, sha256]) => {
      const row = {path:source, sha256};
      if (embedded.has(source)) row.embeddedSha256 = crypto.createHash("sha256").update(fs.readFileSync(path.join(root, source))).digest("hex");
      return row;
    });
}

// Rust's dep-info independently checks the files actually selected by this build.
// Rustc escapes spaces in paths with a backslash, including on Windows.
function verifyCompilerInputs(root, depFile, inputs) {
  const line = fs.readFileSync(depFile, "utf8").split(/\r?\n/)[0];
  const sep = line.indexOf(": ");
  if (sep < 0) throw Error("Unexpected Cargo dep-info format");
  const tokens = line.slice(sep + 2).match(/(?:\\ |[^ ])+/g) || [];
  const tracked = new Set(inputs.map(item => path.resolve(root, item.path).toLowerCase()));
  const target = path.dirname(path.resolve(depFile));
  const generated = path.join(target, "build") + path.sep;
  if (!tokens.length) throw Error("Empty Cargo dep-info");
  for (const token of tokens) {
    const file = path.resolve(root, token.replace(/\\ /g, " "));
    const isGenerated = file.startsWith(generated) && /^atlas-setup-host-[\da-f]+[\\/]out[\\/]install-receipt\.json$/i.test(file.slice(generated.length));
    if (isGenerated && fs.readFileSync(file, "utf8") === "null") continue;
    if (!tracked.has(file.toLowerCase())) throw Error("Unrecorded bootstrap compiler input: " + file);
  }
}

function verifyInventory(expected, recorded) {
  if (!Array.isArray(recorded)) throw Error("Missing root installer source inventory");
  const files = new Map(recorded.map(item => [item.path, item]));
  if (files.size !== recorded.length) throw Error("Duplicate root installer source");
  for (const item of expected) {
    const candidate = files.get(item.path);
    if (!candidate || candidate.sha256 !== item.sha256 || candidate.embeddedSha256 !== item.embeddedSha256) {
      throw Error("Rebuild Install Atlas.exe after changing " + item.path);
    }
    files.delete(item.path);
  }
  if (files.size) throw Error("Unexpected root installer source: " + [...files.keys()][0]);
}

module.exports = {sourceInventory, verifyInventory, verifyCompilerInputs};
if (require.main === module) {
  const root = path.resolve(__dirname, "..");
  const inputs = sourceInventory(root);
  if (process.argv.length === 2) process.stdout.write(JSON.stringify(inputs));
  else if (process.argv.length === 4 && process.argv[2] === "--compiled") {
    verifyCompilerInputs(root, process.argv[3], inputs);
    process.stdout.write(JSON.stringify(inputs));
  } else if (process.argv.length === 4 && process.argv[2] === "--verify") {
    const receipt = JSON.parse(fs.readFileSync(process.argv[3], "utf8").replace(/^\uFEFF/, ""));
    verifyInventory(inputs, receipt.sources);
  } else throw Error("Expected an empty command or --verify <receipt>");
}
