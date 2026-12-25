const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join, resolve } = require("node:path");
const { test } = require("node:test");

const ROOT = resolve(__dirname, "..");
const SCRIPT = join(ROOT, "scripts", "lint-workflows.sh");
const HOOK = join(ROOT, ".githooks", "pre-commit");

function runLint(cwd, args = [], env = process.env) {
  return spawnSync("bash", ["scripts/lint-workflows.sh", ...args], {
    cwd,
    encoding: "utf8",
    env,
  });
}

function git(cwd, args) {
  return execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
}

function initGitRepo(dir) {
  git(dir, ["init", "-q", "-b", "main"]);
  git(dir, ["config", "user.email", "test@example.com"]);
  git(dir, ["config", "user.name", "Test"]);
  git(dir, ["config", "commit.gpgsign", "false"]);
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

test("quoted uses keys catch missing local actions in block and flow mappings without false positives", () => {
  const validAction = `name: Valid action
description: Valid synthetic local action
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`;
  const missingWorkflow = `name: Missing quoted uses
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
      - "uses": ./.github/actions/missing-block-dq
      - 'uses': ./.github/actions/missing-block-sq
      - { name: "step #1", "uses": "./.github/actions/missing-flow-dq" }
      - { 'uses': './.github/actions/missing-flow-sq', name: "uses: ./.github/actions/decoy" }
`;
  const validWorkflow = `name: Valid quoted uses and block scalar non-matches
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
      - "uses": ./.github/actions/valid-act
      - 'uses': './.github/actions/valid-act'
      - { name: "step #1", "uses": "./.github/actions/valid-act" }
      - { 'uses': './.github/actions/valid-act', name: "uses: ./.github/actions/not-a-key" }
      - run: "echo '{ uses: ./.github/actions/fake-inline-run }'"
      - run: |
          "uses": ./.github/actions/fake-block-dq
          'uses': ./.github/actions/fake-block-sq
          - { "uses": "./.github/actions/fake-block-flow" }
      - "run": |-
          "uses": ./.github/actions/fake-quoted-block
      # "uses": ./.github/actions/fake-comment
`;
  const dir = makeSyntheticRepo({
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    ".github/actions/valid-act/action.yml": validAction,
    ".github/workflows/valid.yml": validWorkflow,
  });
  try {
    const validFull = runLint(dir);
    assert.equal(validFull.status, 0, `${validFull.stdout}${validFull.stderr}`);

    writeFileSync(join(dir, ".github/workflows/valid.yml"), `${validWorkflow}\n`, "utf8");
    git(dir, ["add", ".github/workflows/valid.yml"]);
    const validStaged = runLint(dir, ["--staged"]);
    assert.equal(validStaged.status, 0, `${validStaged.stdout}${validStaged.stderr}`);

    writeFileSync(join(dir, ".github/workflows/missing.yml"), missingWorkflow, "utf8");
    git(dir, ["add", ".github/workflows/missing.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      const out = `${res.stdout}${res.stderr}`;
      assert.notEqual(res.status, 0, `expected failure for args=${JSON.stringify(args)}`);
      assert.match(out, /missing-block-dq/);
      assert.match(out, /missing-block-sq/);
      assert.match(out, /missing-flow-dq/);
      assert.match(out, /missing-flow-sq/);
      assert.doesNotMatch(out, /decoy/);
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("large reusable workflow (>=90KB) with early workflow_call rechecks unchanged callers under pipefail", () => {
  const padding = Array.from(
    { length: 1100 },
    (_, i) => `      - run: echo line-${String(i).padStart(5, "0")} ${"x".repeat(70)}\n`,
  ).join("");
  const reusableV1 = `name: Large Reusable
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
${padding}`;
  assert.ok(Buffer.byteLength(reusableV1, "utf8") >= 90 * 1024);

  const caller = `name: Caller
on:
  pull_request:
permissions:
  contents: read
jobs:
  call:
    uses: ./.github/workflows/big-reusable.yml
    with:
      target: web
`;
  const dir = makeSyntheticRepo({
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    ".github/workflows/big-reusable.yml": reusableV1,
    ".github/workflows/caller.yml": caller,
  });
  try {
    const clean = runLint(dir);
    assert.equal(clean.status, 0, `${clean.stdout}${clean.stderr}`);

    writeFileSync(
      join(dir, ".github/workflows/big-reusable.yml"),
      reusableV1.replace(/target/g, "env_name"),
      "utf8",
    );
    git(dir, ["add", ".github/workflows/big-reusable.yml"]);
    const res = runLint(dir, ["--staged"]);
    assert.notEqual(res.status, 0, "expected staged lint to recheck unchanged caller");
    assert.match(`${res.stdout}${res.stderr}`, /caller\.yml/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("deleting, renaming, or editing an in-repo action outside .github validates callers in staged and full modes", () => {
  const extAction = `name: External local action
description: In-repo action outside .github
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`;
  const extCaller = `name: External action caller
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
      - uses: ./tools/ext-act
`;
  const dir = makeSyntheticRepo({
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    "tools/ext-act/action.yml": extAction,
    ".github/workflows/ext-caller.yml": extCaller,
  });
  try {
    const clean = runLint(dir);
    assert.equal(clean.status, 0, `${clean.stdout}${clean.stderr}`);

    git(dir, ["rm", "-q", "tools/ext-act/action.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.notEqual(res.status, 0, `expected delete failure for args=${JSON.stringify(args)}`);
      assert.match(`${res.stdout}${res.stderr}`, /missing local action.*tools\/ext-act/);
    }

    writeFileSync(
      join(dir, ".github/workflows/ext-caller.yml"),
      extCaller.replace("uses: ./tools/ext-act", "run: echo ok"),
      "utf8",
    );
    git(dir, ["add", ".github/workflows/ext-caller.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.equal(res.status, 0, `${res.stdout}${res.stderr}`);
    }

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    git(dir, ["mv", "tools/ext-act", "tools/ext-act-v2"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.notEqual(res.status, 0, `expected rename failure for args=${JSON.stringify(args)}`);
      assert.match(`${res.stdout}${res.stderr}`, /missing local action.*tools\/ext-act/);
    }

    writeFileSync(
      join(dir, ".github/workflows/ext-caller.yml"),
      extCaller.replace("uses: ./tools/ext-act", "uses: ./tools/ext-act-v2"),
      "utf8",
    );
    git(dir, ["add", ".github/workflows/ext-caller.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.equal(res.status, 0, `${res.stdout}${res.stderr}`);
    }

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    writeFileSync(
      join(dir, "tools/ext-act/action.yml"),
      `name: External local action
description: In-repo action outside .github
inputs:
  req_outside:
    description: Required input
    required: true
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`,
      "utf8",
    );
    git(dir, ["add", "tools/ext-act/action.yml"]);
    const inputRes = runLint(dir, ["--staged"]);
    assert.notEqual(inputRes.status, 0, "expected staged lint to fail on missing required input");
    assert.match(`${inputRes.stdout}${inputRes.stderr}`, /req_outside/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("workflow-only staged edit checks unchanged external action metadata, and full and zm_all zizmor audit external actions", () => {
  const reqAction = `name: External required input action
description: In-repo action outside .github
inputs:
  req_outside:
    description: Required input
    required: true
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`;
  const callerOk = `name: External caller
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
      - uses: ./tools/ext-act
        with:
          req_outside: ok
`;
  const dir = makeSyntheticRepo({
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    "tools/ext-act/action.yml": reqAction,
    ".github/workflows/caller.yml": callerOk,
  });
  try {
    const clean = runLint(dir);
    assert.equal(clean.status, 0, `${clean.stdout}${clean.stderr}`);

    const callerMissingInput = callerOk.replace("        with:\n          req_outside: ok\n", "");
    writeFileSync(join(dir, ".github/workflows/caller.yml"), callerMissingInput, "utf8");
    git(dir, ["add", ".github/workflows/caller.yml"]);
    const wfOnly = runLint(dir, ["--staged"]);
    assert.notEqual(wfOnly.status, 0, "expected workflow-only staged edit to fail on missing req_outside");
    assert.match(`${wfOnly.stdout}${wfOnly.stderr}`, /req_outside/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }

  const vulnAction = `name: Vulnerable external action
description: External composite action with template injection
runs:
  using: composite
  steps:
    - run: echo "\${{ github.event.pull_request.title }}"
      shell: bash
`;
  const zmDir = makeSyntheticRepo({
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    ".github/workflows/ok.yml": VALID_WORKFLOW,
    "tools/ext-act/action.yml": vulnAction,
  });
  try {
    const fullRes = runLint(zmDir);
    assert.notEqual(fullRes.status, 0, "expected full mode zizmor to audit external action");
    assert.match(`${fullRes.stdout}${fullRes.stderr}`, /template-injection/);

    writeFileSync(
      join(zmDir, ".github/zizmor.yml"),
      "# trigger zm_all\nrules:\n  self-repository:\n    disable: true\n",
      "utf8",
    );
    writeFileSync(
      join(zmDir, "tools/ext-act/action.yml"),
      vulnAction.replace("External composite", "Edited external composite"),
      "utf8",
    );
    git(zmDir, ["add", ".github/zizmor.yml", "tools/ext-act/action.yml"]);
    const zmAllRes = runLint(zmDir, ["--staged"]);
    assert.notEqual(zmAllRes.status, 0, "expected zm_all staged mode to audit external action");
    assert.match(`${zmAllRes.stdout}${zmAllRes.stderr}`, /template-injection/);
  } finally {
    rmSync(zmDir, { recursive: true, force: true });
  }
});

test("handles YAML context, apostrophes, multiline flow maps, relocated checkouts, non-action files, export-ignore, and git errors", () => {
  const validAction = `name: Valid action
description: Action with uses input
inputs:
  uses:
    description: Non-action input named uses
    default: ./not-an-action
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`;
  const complexValid = `name: Complex valid workflow
on:
  pull_request:
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-24.04
    env:
      uses: ./cache
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: ./.github/actions/valid
        with:
          uses: ./tools/input-dir
      - {
          uses: ./.github/actions/valid,
          name: multiline-unquoted
        }
      - {
          "uses": "./.github/actions/valid",
          name: multiline-quoted
        }
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
          path: src
      - uses: ./src/.github/actions/valid
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          repository: owner/other
          persist-credentials: false
          path: ext
      - uses: ./ext/.github/actions/foreign-tool
`;
  const dir = makeSyntheticRepo({
    ".gitattributes": ".github/workflows/complex.yml export-ignore\n",
    ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
    ".github/actions/valid/action.yml": validAction,
    ".github/workflows/complex.yml": complexValid,
    "fixtures/action.yml": "kind: webhook\ntarget: local\n",
  });
  try {
    const fullOk = runLint(dir);
    assert.equal(fullOk.status, 0, `${fullOk.stdout}${fullOk.stderr}`);

    writeFileSync(join(dir, ".github/workflows/complex.yml"), `${complexValid}\n`, "utf8");
    writeFileSync(join(dir, "fixtures/action.yml"), "kind: webhook\ntarget: staging\n", "utf8");
    git(dir, ["add", ".github/workflows/complex.yml", "fixtures/action.yml"]);
    const stagedOk = runLint(dir, ["--staged"]);
    assert.equal(stagedOk.status, 0, `${stagedOk.stdout}${stagedOk.stderr}`);

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    git(dir, ["rm", "-q", ".github/actions/valid/action.yml"]);
    const delRelocated = runLint(dir, ["--staged"]);
    assert.notEqual(delRelocated.status, 0, "expected deleted relocated same-repo action to fail");
    assert.match(
      `${delRelocated.stdout}${delRelocated.stderr}`,
      /missing local action "\.\/src\/\.github\/actions\/valid"/,
    );

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    const rootRefWf = `name: Root ref checkout
on:
  pull_request:
permissions:
  contents: read
jobs:
  legacy:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
          ref: v1
      - uses: ./legacy-action
`;
    writeFileSync(join(dir, ".github/workflows/root-ref.yml"), rootRefWf, "utf8");
    git(dir, ["add", ".github/workflows/root-ref.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.equal(res.status, 0, `expected root ref checkout to pass for ${JSON.stringify(args)}:\n${res.stdout}${res.stderr}`);
    }

    const resetRootWf = `name: Self checkout clears foreign root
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
          repository: owner/other
          persist-credentials: false
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1
        with:
          persist-credentials: false
      - uses: ./missing-after-self
`;
    writeFileSync(join(dir, ".github/workflows/reset-root.yml"), resetRootWf, "utf8");
    git(dir, ["add", ".github/workflows/reset-root.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.notEqual(res.status, 0, `expected missing action after self checkout to fail for ${JSON.stringify(args)}`);
      assert.match(`${res.stdout}${res.stderr}`, /missing local action "\.\/missing-after-self"/);
    }

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    rmSync(join(dir, ".github/workflows/root-ref.yml"), { force: true });
    rmSync(join(dir, ".github/workflows/reset-root.yml"), { force: true });
    const badGhToolAction = `name: Tool action inside .github
description: Composite action outside .github/actions
runs:
  using: composite
  steps:
    - uses: ./missing-gh-tool-helper
`;
    mkdirSync(join(dir, ".github/tools"), { recursive: true });
    writeFileSync(join(dir, ".github/tools/action.yml"), badGhToolAction, "utf8");
    git(dir, ["add", ".github/tools/action.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.notEqual(res.status, 0, `expected .github/tools/action.yml missing helper to fail for ${JSON.stringify(args)}`);
      assert.match(`${res.stdout}${res.stderr}`, /missing local action "\.\/missing-gh-tool-helper"/);
    }

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    rmSync(join(dir, ".github/tools"), { recursive: true, force: true });
    const identWf = `name: $Id$
on:
  pull_request:
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - run: echo ok
`;
    writeFileSync(join(dir, ".github/workflows/ident.yml"), identWf, "utf8");
    git(dir, ["add", ".github/workflows/ident.yml"]);
    writeFileSync(
      join(dir, ".gitattributes"),
      ".github/workflows/complex.yml export-ignore\n.github/workflows/ident.yml ident\n",
      "utf8",
    );
    const identRes = runLint(dir, ["--staged"]);
    assert.equal(identRes.status, 0, `expected raw staged blob materialization to ignore unstaged ident attribute:\n${identRes.stdout}${identRes.stderr}`);

    git(dir, ["reset", "-q", "--hard", "HEAD"]);
    rmSync(join(dir, ".github/workflows/ident.yml"), { force: true });
    const dontWf = `name: Apostrophe flow step
on:
  pull_request:
permissions:
  contents: read
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - { name: Don't, uses: ./x }
`;
    writeFileSync(join(dir, ".github/workflows/dont.yml"), dontWf, "utf8");
    git(dir, ["add", ".github/workflows/dont.yml"]);
    for (const args of [["--staged"], []]) {
      const res = runLint(dir, args);
      assert.notEqual(res.status, 0, `expected apostrophe flow step to fail for ${JSON.stringify(args)}`);
      assert.match(`${res.stdout}${res.stderr}`, /missing local action "\.\/x"/);
    }

    const capturedTree = git(dir, ["write-tree"]);
    const ghTree = git(dir, ["rev-parse", `${capturedTree}:.github`]);
    const objPath = join(dir, ".git", "objects", ghTree.slice(0, 2), ghTree.slice(2));
    rmSync(objPath, { force: true });
    const corruptRes = runLint(dir, ["--staged", "--tree", capturedTree]);
    assert.notEqual(corruptRes.status, 0, "expected corrupted tree diff-tree failure to fail closed");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

const PR_HEAD_SHA = "${{ github.event.pull_request.head.sha }}";
const PR_HEAD_REPO = "${{ github.event.pull_request.head.repo.full_name }}";

const SOURCE_CHECKOUTS = {
  "run-sha": { ref: "${{ github.sha }}" },
  "run-repo": { repository: "${{ github.repository }}" },
  "head-sha": { ref: PR_HEAD_SHA },
  "head-sha-compact": { ref: "${{github.event.pull_request.head.sha}}" },
  "head-branch": { ref: "${{ github.event.pull_request.head.ref }}" },
  "head-ref": { ref: "${{ github.head_ref }}" },
  "head-sha-fallback": { ref: "${{ github.event.pull_request.head.sha || github.sha }}" },
  "head-ref-fallback": { ref: "${{ github.head_ref || github.ref_name }}" },
  "pull-head": { ref: "refs/pull/${{ github.event.pull_request.number }}/head" },
  "pull-merge": { ref: "refs/pull/${{ github.event.number }}/merge" },
  "named-repo": { repository: "${{ github.repository }}", ref: PR_HEAD_SHA },
  "fork-head": { repository: PR_HEAD_REPO, ref: PR_HEAD_SHA },
  "fork-head-fallback": {
    repository: "${{ github.event.pull_request.head.repo.full_name || github.repository }}",
    ref: "${{ github.event.pull_request.head.sha || github.sha }}",
  },
  relocated: { ref: PR_HEAD_SHA, path: "pr" },
};

const UNRELATED_CHECKOUTS = {
  "other-repo": { repository: "owner/other" },
  "other-repo-head-ref": { repository: "owner/other", ref: "${{ github.head_ref }}" },
  "other-repo-relocated": { repository: "owner/other", path: "ext" },
  "fork-default-branch": { repository: PR_HEAD_REPO },
  "base-sha": { ref: "${{ github.event.pull_request.base.sha }}" },
  "head-or-tag": { ref: "${{ github.head_ref || 'v1' }}" },
  tag: { ref: "v1" },
  "literal-sha": { ref: "github.sha" },
  "literal-head-ref": { ref: "github.head_ref" },
  "literal-repo": { repository: "github.repository" },
};

function checkoutWorkflow(inputs, action) {
  const withLines = Object.entries(inputs).map(([key, value]) => `          ${key}: ${value}\n`).join("");
  return `name: Checkout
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
${withLines}      - uses: ./${inputs.path ? `${inputs.path}/` : ""}${action}
`;
}

for (const [runtime, hidden] of [["python3", "ruby"], ["ruby", "python3"]]) {
  test(`${runtime} checks local actions after a checkout of the pull request head, not of unrelated code`, () => {
    const dir = makeSyntheticRepo({
      ".github/zizmor.yml": ZIZMOR_DISABLE_SELF_REPO,
      ".github/actions/present/action.yml": `name: Present
description: Present action
runs:
  using: composite
  steps:
    - run: echo ok
      shell: bash
`,
    });
    const shims = mkdtempSync(join(tmpdir(), "gannet-wf-shims-"));
    writeFileSync(join(shims, hidden), "#!/bin/sh\nexit 1\n", { mode: 0o755 });
    const env = { ...process.env, PATH: `${shims}:${process.env.PATH}` };
    const stage = (checkouts, action) => {
      for (const [name, inputs] of Object.entries(checkouts)) {
        const file = join(dir, ".github/workflows", `${name}.yml`);
        mkdirSync(resolve(file, ".."), { recursive: true });
        writeFileSync(file, checkoutWorkflow(inputs, action), "utf8");
      }
      git(dir, ["add", "."]);
    };
    const refusals = (args) => {
      const res = runLint(dir, args, env);
      const names = [...res.stderr.matchAll(/^\.github\/workflows\/(.+)\.yml: missing local action /gm)].map((m) => m[1]);
      return { status: res.status, names: names.sort() };
    };
    const scan = () => ({ staged: refusals(["--staged"]), full: refusals([]) });
    try {
      stage(SOURCE_CHECKOUTS, ".github/actions/present");
      stage(UNRELATED_CHECKOUTS, ".github/actions/missing");
      const accepted = { status: 0, names: [] };
      assert.deepEqual(scan(), { staged: accepted, full: accepted });

      stage(SOURCE_CHECKOUTS, ".github/actions/missing");
      const refused = { status: 1, names: Object.keys(SOURCE_CHECKOUTS).sort() };
      assert.deepEqual(scan(), { staged: refused, full: refused });
    } finally {
      rmSync(dir, { recursive: true, force: true });
      rmSync(shims, { recursive: true, force: true });
    }
  });
}
