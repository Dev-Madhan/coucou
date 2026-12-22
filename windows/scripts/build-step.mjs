// Runs package.json build scripts without leaking pnpm-specific `npm_config_*` env vars to npm
// and without clobbering case-insensitive Windows `Path` / `PATH` lookups.
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { delimiter, dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const binDir = resolve(root, "node_modules", ".bin");
const pkg = JSON.parse(readFileSync(resolve(root, "package.json"), "utf8"));
const env = { ...process.env };

function mergePath(targetEnv, prependDirs = []) {
  // On Windows, `{ ...process.env }` often contains mixed-case `Path` instead of `PATH`.
  // Setting `env.PATH` directly creates a duplicate key that shadows `env.Path` in CreateProcess
  // and wipes system tools like `cargo`. Merge all `/^path$/i` keys into a single `PATH`.
  const pathKeys = Object.keys(targetEnv).filter((k) => /^path$/i.test(k));
  const existingDirs = pathKeys.flatMap((k) => (targetEnv[k] || "").split(delimiter).filter(Boolean));
  for (const k of pathKeys) delete targetEnv[k];
  const seen = new Set();
  const merged = [];
  for (const dir of [...prependDirs, ...existingDirs]) {
    const key = process.platform === "win32" ? dir.toLowerCase() : dir;
    if (seen.has(key)) continue;
    seen.add(key);
    merged.push(dir);
  }
  targetEnv.PATH = merged.join(delimiter);
}

function hasMsvcOnPath(pathValue) {
  return (pathValue || "").split(delimiter).some((dir) => {
    if (!dir) return false;
    return existsSync(resolve(dir, "link.exe")) && existsSync(resolve(dir, "cl.exe"));
  });
}

function findVcvarsScript(targetEnv) {
  const roots = [targetEnv["ProgramFiles(x86)"], targetEnv.ProgramFiles].filter(Boolean);
  const versions = ["18", "2022", "2019", "2017"];
  const editions = ["BuildTools", "Enterprise", "Professional", "Community", "Preview"];
  const scriptName = process.arch === "arm64" ? "vcvarsarm64.bat" : "vcvars64.bat";
  for (const base of roots) {
    for (const ver of versions) {
      for (const edition of editions) {
        const candidate = resolve(
          base,
          "Microsoft Visual Studio",
          ver,
          edition,
          "VC",
          "Auxiliary",
          "Build",
          scriptName,
        );
        if (existsSync(candidate)) return candidate;
      }
    }
  }
  return null;
}

function loadMsvcEnv(targetEnv) {
  if (hasMsvcOnPath(targetEnv.PATH)) return;
  const vcvars = findVcvarsScript(targetEnv);
  if (!vcvars) return;
  // Pass verbatim quoting to cmd.exe so spaces and `(x86)` survive intact.
  const output = execFileSync(
    "cmd.exe",
    ["/d", "/s", "/c", `"call "${vcvars}" >nul && set"`],
    {
      env: targetEnv,
      encoding: "utf8",
      windowsVerbatimArguments: true,
      windowsHide: true,
    },
  );
  for (const line of output.split(/\r?\n/)) {
    const eq = line.indexOf("=");
    if (eq <= 0) continue; // skip blank lines and cmd hidden `=C:=...` vars
    const key = line.slice(0, eq);
    const val = line.slice(eq + 1);
    if (/^path$/i.test(key)) {
      targetEnv.PATH = val;
    } else {
      targetEnv[key] = val;
    }
  }
}

const prependDirs = [binDir];
mergePath(env, prependDirs);
if (process.platform === "win32") {
  const home = env.USERPROFILE || env.HOME || "";
  const cargoBin = env.CARGO_HOME
    ? resolve(env.CARGO_HOME, "bin")
    : home
      ? resolve(home, ".cargo", "bin")
      : "";
  if (cargoBin && existsSync(cargoBin)) {
    prependDirs.push(cargoBin);
  }
  // VS 2026 BuildTools (`v18.0`) may not be returned by `vswhere.exe` on all machines,
  // leaving `cargo` unable to find MSVC `link.exe` unless `vcvars64.bat` is loaded.
  loadMsvcEnv(env);
  mergePath(env, prependDirs);
}

for (const key of Object.keys(env)) {
  if (
    /^npm_config_(npm_globalconfig|verify_deps_before_run|_jsr_registry)$/i.test(key)
  ) {
    delete env[key];
  }
}

for (const name of process.argv.slice(2)) {
  const cmd = pkg.scripts?.[name];
  if (!cmd) {
    console.error(`Unknown script in package.json: ${name}`);
    process.exit(1);
  }
  execFileSync(cmd, { cwd: root, env, stdio: "inherit", shell: true });
}
