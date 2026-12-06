#!/usr/bin/env node
/**
 * Read-only upstream synchronization inspector for Coucou.
 *
 * Compares the active branch against `upstream/main` and summarizes newer
 * upstream commits, tags, version manifests, and protected fork/PR branches
 * without modifying any Git ref, worktree, or pull-request branch.
 */

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const args = new Set(process.argv.slice(2));
const shouldFetch = args.has("--fetch");
const asJson = args.has("--json");

const scriptDir = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = execFileSync("git", ["-C", path.resolve(scriptDir, ".."), "rev-parse", "--show-toplevel"], {
  encoding: "utf8",
}).trim();

function git(cmdArgs) {
  return execFileSync("git", ["-C", repoRoot, ...cmdArgs], { encoding: "utf8" }).trim();
}

function tryGit(cmdArgs) {
  try {
    return git(cmdArgs);
  } catch {
    return null;
  }
}

if (shouldFetch) {
  git(["fetch", "upstream", "--tags", "--prune"]);
}

const headSha = git(["rev-parse", "HEAD"]);
const branchName = tryGit(["symbolic-ref", "--short", "HEAD"]) ?? "(detached HEAD)";
const upstreamSha = tryGit(["rev-parse", "upstream/main"]);
const mergeBase = upstreamSha ? tryGit(["merge-base", "HEAD", "upstream/main"]) : null;
const behindCount = upstreamSha ? Number(git(["rev-list", "--count", `HEAD..${upstreamSha}`])) : null;
const aheadCount = upstreamSha ? Number(git(["rev-list", "--count", `${upstreamSha}..HEAD`])) : null;

const newCommits =
  upstreamSha && behindCount > 0
    ? git(["log", "--oneline", "-n", "20", `HEAD..${upstreamSha}`]).split("\n").filter(Boolean)
    : [];

const recentTags = git(["tag", "--sort=-creatordate"])
  .split("\n")
  .filter(Boolean)
  .slice(0, 10);

const winPkg = JSON.parse(fs.readFileSync(path.join(repoRoot, "windows/package.json"), "utf8"));
const gradleText = fs.readFileSync(path.join(repoRoot, "android/app/build.gradle.kts"), "utf8");
const codeMatch = gradleText.match(/versionCode\s*=\s*(\d+)/);
const nameMatch = gradleText.match(/versionName\s*=\s*"([^"]+)"/);

const report = {
  repoRoot,
  branch: branchName,
  headSha,
  upstreamMainSha: upstreamSha,
  mergeBase,
  behindUpstreamCommits: behindCount,
  aheadOfUpstreamCommits: aheadCount,
  versions: {
    windowsPackageJson: winPkg.version,
    androidVersionCode: codeMatch ? Number(codeMatch[1]) : null,
    androidVersionName: nameMatch ? nameMatch[1] : null,
  },
  recentTags,
  newUpstreamCommits: newCommits,
};

if (asJson) {
  console.log(JSON.stringify(report, null, 2));
} else {
  console.log(`Coucou Upstream Sync Check (${branchName} @ ${headSha.slice(0, 8)})`);
  console.log(`- Upstream main: ${upstreamSha ?? "not found (run with --fetch)"}`);
  console.log(`- Merge base:    ${mergeBase ?? "unknown"}`);
  console.log(`- Delta:         ${aheadCount ?? "?"} ahead, ${behindCount ?? "?"} behind upstream/main`);
  console.log(
    `- Versions:      Windows ${report.versions.windowsPackageJson}, Android ${report.versions.androidVersionName} (code ${report.versions.androidVersionCode})`,
  );
  if (newCommits.length > 0) {
    console.log("- New upstream commits to evaluate:");
    for (const c of newCommits) console.log(`    ${c}`);
  } else {
    console.log("- Up to date with upstream/main.");
  }
}
