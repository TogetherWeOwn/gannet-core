const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join, resolve } = require("node:path");
const { test } = require("node:test");

const ROOT = resolve(__dirname, "..");
const SCRIPT = join(ROOT, "scripts", "lint-workflows.sh");
const HOOK = join(ROOT, ".githooks", "pre-commit");

function runLint(cwd, args = []) {
  return spawnSync("bash", ["scripts/lint-workflows.sh", ...args], {
    cwd,
    encoding: "utf8",
  });
}

function git(cwd, args) {
  return execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
}

function initGitRepo(dir) {
  git(dir, ["init", "-q", "-b", "main"]);
  git(dir, ["config", "user.email", "test@example.com"]);
  git(dir, ["config", "user.name", "Test"]);
}

function makeSyntheticRepo(files, { commit = true, installHook = false } = {}) {
  const dir = mkdtempSync(join(tmpdir(), "gannet-wf-lint-"));
  initGitRepo(dir);
  mkdirSync(join(dir, "scripts"), { recursive: true });
  copyFileSync(SCRIPT, join(dir, "scripts", "lint-workflows.sh"));
  if (installHook) {
    mkdirSync(join(dir, ".githooks"), { recursive: true });
    copyFileSync(HOOK, join(dir, ".githooks", "pre-commit"));
    git(dir, ["config", "core.hooksPath", ".githooks"]);
  }
  for (const [relPath, content] of Object.entries(files)) {
    const absPath = join(dir, relPath);
    mkdirSync(resolve(absPath, ".."), { recursive: true });
    writeFileSync(absPath, content, "utf8");
  }
  if (commit) {
    git(dir, ["add", "."]);
    git(dir, ["commit", "-q", "--no-verify", "-m", "init"]);
  }
  return dir;
}

const BROKEN_EXPR_WORKFLOW = `name: Planted broken expression
on:
  pull_request:
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - run: echo "\${{ github.planted_nonexistent_property }}"
`;

const UNSAFE_TRIGGER_WORKFLOW = `name: Planted unsafe trigger
on:
  pull_request_target:
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - run: echo "ok"
`;

const VALID_WORKFLOW = `name: Valid synthetic check
on:
  pull_request:
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - run: echo "ok"
`;

const ZIZMOR_DISABLE_SELF_REPO = `rules:
  self-repository:
    disable: true
`;

test("repository workflows pass pinned actionlint and zizmor", () => {
  const res = runLint(ROOT);
  assert.equal(res.status, 0, `scripts/lint-workflows.sh failed:\n${res.stdout}${res.stderr}`);
});

test("pre-commit hook refuses planted broken expression and unsafe trigger under 5s", () => {
  const dir = makeSyntheticRepo({ ".github/workflows/ok.yml": VALID_WORKFLOW }, { installHook: true });
  try {
    writeFileSync(join(dir, ".github/workflows/broken.yml"), BROKEN_EXPR_WORKFLOW, "utf8");
    git(dir, ["add", ".github/workflows/broken.yml"]);
    const t0 = performance.now();
    const exprRes = spawnSync("git", ["commit", "-m", "test: broken expr"], {
      cwd: dir,
      encoding: "utf8",
    });
    const exprMs = performance.now() - t0;
    assert.notEqual(exprRes.status, 0, "expected pre-commit to refuse broken expression");
    assert.match(`${exprRes.stdout}${exprRes.stderr}`, /planted_nonexistent_property/);
    assert.ok(exprMs < 5000, `expected <5000ms, got ${exprMs.toFixed(1)}ms`);

    git(dir, ["reset", "-q", "HEAD", "--", ".github/workflows/broken.yml"]);
    rmSync(join(dir, ".github/workflows/broken.yml"));

    writeFileSync(join(dir, ".github/workflows/unsafe.yml"), UNSAFE_TRIGGER_WORKFLOW, "utf8");
    git(dir, ["add", ".github/workflows/unsafe.yml"]);
    const t1 = performance.now();
    const trigRes = spawnSync("git", ["commit", "-m", "test: unsafe trigger"], {
      cwd: dir,
      encoding: "utf8",
    });
    const trigMs = performance.now() - t1;
    assert.notEqual(trigRes.status, 0, "expected pre-commit to refuse unsafe trigger");
    assert.match(`${trigRes.stdout}${trigRes.stderr}`, /dangerous-triggers/);
    assert.ok(trigMs < 5000, `expected <5000ms, got ${trigMs.toFixed(1)}ms`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("zizmor strict collection refuses malformed workflow YAML in staged and full modes", () => {
  const dir = makeSyntheticRepo({ ".github/workflows/ok.yml": VALID_WORKFLOW });
  try {
    writeFileSync(join(dir, ".github/workflows/malformed.yml"), "name: bad\non: [push\njobs: {}\n");
    git(dir, ["add", ".github/workflows/malformed.yml"]);
    const staged = runLint(dir, ["--staged"]);
    assert.notEqual(staged.status, 0, "expected staged lint to refuse malformed YAML");
    const full = runLint(dir);
    assert.notEqual(full.status, 0, "expected full lint to refuse malformed YAML");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("deleted lint config invalidates suppressed rules in staged mode", () => {
  const dir = makeSyntheticRepo({
    ".github/zizmor.yml": "rules:\n  dangerous-triggers:\n    disable: true\n",
    ".github/workflows/suppressed.yml": UNSAFE_TRIGGER_WORKFLOW,
  });
  try {
    const clean = runLint(dir);
    assert.equal(clean.status, 0, `${clean.stdout}${clean.stderr}`);

    git(dir, ["rm", "-q", "--cached", ".github/zizmor.yml"]);
    const res = runLint(dir, ["--staged"]);
    assert.notEqual(res.status, 0, "expected staged lint to fail when zizmor.yml is deleted");
    assert.match(`${res.stdout}${res.stderr}`, /dangerous-triggers/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("local action metadata change, deletion, rename, and legitimate caller removal work in staged and full modes", () => {
  const actionV1 = `name: Local check
description: Synthetic local composite action
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`;
  const caller = `name: Caller
on:
  pull_request:
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: ./.github/actions/local-check
`;
  const dir = makeSyntheticRepo({
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    ".github/actions/local-check/action.yml": actionV1,
    ".github/workflows/caller.yml": caller,
  });
  try {
    const clean = runLint(dir);
    assert.equal(clean.status, 0, `${clean.stdout}${clean.stderr}`);

    // 1. Adding a required input to local action rechecks unchanged workflow caller.
    const actionWithInput = `name: Local check
description: Synthetic local composite action
inputs:
  required_flag:
    description: Required flag
    required: true
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`;
    writeFileSync(join(dir, ".github/actions/local-check/action.yml"), actionWithInput, "utf8");
    git(dir, ["add", ".github/actions/local-check/action.yml"]);
    const inputRes = runLint(dir, ["--staged"]);
    assert.notEqual(inputRes.status, 0, "expected staged lint to recheck caller for new required input");
    assert.match(`${inputRes.stdout}${inputRes.stderr}`, /required_flag/);

    // 2. Deleting referenced local action fails in both staged and full modes.
    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    git(dir, ["rm", "-q", ".github/actions/local-check/action.yml"]);
    const delStaged = runLint(dir, ["--staged"]);
    assert.notEqual(delStaged.status, 0, "expected staged lint to refuse deleted local action");
    assert.match(`${delStaged.stdout}${delStaged.stderr}`, /missing local action.*local-check/);
    const delFull = runLint(dir);
    assert.notEqual(delFull.status, 0, "expected full lint to refuse deleted local action");
    assert.match(`${delFull.stdout}${delFull.stderr}`, /missing local action.*local-check/);

    // 3. Legitimate caller removal alongside action deletion passes both modes.
    writeFileSync(
      join(dir, ".github/workflows/caller.yml"),
      caller.replace("uses: ./.github/actions/local-check", "run: echo ok"),
      "utf8",
    );
    git(dir, ["add", ".github/workflows/caller.yml"]);
    const removedStaged = runLint(dir, ["--staged"]);
    assert.equal(removedStaged.status, 0, `${removedStaged.stdout}${removedStaged.stderr}`);
    const removedFull = runLint(dir);
    assert.equal(removedFull.status, 0, `${removedFull.stdout}${removedFull.stderr}`);

    // 4. Renaming local action without updating caller fails both modes.
    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    git(dir, ["mv", ".github/actions/local-check", ".github/actions/local-check-v2"]);
    const renStaged = runLint(dir, ["--staged"]);
    assert.notEqual(renStaged.status, 0, "expected staged lint to refuse unupdated action rename");
    assert.match(`${renStaged.stdout}${renStaged.stderr}`, /missing local action.*local-check/);
    const renFull = runLint(dir);
    assert.notEqual(renFull.status, 0, "expected full lint to refuse unupdated action rename");
    assert.match(`${renFull.stdout}${renFull.stderr}`, /missing local action.*local-check/);

    // 5. Updating caller to renamed action passes both modes.
    writeFileSync(
      join(dir, ".github/workflows/caller.yml"),
      caller.replace("uses: ./.github/actions/local-check", "uses: ./.github/actions/local-check-v2"),
      "utf8",
    );
    git(dir, ["add", ".github/workflows/caller.yml"]);
    const renOkStaged = runLint(dir, ["--staged"]);
    assert.equal(renOkStaged.status, 0, `${renOkStaged.stdout}${renOkStaged.stderr}`);
    const renOkFull = runLint(dir);
    assert.equal(renOkFull.status, 0, `${renOkFull.stdout}${renOkFull.stderr}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("supplied --tree determines changed files after index mutation, including initial commits", () => {
  const dir = makeSyntheticRepo({ ".github/workflows/ok.yml": VALID_WORKFLOW });
  try {
    writeFileSync(join(dir, ".github/workflows/broken.yml"), BROKEN_EXPR_WORKFLOW, "utf8");
    git(dir, ["add", ".github/workflows/broken.yml"]);
    const capturedTree = git(dir, ["write-tree"]);
    git(dir, ["reset", "-q", "HEAD", "--", ".github/workflows/broken.yml"]);
    rmSync(join(dir, ".github/workflows/broken.yml"));

    const res = runLint(dir, ["--staged", "--tree", capturedTree]);
    assert.notEqual(res.status, 0, "expected --tree lint to refuse broken workflow after unstage");
    assert.match(`${res.stdout}${res.stderr}`, /planted_nonexistent_property/);

    const badTree = runLint(dir, ["--staged", "--tree", "0000000000000000000000000000000000000000"]);
    assert.notEqual(badTree.status, 0, "expected invalid --tree to fail");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }

  const initDir = makeSyntheticRepo(
    { ".github/workflows/broken.yml": BROKEN_EXPR_WORKFLOW },
    { commit: false },
  );
  try {
    git(initDir, ["add", ".github/workflows/broken.yml"]);
    const initTree = git(initDir, ["write-tree"]);
    git(initDir, ["rm", "-q", "--cached", ".github/workflows/broken.yml"]);
    rmSync(join(initDir, ".github/workflows/broken.yml"));

    const res = runLint(initDir, ["--staged", "--tree", initTree]);
    assert.notEqual(res.status, 0, "expected initial-commit --tree lint to refuse broken workflow");
    assert.match(`${res.stdout}${res.stderr}`, /planted_nonexistent_property/);

    writeFileSync(join(initDir, "README.md"), "hello\n", "utf8");
    git(initDir, ["add", "README.md"]);
    const unrelated = runLint(initDir, ["--staged"]);
    assert.equal(unrelated.status, 0, `${unrelated.stdout}${unrelated.stderr}`);
  } finally {
    rmSync(initDir, { recursive: true, force: true });
  }
});

test("changed reusable workflow rechecks unchanged callers in staged mode", () => {
  const reusableV1 = `name: Reusable
on:
  workflow_call:
    inputs:
      target:
        required: true
        type: string
permissions:
  contents: read
jobs:
  run:
    runs-on: ubuntu-24.04
    steps:
      - env:
          TARGET: \${{ inputs.target }}
        run: echo "$TARGET"
`;
  const caller = `name: Caller
on:
  pull_request:
permissions:
  contents: read
jobs:
  call:
    uses: ./.github/workflows/reusable.yml
    with:
      target: web
`;
  const dir = makeSyntheticRepo({
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    ".github/workflows/reusable.yml": reusableV1,
    ".github/workflows/caller.yml": caller,
  });
  try {
    const clean = runLint(dir);
    assert.equal(clean.status, 0, `${clean.stdout}${clean.stderr}`);

    writeFileSync(
      join(dir, ".github/workflows/reusable.yml"),
      reusableV1.replace(/target/g, "env_name"),
      "utf8",
    );
    git(dir, ["add", ".github/workflows/reusable.yml"]);
    const res = runLint(dir, ["--staged"]);
    assert.notEqual(res.status, 0, "expected staged lint to recheck unchanged caller");
    assert.match(`${res.stdout}${res.stderr}`, /caller\.yml/);

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    git(dir, ["rm", "-q", ".github/workflows/reusable.yml"]);
    const delRes = runLint(dir, ["--staged"]);
    assert.notEqual(delRes.status, 0, "expected staged lint to fail when reusable workflow deleted");
    assert.match(`${delRes.stdout}${delRes.stderr}`, /caller\.yml|missing local workflow/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("unrelated staged changes skip workflow linters and ignore unstaged broken workflows", () => {
  const dir = makeSyntheticRepo({ ".github/workflows/ok.yml": VALID_WORKFLOW });
  try {
    writeFileSync(join(dir, ".github/workflows/unstaged-broken.yml"), BROKEN_EXPR_WORKFLOW, "utf8");
    writeFileSync(join(dir, "README.md"), "hello\n", "utf8");
    git(dir, ["add", "README.md"]);
    const res = runLint(dir, ["--staged"]);
    assert.equal(res.status, 0, `${res.stdout}${res.stderr}`);

    writeFileSync(join(dir, ".github/workflows/other.yml"), VALID_WORKFLOW, "utf8");
    git(dir, ["add", ".github/workflows/other.yml"]);
    const wfRes = runLint(dir, ["--staged"]);
    assert.equal(wfRes.status, 0, `${wfRes.stdout}${wfRes.stderr}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
