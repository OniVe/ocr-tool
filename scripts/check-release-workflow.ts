#!/usr/bin/env bun
// Static checks for .github/workflows/release.yml.
//
// 1. Parse the YAML and assert the idempotency contract: one release run per
//    ref, artifact uploads overwrite, and the release step creates *or* updates.
// 2. Run the release step against a fake `gh` on PATH for both branches:
//    `gh release view` failing must call `gh release create`; an existing
//    release must call `gh release upload --clobber` and `gh release edit`.
//
// Usage: bun scripts/check-release-workflow.ts

import { spawnSync } from "node:child_process";
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

type Workflow = {
  concurrency?: { group?: string; "cancel-in-progress"?: boolean };
  jobs?: Record<string, { steps?: Array<Record<string, any>> }>;
};

const root = join(import.meta.dir, "..");
const workflowPath = join(root, ".github/workflows/release.yml");
const workflow = Bun.YAML.parse(readFileSync(workflowPath, "utf8")) as Workflow;

function fail(message: string): never {
  console.error(`FAIL: ${message}`);
  process.exit(1);
}

if (workflow.concurrency?.group !== "release-${{ github.ref }}") {
  fail(`unexpected concurrency group: ${JSON.stringify(workflow.concurrency)}`);
}
if (workflow.concurrency?.["cancel-in-progress"] !== false) {
  fail("release concurrency must not cancel an in-progress run");
}

const buildSteps = workflow.jobs?.build?.steps ?? [];
const upload = buildSteps.find(
  (step) => step.uses === "actions/upload-artifact@v4",
);
if (!upload) fail("actions/upload-artifact@v4 step is missing");
if (upload.with?.overwrite !== true) {
  fail("upload-artifact must set overwrite: true");
}

const releaseStep = (workflow.jobs?.release?.steps ?? []).find(
  (step) => step.name === "Create or update GitHub release",
);
if (!releaseStep || typeof releaseStep.run !== "string") {
  fail("Create or update GitHub release step is missing");
}
const releaseScript: string = releaseStep.run;
for (const fragment of [
  'if gh release view "$GITHUB_REF_NAME"',
  'gh release upload "$GITHUB_REF_NAME" dist/* --clobber',
  'gh release edit "$GITHUB_REF_NAME" --title "$GITHUB_REF_NAME Release of ocr-tool" --notes-file body.md',
  'gh release create "$GITHUB_REF_NAME" dist/* --title "$GITHUB_REF_NAME Release of ocr-tool" --notes-file body.md',
]) {
  if (!releaseScript.includes(fragment)) {
    fail(`release step is missing: ${fragment}`);
  }
}

type BranchResult = { status: number; stdout: string; stderr: string; commands: string[] };

function runBranch(viewRc: number): BranchResult {
  const work = mkdtempSync(join(tmpdir(), "ocr-release-check-"));
  const bin = join(work, "bin");
  const dist = join(work, "dist");
  mkdirSync(bin);
  mkdirSync(dist);
  writeFileSync(join(dist, "ocr-tool-0.2.0-windows-x64.zip"), "x");
  writeFileSync(join(work, "body.md"), "notes\n");
  writeFileSync(join(work, "step.sh"), releaseScript);

  const gh = join(bin, "gh");
  writeFileSync(
    gh,
    [
      "#!/bin/sh",
      'printf "%s\\n" "$*" >> "$GH_LOG"',
      'if [ "$1 $2" = "release view" ]; then exit "${GH_VIEW_RC:-1}"; fi',
      "exit 0",
      "",
    ].join("\n"),
  );
  chmodSync(gh, 0o755);

  const runner = join(work, "run.sh");
  writeFileSync(
    runner,
    [
      "#!/usr/bin/env bash",
      "set -euo pipefail",
      'cd "$WORK"',
      'export PATH="$(cd "$BIN" && pwd):$PATH"',
      'export GH_LOG="$WORK/gh.log"',
      'export GH_VIEW_RC="$VIEW_RC"',
      'export GITHUB_REF_NAME=v9.9.9',
      'export GH_TOKEN=test-token',
      'export GH_REPO=test/repo',
      "bash step.sh",
      "",
    ].join("\n"),
  );

  const result = spawnSync("bash", [runner], {
    encoding: "utf8",
    env: {
      ...process.env,
      WORK: work,
      BIN: bin,
      VIEW_RC: String(viewRc),
    },
  });
  if (result.error) fail(`cannot run bash: ${result.error.message}`);

  let commands: string[] = [];
  try {
    commands = readFileSync(join(work, "gh.log"), "utf8")
      .trim()
      .split(/\r?\n/)
      .filter(Boolean);
  } catch {
    commands = [];
  }
  return {
    status: result.status ?? 1,
    stdout: result.stdout ?? "",
    stderr: result.stderr ?? "",
    commands,
  };
}

const archive = "dist/ocr-tool-0.2.0-windows-x64.zip";
const title = "v9.9.9 Release of ocr-tool";

const created = runBranch(1);
if (created.status !== 0) {
  fail(`create branch failed: ${created.stderr || created.stdout}`);
}
if (
  created.commands.length !== 2 ||
  created.commands[0] !== "release view v9.9.9" ||
  created.commands[1] !==
    `release create v9.9.9 ${archive} --title ${title} --notes-file body.md`
) {
  fail(`unexpected create-branch commands: ${JSON.stringify(created.commands)}`);
}

const updated = runBranch(0);
if (updated.status !== 0) {
  fail(`update branch failed: ${updated.stderr || updated.stdout}`);
}
if (
  updated.commands.length !== 3 ||
  updated.commands[0] !== "release view v9.9.9" ||
  updated.commands[1] !==
    `release upload v9.9.9 ${archive} --clobber` ||
  updated.commands[2] !==
    `release edit v9.9.9 --title ${title} --notes-file body.md`
) {
  fail(`unexpected update-branch commands: ${JSON.stringify(updated.commands)}`);
}

console.log("OK: release workflow YAML and create/update branches");
