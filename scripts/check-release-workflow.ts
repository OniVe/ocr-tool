#!/usr/bin/env bun
// Static checks for .github/workflows/release.yml.
//
// 1. Parse the YAML and assert the idempotency contract: one release run per
//    ref, artifact uploads overwrite, and the release step creates *or* updates.
// 2. Run the release step against a fake `gh` on PATH for both branches:
//    `gh release view` failing must call `gh release create`; an existing
//    release must call `gh release upload --clobber` and `gh release edit`.
// 3. Check the release gate (exact H2 heading), the [workspace.package]
//    version parser in the workflow/package scripts, and the Windows checksum
//    instructions in the release body.
//
// Usage: bun scripts/check-release-workflow.ts

import { spawnSync } from "node:child_process";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

type Workflow = {
  concurrency?: { group?: string; "cancel-in-progress"?: boolean };
  jobs?: Record<string, { steps?: Array<Record<string, any>> }>;
};

const root = join(import.meta.dir, "..");
const workflowPath = join(root, ".github/workflows/release.yml");
const workflow = Bun.YAML.parse(readFileSync(workflowPath, "utf8")) as Workflow;
const ciWorkflow = Bun.YAML.parse(
  readFileSync(join(root, ".github/workflows/ci.yml"), "utf8"),
) as Workflow;

function fail(message: string): never {
  console.error(`FAIL: ${message}`);
  process.exit(1);
}

function runShell(
  work: string,
  script: string,
  env: Record<string, string> = {},
) {
  writeFileSync(join(work, "step.sh"), script);
  const result = spawnSync("bash", ["step.sh"], {
    cwd: work,
    encoding: "utf8",
    env: { ...process.env, ...env },
  });
  if (result.error) fail(`cannot run bash: ${result.error.message}`);
  return result;
}

if (workflow.concurrency?.group !== "release-${{ github.ref }}") {
  fail(`unexpected concurrency group: ${JSON.stringify(workflow.concurrency)}`);
}
if (workflow.concurrency?.["cancel-in-progress"] !== false) {
  fail("release concurrency must not cancel an in-progress run");
}

const ciJob = ciWorkflow.jobs?.["release-workflow-check"] as
  | Record<string, any>
  | undefined;
if (!ciJob) fail("ci.yml must define the release-workflow-check job");
if (ciJob["runs-on"] !== "windows-latest") {
  fail("release-workflow-check must run on windows-latest");
}
const ciSteps = (ciJob.steps ?? []) as Array<Record<string, any>>;
if (!ciSteps.some((step) => step.uses === "oven-sh/setup-bun@v2")) {
  fail("release-workflow-check must set up Bun");
}
if (
  !ciSteps.some(
    (step) =>
      typeof step.run === "string" &&
      step.run.includes("bun scripts/check-release-workflow.ts"),
  )
) {
  fail("release-workflow-check must run bun scripts/check-release-workflow.ts");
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
  'gh release create "$GITHUB_REF_NAME" --draft --verify-tag --title "$GITHUB_REF_NAME Release of ocr-tool" --notes-file body.md',
  'gh release edit "$GITHUB_REF_NAME" --draft=false --title "$GITHUB_REF_NAME Release of ocr-tool" --notes-file body.md',
]) {
  if (!releaseScript.includes(fragment)) {
    fail(`release step is missing: ${fragment}`);
  }
}

const artifactStep = (workflow.jobs?.release?.steps ?? []).find(
  (step) => step.name === "Verify release artifacts",
);
if (!artifactStep || typeof artifactStep.run !== "string") {
  fail("Verify release artifacts step is missing");
}
const artifactScript: string = artifactStep.run;
for (const fragment of [
  "set -euo pipefail",
  "shopt -s nullglob dotglob",
  "files=(dist/*)",
  '"ocr-tool-${version}-windows-x64.zip"',
  '"ocr-tool-${version}-linux-x64.tar.gz"',
  '"ocr-tool-${version}-macos-arm64.tar.gz"',
  'actual="$(printf',
  'expected="$(printf',
  'if [ "$actual" != "$expected" ]',
  'if [ ! -f "$path" ] || [ -L "$path" ] || [ ! -s "$path" ]',
]) {
  if (!artifactScript.includes(fragment)) {
    fail(`Verify release artifacts step is missing: ${fragment}`);
  }
}
if (artifactScript.includes("dist/*.zip")) {
  fail("Verify release artifacts must list every top-level dist entry, not only archives");
}

type ArtifactEntry = { name: string; kind: "file" | "empty" | "dir" | "symlink" };

function verifyArtifactsStatus(
  entries: ArtifactEntry[],
  version = "0.4.0",
): number | "symlink-unsupported" {
  const work = mkdtempSync(join(tmpdir(), "ocr-artifacts-"));
  mkdirSync(join(work, "dist"));
  for (const entry of entries) {
    const path = join(work, "dist", entry.name);
    if (entry.kind === "file") {
      writeFileSync(path, "x");
    } else if (entry.kind === "empty") {
      writeFileSync(path, "");
    } else if (entry.kind === "dir") {
      mkdirSync(path);
    } else {
      const target = join(work, "symlink-target");
      writeFileSync(target, "x");
      try {
        symlinkSync(target, path);
      } catch (error) {
        if (process.platform === "win32") return "symlink-unsupported";
        throw error;
      }
    }
  }
  writeFileSync(join(work, "step.sh"), artifactScript);
  const result = spawnSync("bash", ["step.sh"], {
    cwd: work,
    encoding: "utf8",
    env: { ...process.env, GITHUB_REF_NAME: `v${version}` },
  });
  if (result.error) {
    fail(`cannot run bash for Verify release artifacts: ${result.error.message}`);
  }
  return result.status ?? 1;
}

const artifactFile = (name: string): ArtifactEntry => ({ name, kind: "file" });
const releaseEntries = (version = "0.4.0"): ArtifactEntry[] => [
  { name: `ocr-tool-${version}-windows-x64.zip`, kind: "file" },
  { name: `ocr-tool-${version}-linux-x64.tar.gz`, kind: "file" },
  { name: `ocr-tool-${version}-macos-arm64.tar.gz`, kind: "file" },
];
const withFirstKind = (
  entries: ArtifactEntry[],
  kind: ArtifactEntry["kind"],
): ArtifactEntry[] =>
  entries.map((entry, index) => (index === 0 ? { ...entry, kind } : entry));
const artifactCases: Array<[string, ArtifactEntry[], number]> = [
  ["correct", releaseEntries(), 0],
  ["missing macOS", releaseEntries().slice(0, 2), 1],
  ["extra foreign archive", [...releaseEntries(), artifactFile("ocr-tool-0.3.0-windows-x64.zip")], 1],
  ["wrong version", [artifactFile("ocr-tool-0.4.1-windows-x64.zip"), ...releaseEntries().slice(1)], 1],
  ["empty dist", [], 1],
  ["extra non-archive (evil.txt)", [...releaseEntries(), artifactFile("evil.txt")], 1],
  ["empty expected archive", withFirstKind(releaseEntries(), "empty"), 1],
  ["directory with expected name", withFirstKind(releaseEntries(), "dir"), 1],
  ["symlink with expected name", withFirstKind(releaseEntries(), "symlink"), 1],
  ["extra uppercase .ZIP", [...releaseEntries(), artifactFile("EXTRA.ZIP")], 1],
  ["nested subdir", [...releaseEntries(), { name: "nested", kind: "dir" }], 1],
];
const artifactStatuses: string[] = [];
for (const [label, entries, expected] of artifactCases) {
  const status = verifyArtifactsStatus(entries);
  if (status === "symlink-unsupported") {
    artifactStatuses.push(`${label}=skipped`);
    continue;
  }
  if (status !== expected) {
    fail(`Verify release artifacts case ${label} returned ${status}, expected ${expected}`);
  }
  artifactStatuses.push(`${label}=${status}`);
}

// --- R1: release body gate must match an exact H2 heading -----------------
const composeStep = (workflow.jobs?.release?.steps ?? []).find(
  (step) => step.name === "Compose release notes",
);
if (!composeStep || typeof composeStep.run !== "string") {
  fail("Compose release notes step is missing");
}
const composeScript = composeStep.run;
if (!composeScript.includes("awk -v v=\"$version\"")) {
  fail("release body gate must use a literal awk prefix check");
}
if (!composeScript.includes("lead <= 3")) {
  fail("release body gate must limit the heading indentation to three spaces");
}
if (!composeScript.includes('index(body, "## [" v "]") == 1')) {
  fail("release body gate must match the heading at the start of the first non-empty line");
}
for (const literal of [
  'index(line, "ocr-tool-" v "-windows-x64.zip")',
  'index(line, "ocr-tool-" v "-linux-x64.tar.gz")',
  'index(line, "ocr-tool-" v "-macos-arm64.tar.gz")',
  'index(line, "blob/v" v "/CHANGELOG.md")',
]) {
  if (!composeScript.includes(literal)) {
    fail(`release body gate must check a literal release-body string: ${literal}`);
  }
}
if (composeScript.includes("grep -q")) {
  fail("release body gate must not use regex grep");
}

const realCargo = readFileSync(join(root, "Cargo.toml"), "utf8");
const realVersion = /\[workspace\.package\][\s\S]*?^\s*version = "([^"]+)"/m.exec(realCargo)?.[1];
if (!realVersion) fail("cannot read the workspace version from Cargo.toml");

function releaseBodyGate(body: string, version = "0.3.0"): number {
  const work = mkdtempSync(join(tmpdir(), "ocr-release-gate-"));
  mkdirSync(join(work, ".github"), { recursive: true });
  mkdirSync(join(work, "dist"), { recursive: true });
  writeFileSync(join(work, ".github", "release-body.md"), body);
  writeFileSync(
    join(work, "dist", "SHA256SUMS"),
    `abc123  ocr-tool-${version}-windows-x64.zip\n`,
  );
  return runShell(work, composeScript, { GITHUB_REF_NAME: `v${version}` }).status ?? 1;
}

function validReleaseBody(
  version = "0.3.0",
  heading = `## [${version}]`,
): string {
  return [
    heading,
    "",
    `- Windows: \`ocr-tool-${version}-windows-x64.zip\``,
    `- Linux: \`ocr-tool-${version}-linux-x64.tar.gz\``,
    `- macOS: \`ocr-tool-${version}-macos-arm64.tar.gz\``,
    `- Details: [CHANGELOG.md](https://github.com/onive/ocr-tool/blob/v${version}/CHANGELOG.md)`,
    "",
  ].join("\n");
}

const validBodies = [
  validReleaseBody(),
  validReleaseBody("0.3.0", "## [0.3.0](https://example.test)"),
  validReleaseBody("0.3.0", "   ## [0.3.0]"),
  validReleaseBody().replace(/\n/g, "\r\n"),
  `\n\n${validReleaseBody()}`,
];
for (const body of validBodies) {
  if (releaseBodyGate(body) !== 0) {
    fail(`release gate rejected a valid release body: ${JSON.stringify(body)}`);
  }
}

const validBody = validReleaseBody();
const invalidBodies = [
  validReleaseBody("0.3.0", "### [0.3.0]"),
  validReleaseBody("0.3.0", "text ## [0.3.0]"),
  validReleaseBody("0.3.0", "## [0.3.0-rc1]"),
  validReleaseBody("0.3.0", "## [0x2y0]"),
  validReleaseBody("0.3.0", "    ## [0.3.0]"),
  "```\n" + validBody,
  "<!--\n-->\n" + validBody,
  "<!-- x --> " + validBody,
  "<div>\n" + validBody + "</div>\n",
  "> " + validBody,
  validBody.replace("ocr-tool-0.3.0-windows-x64.zip", ""),
  validBody.replace(
    "ocr-tool-0.3.0-windows-x64.zip",
    "ocr-tool-0.3.1-windows-x64.zip",
  ),
  validBody.replace("blob/v0.3.0/CHANGELOG.md", "CHANGELOG.md"),
];
for (const body of invalidBodies) {
  if (releaseBodyGate(body) === 0) {
    fail(`release gate accepted an invalid release body: ${JSON.stringify(body)}`);
  }
}

const realReleaseBody = readFileSync(
  join(root, ".github/release-body.md"),
  "utf8",
);
if (releaseBodyGate(realReleaseBody, realVersion) !== 0) {
  fail("the current .github/release-body.md fails the release gate");
}

// --- R2: workspace version must come from [workspace.package] -------------
const guardStep = buildSteps.find(
  (step) => step.name === "Verify tag matches the workspace version",
);
if (!guardStep || typeof guardStep.run !== "string") {
  fail("Verify tag matches the workspace version step is missing");
}
const guardScript = guardStep.run;
if (guardScript.includes("sed -n 's/^version")) {
  fail("tag guard must not read the first version line with sed");
}
if (!guardScript.includes("awk") || !guardScript.includes("[workspace")) {
  fail("tag guard must read the [workspace.package] section with awk");
}

function guardStatus(cargoToml: string, tag = "v0.3.0"): number {
  const work = mkdtempSync(join(tmpdir(), "ocr-version-guard-"));
  writeFileSync(join(work, "Cargo.toml"), cargoToml);
  return runShell(work, guardScript, { GITHUB_REF_NAME: tag }).status ?? 1;
}

if (guardStatus(realCargo, "v" + realVersion) !== 0) {
  fail("tag guard rejects the real Cargo.toml");
}
const fakeCargo = [
  "[dependencies.foo]",
  'version = "0.4.0"',
  "",
  "[workspace.package]",
  'version = "0.3.0"',
  "",
].join("\n");
if (guardStatus(fakeCargo) !== 0) {
  fail("tag guard reads a dependency version instead of [workspace.package]");
}
const fakeCargoTolerant = [
  "  [dependencies.foo]",
  '    version = "0.4.0"',
  "",
  "  [workspace.package]",
  '    version = "0.3.0"',
  "",
].join("\r\n");
if (guardStatus(fakeCargoTolerant) !== 0) {
  fail("tag guard rejects leading spaces or CRLF in [workspace.package]");
}
const mismatchTag = realVersion === "0.3.0" ? "v0.4.0" : "v0.3.0";
if (guardStatus(realCargo, mismatchTag) === 0) {
  fail(`tag guard accepted ${mismatchTag} against the real Cargo ${realVersion}`);
}
if (guardStatus(fakeCargoTolerant, "v0.4.0") === 0) {
  fail("tag guard accepted a mismatched fake Cargo version");
}
const mismatchedCargo = fakeCargoTolerant.replace(
  'version = "0.3.0"',
  'version = "0.4.0"',
);
if (guardStatus(mismatchedCargo) === 0) {
  fail("tag guard accepted v0.3.0 against a fake Cargo 0.4.0");
}

const packageShPath = join(root, "scripts/package.sh");
const packageSh = readFileSync(packageShPath, "utf8");
if (packageSh.includes("grep -m1 '^version = \"")) {
  fail("package.sh must not read the first version line with grep");
}
if (!packageSh.includes("workspace\\.package")) {
  fail("package.sh must read the [workspace.package] section");
}
const versionAssignment = packageSh.match(/VERSION="\$\(awk[\s\S]*?\)"/)?.[0];
if (!versionAssignment) {
  fail("package.sh version parser is missing");
}

function packageShVersion(cargoToml: string): string {
  const work = mkdtempSync(join(tmpdir(), "ocr-package-sh-"));
  writeFileSync(join(work, "Cargo.toml"), cargoToml);
  const result = spawnSync(
    "bash",
    ["-c", `${versionAssignment}\nprintf '%s' "$VERSION"`],
    {
      cwd: work,
      encoding: "utf8",
      env: { ...process.env, ROOT: work },
    },
  );
  if (result.error) fail(`cannot run bash for package.sh: ${result.error.message}`);
  if ((result.status ?? 1) !== 0) {
    fail(`package.sh version parser failed: ${result.stderr}`);
  }
  return (result.stdout ?? "").trim();
}

if (packageShVersion(realCargo) !== realVersion) {
  fail("package.sh reads the wrong workspace version");
}
if (packageShVersion(fakeCargo) !== "0.3.0") {
  fail("package.sh reads a dependency version instead of [workspace.package]");
}
if (packageShVersion(fakeCargoTolerant) !== "0.3.0") {
  fail("package.sh rejects leading spaces or CRLF in [workspace.package]");
}
const packageSyntax = spawnSync("bash", ["-n", packageShPath], {
  encoding: "utf8",
});
if ((packageSyntax.status ?? 1) !== 0) {
  fail(`bash -n scripts/package.sh failed: ${packageSyntax.stderr}`);
}

const packagePs = readFileSync(join(root, "scripts/package.ps1"), "utf8");
if (packagePs.includes("Select-String -Path")) {
  fail("package.ps1 must not select the first version line");
}
if (!packagePs.includes("workspace\\.package")) {
  fail("package.ps1 must read the [workspace.package] section");
}

function copyRepoFile(work: string, relative: string) {
  const destination = join(work, relative);
  mkdirSync(dirname(destination), { recursive: true });
  copyFileSync(join(root, relative), destination);
}

const packageWork = mkdtempSync(join(tmpdir(), "ocr-package-ps-"));
copyRepoFile(packageWork, "scripts/package.ps1");
writeFileSync(
  join(packageWork, "Cargo.toml"),
  [
    "  [package]",
    '  name = "fake"',
    '  version = "0.1.0"',
    "",
    "  [dependencies.foo]",
    '    version = "0.4.0"',
    "",
    "  [workspace.package]",
    '    version = "0.3.0"',
    "",
  ].join("\r\n"),
);
for (const relative of [
  "README.md",
  "README.ru.md",
  "LICENSE",
  "CHANGELOG.md",
  "NOTICE",
  "SECURITY.md",
  "CONTRIBUTING.md",
  "docs/signing.md",
  "docs/verification.md",
  "samples/SOURCES.md",
  "third-party/llama.cpp-LICENSE",
  "third-party/README.md",
  "assets/fonts/OFL.txt",
  "assets/fonts/OFL-IBMPlexMono.txt",
  "assets/fonts/OFL-ArkPixel.txt",
  "assets/fonts/OFL-FusionPixel.txt",
  "assets/fonts/README.md",
]) {
  copyRepoFile(packageWork, relative);
}
mkdirSync(join(packageWork, "docs", "screenshots", "pixel-ui"), {
  recursive: true,
});
writeFileSync(join(packageWork, "docs/screenshots/pixel-ui/dummy.png"), "x");
mkdirSync(join(packageWork, "runtime", "windows-x64"), { recursive: true });
writeFileSync(join(packageWork, "runtime/windows-x64/dummy.txt"), "x");
mkdirSync(join(packageWork, "target", "release"), { recursive: true });
for (const exe of ["ocr-tool.exe", "ocr-tool-gui.exe"]) {
  writeFileSync(join(packageWork, "target", "release", exe), "x");
}
const packagePsResult = spawnSync(
  "pwsh",
  [
    "-NoProfile",
    "-File",
    join(packageWork, "scripts/package.ps1"),
    "-Target",
    "windows-x64",
    "-NoBuild",
  ],
  { cwd: packageWork, encoding: "utf8", env: { ...process.env } },
);
if (packagePsResult.error) {
  fail(`cannot run pwsh for package.ps1: ${packagePsResult.error.message}`);
}
if ((packagePsResult.status ?? 1) !== 0) {
  fail(
    `package.ps1 read the wrong workspace version: ${
      packagePsResult.stderr || packagePsResult.stdout
    }`,
  );
}
if (
  !existsSync(join(packageWork, "dist", "ocr-tool-0.3.0-windows-x64.zip"))
) {
  fail("package.ps1 did not produce ocr-tool-0.3.0-windows-x64.zip");
}

// --- R9: release body checksum instructions must compare -------------------
const releaseBody = readFileSync(join(root, ".github/release-body.md"), "utf8");
if (releaseBody.includes("certutil -hashfile")) {
  fail("Windows checksum instruction must compare, not only print a hash");
}
if (!releaseBody.includes("Get-FileHash <файл> -Algorithm SHA256")) {
  fail("Windows checksum instruction must use Get-FileHash");
}
if (!releaseBody.includes("docs/verification.md")) {
  fail("Windows checksum instruction must point to docs/verification.md");
}
for (const fragment of [
  "sha256sum -c SHA256SUMS",
  "shasum -a 256 -c SHA256SUMS",
  "sha256sum -c <архив>.sha256",
  "shasum -a 256 -c <архив>.sha256",
]) {
  if (!releaseBody.includes(fragment)) {
    fail(`release body lost a checksum instruction: ${fragment}`);
  }
}

type BranchResult = { status: number; stdout: string; stderr: string; commands: string[] };

function runBranch(viewRc: number, uploadRc = 0): BranchResult {
  const work = mkdtempSync(join(tmpdir(), "ocr-release-check-"));
  const bin = join(work, "bin");
  const dist = join(work, "dist");
  mkdirSync(bin);
  mkdirSync(dist);
  writeFileSync(join(dist, "ocr-tool-0.3.0-windows-x64.zip"), "x");
  writeFileSync(join(work, "body.md"), "notes\n");
  writeFileSync(join(work, "step.sh"), releaseScript);

  const gh = join(bin, "gh");
  writeFileSync(
    gh,
    [
      "#!/bin/sh",
      'printf "%s\\n" "$*" >> "$GH_LOG"',
      'if [ "$1 $2" = "release view" ]; then exit "${GH_VIEW_RC:-1}"; fi',
      'if [ "$1 $2" = "release upload" ]; then exit "${GH_UPLOAD_RC:-0}"; fi',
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
      'export GH_UPLOAD_RC="$UPLOAD_RC"',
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
      UPLOAD_RC: String(uploadRc),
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

const archive = "dist/ocr-tool-0.3.0-windows-x64.zip";
const title = "v9.9.9 Release of ocr-tool";
const createCommand = `release create v9.9.9 --draft --verify-tag --title ${title} --notes-file body.md`;
const uploadCommand = `release upload v9.9.9 ${archive} --clobber`;
const editCommand = `release edit v9.9.9 --draft=false --title ${title} --notes-file body.md`;

const created = runBranch(1);
if (created.status !== 0) {
  fail(`create branch failed: ${created.stderr || created.stdout}`);
}
if (
  created.commands.length !== 4 ||
  created.commands[0] !== "release view v9.9.9" ||
  created.commands[1] !== createCommand ||
  created.commands[2] !== uploadCommand ||
  created.commands[3] !== editCommand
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
  updated.commands[1] !== uploadCommand ||
  updated.commands[2] !== editCommand
) {
  fail(`unexpected update-branch commands: ${JSON.stringify(updated.commands)}`);
}

const failedUpload = runBranch(1, 1);
if (failedUpload.status === 0) {
  fail("a failed upload must fail the release step");
}
if (
  failedUpload.commands.length !== 3 ||
  failedUpload.commands[0] !== "release view v9.9.9" ||
  failedUpload.commands[1] !== createCommand ||
  failedUpload.commands[2] !== uploadCommand
) {
  fail(`unexpected failed-upload commands: ${JSON.stringify(failedUpload.commands)}`);
}

console.log(`release artifacts: ${artifactStatuses.join(", ")}`);
console.log("OK: release workflow YAML and create/upload/publish branches");
