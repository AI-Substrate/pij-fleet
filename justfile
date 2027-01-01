# pij — agent-facing harness recipes.
#
# `just` is the canonical interface for agents. `npm run …` exists for
# direct script invocation and IDE integration, but the composite gates
# (self-check, vet, snapshots) live here so there is exactly one place
# to encode them. If you find yourself running multi-step npm chains by
# hand, the chain belongs in this file.
#
# See AGENTS.md § Self-improvement loop — encode, don't document.

# Forward variadic recipe args verbatim via "$@" (preserves quoting,
# spaces, and shell metacharacters like () so `just pij send <id> "a (b)"`
# works). Without this, {{ARGS}} re-splits and the shell chokes on ().
set positional-arguments

# Default recipe: list available recipes.
default:
    @just --list

# --- bootstrap ---
#
# `just install` is THE single command to set up pij on a fresh macOS/Linux
# machine after `git clone`. Idempotent — safe to re-run any time.
#
# What it does:
#   1. Install repo dependencies (`npm ci`, locked)
#   2. Build pij-rs (the daemon + CLI), install a copy outside target/ and link
#      it onto PATH in npm's bin
#   3. Install OMP if absent, link the pij extension + curated MCP/models into
#      ~/.omp/agent, and link the native Copilot extension when Copilot is present
#   4. Link the pij skill machine-wide and the `pij` CLI shim (`npm link`)
#   5. Run `just doctor`
#
# Then start the daemon: `just bounce-rs` or `just rs-autostart` (launchd/systemd).

install:
    @just _npm-bin-path
    @echo "=== 1/5 npm dependencies ==="
    just _root-lock-npm-ci
    @echo
    @echo "=== 2/5 build + link pij-rs ==="
    just rs-install
    @echo
    @echo "=== 3/5 install omp + link managed surfaces ==="
    PATH="$(npm prefix -g)/bin:$PATH" just omp-install
    @echo
    @echo "=== 4/5 link the pij skill and CLI ==="
    just pij-skill-link-global
    just nci-skill-link-global
    npm link
    @if [ "$(uname -s)" = Linux ]; then echo "Skipping cache proxy LaunchAgent on Linux (optional: pij-rs cache-proxy)"; else just cache-proxy-autostart; fi
    @echo
    @echo "=== 5/5 doctor ==="
    PATH="$(npm prefix -g)/bin:$PATH" just doctor
    PATH="$(npm prefix -g)/bin:$PATH" just _copilot-native-install-check
    @echo
    @echo "✓ install complete. Start the daemon with: just bounce-rs"

_npm-bin-path:
    @bin="$(npm prefix -g)/bin"; case ":$PATH:" in *":$bin:"*) ;; *) \
      echo "npm global bin missing from PATH: $bin. Add this to your shell profile and run it now:"; \
      echo 'export PATH="$(npm prefix -g)/bin:$PATH"' ;; esac

# Build pij-rs in release mode from the canonical checkout, install a copy at
# ~/.local/share/pij/bin/pij-rs and link it as `pij-rs` in npm's global bin (the
# same directory as the `pij` shim). PATH never points into target/, so deleting
# or cleaning target/ can't take the CLI down (F187).
rs-install:
    #!/bin/sh
    set -eu
    npm run link -- --check-only
    # F226: built through shared-build (lock, this tree's own sources, clean
    # build inputs), stamped, and copied out under the lock; that private copy is
    # refused unless it carries this checkout's commit, and it is what is
    # installed. A failed build stops here: nothing is installed.
    built="$(bash harness/scripts/release-build.sh)"
    trap 'rm -rf "${built%/*}"' EXIT
    bin="$(npm prefix -g)/bin"
    copy="$(sh harness/scripts/install-pij-rs.sh "$built" "$bin")"
    echo "✓ $bin/pij-rs → $copy ($("$copy" --version))"

# Read-only audit of the installed surfaces: CLI shim, pij-rs, OMP policy,
# skill link, pij-managed Claude hooks, pij's Codex status line and hook, the
# Copilot extension, daemon health
# and the Copilot cache proxy. Each one missing or stale prints its fix.
doctor:
    @just _npm-bin-path
    @global_npm_root="$(npm root -g)"; \
      pij_bin="$(command -v pij)"; \
      just _pij-bin-shape-check "$global_npm_root" "$pij_bin"
    @echo "pij-rs bin: $(realpath "$(command -v pij-rs)" 2>/dev/null || echo '(not on PATH — run: just rs-install)')"
    @just _pij-bins-path-check || echo 'pij bins:   (not safe from a deleted target/: the fix is printed above)'
    @echo "skill:      $(readlink ~/.agents/skills/pij 2>/dev/null || echo '(unlinked — run: just pij-skill-link-global)')"
    just omp-doctor
    @pij-rs doctor claude-hooks 2>/dev/null || echo 'claude hooks: (unknown: pij-rs is missing or predates this check — run: just rs-install)'
    @pij-rs doctor codex 2>/dev/null || echo 'codex:      (unknown: pij-rs is missing or predates this check — run: just rs-install)'
    @just _copilot-native-install-check || echo 'copilot:    (not ready — the fix is printed above)'
    @just copilot-sdk-contract || echo 'copilot sdk: (the installed Copilot SDK would not register pij: see above, and D-F208-1 in docs/how/copilot-native-extension.md)'
    @printf 'daemon:     '; pij-rs ping 2>/dev/null || echo '(not running — run: just bounce-rs)'
    @printf 'ddocs:      '; pij-rs --json ping 2>/dev/null | node -e 'let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => { let d; try { d = JSON.parse(s).data; } catch { return console.log("(unknown: daemon not running)"); } console.log(d.ddocs === undefined ? "(unknown: this daemon predates the ddocs field)" : (d.ddocs ?? "(missing: install ddocs or set PIJ_DDOCS, then run: just bounce-rs)")); })'
    @printf 'gh:         '; pij-rs --json ping 2>/dev/null | node -e 'let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => { let d; try { d = JSON.parse(s).data; } catch { return console.log("(unknown: daemon not running)"); } console.log(d.gh === undefined ? "(unknown: this daemon predates the gh field)" : (d.gh ?? "(missing: install gh or set PIJ_GH, then run: just bounce-rs)")); })'
    @if pij-rs cache-proxy --help >/dev/null 2>&1; then pij-rs cache-proxy status || true; else echo 'cache-proxy: (unknown: pij-rs predates the cache proxy — run: just rs-install)'; fi
    @printf 'cache seats: '; pij-rs --json ping 2>/dev/null | node -e 'let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => { let d; try { d = JSON.parse(s).data; } catch { return console.log("(unknown: daemon not running)"); } const c = d.cache_proxy; if (c === undefined) return console.log("(unknown: this daemon predates the cache proxy — run: just bounce-rs)"); if (!c.checked_at) return console.log("(not read yet: the daemon reads the proxy within 30 s of starting)"); const list = (seats) => (seats.length ? seats.join(", ") : "none"); const slow = c.slow === undefined ? "" : `; slow reads: ${c.slow.count}${c.slow.last_at ? `, last ${new Date(c.slow.last_at).toISOString()}${c.slow.in_a_row ? ` (${c.slow.in_a_row} in a row)` : ""}` : ""}`; console.log(`proxied: ${list(c.seats.proxied)}; plain: ${list(c.seats.plain)}${slow}`); })'

# Link this worktree's packages from the canonical checkout without npm resolution.
# --check is read-only; missing JS tooling never prevents Rust-only work.
worktree-deps *ARGS:
    @node harness/scripts/worktree-deps.mjs "$@"

# --- atomic checks (thin wrappers over npm scripts) ---

typecheck:
    npm run typecheck

lint:
    npm run lint

# Auto-fix formatting + import order via Biome.
format:
    npm run format

# Run vitest. Optionally scope to file(s)/pattern: `just test path/to/x.test.ts`.
# Every test and build recipe nices itself to 19 through nice19.sh, which never
# stacks past the caller's niceness (F217, F186, F220).
test *ARGS:
    harness/scripts/nice19.sh npm run test -- "$@"

# Fake-only mass-loss detection, alert and recovery-coordination contracts.
mass-loss-test:
    harness/scripts/nice19.sh python3 -W error::ResourceWarning -m unittest discover -s harness/scripts -p 'mass_loss_*_test.py'

# Test experimental Codex socket delivery against the installed CLI, not a live account.
codex-socket-contract:
    #!/usr/bin/env bash
    set -euo pipefail
    codex --help | grep -E -- '--remote ' >/dev/null
    codex app-server --help | grep -E -- '--listen ' >/dev/null
    dir="$(mktemp -d)"
    trap 'rm -f "$dir/pij-rs"; rmdir "$dir"' EXIT
    PIJ_SHARED_TARGET="$(bash harness/scripts/cargo-target.sh)" bash harness/scripts/shared-build.sh --copy-out debug/pij-rs "$dir/pij-rs" -- build --locked -p pij-cli --bin pij-rs
    harness/scripts/nice19.sh node --import tsx harness/scripts/codex-socket-contract.ts "$dir/pij-rs"

# tmux-driven end-to-end smoke (Driver SDK). Its private daemon runs this
# checkout's pij-rs, built here into the checkout's one target (F217): a test
# never builds, and never into a per-worktree target.
smoke:
    #!/usr/bin/env bash
    set -euo pipefail
    target="$(bash harness/scripts/cargo-target.sh)"
    PIJ_SHARED_TARGET="$target" bash harness/scripts/shared-build.sh -- build --locked -p pij-cli --bin pij-rs
    CARGO_TARGET_DIR="$target" harness/scripts/nice19.sh npm run smoke


# Native Copilot extension contracts are node:test, outside Vitest's TS include.
# node:test sets no per-test timeout of its own; 30 s matches vitest's (F281).
copilot-native-test:
    harness/scripts/nice19.sh node --test --test-timeout=30000 .copilot/extensions/pij/*.test.mjs

# Through shared-build into the checkout's one target (F217).
copilot-native-rust-test:
    PIJ_SHARED_TARGET="$(bash harness/scripts/cargo-target.sh)" bash harness/scripts/shared-build.sh -- test -p pij-core -p pij-store -p pij-harnesses -p pij-daemon -p pij-cli

# Opt-in actual JS + daemon HTTP + SQLite contract, outside Rust-only/default gates.
copilot-native-contract-test:
    node --check "{{justfile_directory()}}/.copilot/extensions/pij/store.mjs"
    VITEST_MAX_WORKERS=4 VITEST_MAX_THREADS=4 PIJ_NATIVE_RUNTIME_MODULE="{{justfile_directory()}}/.copilot/extensions/pij/store.mjs" PIJ_SHARED_TARGET="$(bash harness/scripts/cargo-target.sh)" bash harness/scripts/shared-build.sh -- test --locked -p pij-daemon --test native_runtime_cold_resume -- --ignored --nocapture --test-threads=1

# Actual CLI smoke; local fixture and real-provider evidence remain distinct.
copilot-native-smoke *ARGS:
    node_modules/.bin/tsx harness/scripts/copilot-native-smoke.ts "$@"

# D-F208-1: does the INSTALLED Copilot SDK register pij's tools and hooks? Runs
# the real extension against `copilot`'s own SDK over its JSON-RPC wire. Skips
# when no Copilot CLI is installed (CI). A full pass records a local pass for
# the version in ~/.pij-rs/copilot-sdk-pass/ (F250); it warns on a version that
# neither a local pass nor harness/copilot-sdk-verified.json (the committed
# floor; `--record` moves it) names.
copilot-sdk-contract *ARGS:
    @harness/scripts/nice19.sh node harness/scripts/copilot-sdk-contract.mjs "$@"

# D-F208-2: the one way to take a Copilot CLI update. `copilot update`, then the
# installed-SDK contract on the new version; on a pass (a local pass recorded,
# nothing to commit) it says the fleet may reload seats, otherwise it stops: do
# not reload. With no update it still checks.
update-copilot:
    @harness/scripts/nice19.sh node harness/scripts/update-copilot.mjs


# Large native history, receiver death and manual inbox recovery on isolated services.
copilot-native-memory-smoke *ARGS:
    @just _copilot-native-pinned-smoke harness/scripts/copilot-native-memory-smoke.ts "$@"

# Receiver RPC deadlines, model-picker recovery and SDK disconnect on isolated services.
copilot-native-progress-smoke *ARGS:
    @just _copilot-native-pinned-smoke harness/scripts/copilot-native-progress-smoke.ts "$@"


# Recipe-only runtime prerequisite; no installation, topology workaround or updater.
# COPILOT_BIN selects a launcher; COPILOT_VERSION defaults to the proven runtime.
_copilot-native-pinned-smoke SCRIPT *ARGS:
    #!/usr/bin/env node
    const { execFileSync, spawnSync } = require("node:child_process");
    const { readFileSync } = require("node:fs");
    const { join } = require("node:path");
    const pin = process.env.COPILOT_VERSION || "1.0.84-9";
    const reject = (reason) => {
        console.error(`PIJ_NATIVE_PREREQUISITE_VERSION: ${reason}`);
        process.exit(2);
    };
    let binary = process.env.COPILOT_BIN || "copilot";
    let runtime = join(process.env.HOME, ".copilot/pkg", `${process.platform}-${process.arch}`, pin);
    const args = process.argv.slice(3);
    const forwarded = [];
    for (let i = 0; i < args.length; i++) {
        if (args[i] === "--copilot-bin" || args[i] === "--copilot-runtime-dir") {
            const flag = args[i];
            const value = args[++i];
            if (!value || value.startsWith("--")) reject(`${flag} needs a value`);
            if (flag === "--copilot-bin") binary = value;
            else runtime = value;
        } else forwarded.push(args[i]);
    }
    let actual;
    try {
        const output = execFileSync(binary, ["--prefer-version", pin, "--version"], {
            env: { ...process.env, COPILOT_OFFLINE: "true" },
            encoding: "utf8", timeout: 10_000, stdio: ["ignore", "pipe", "pipe"],
        });
        actual = output.match(/^GitHub Copilot CLI (\S+)\.$/m)?.[1];
    } catch {
        reject(`${binary} could not report version ${pin}; select an installed native launcher with COPILOT_BIN`);
    }
    if (actual !== pin) reject(`${binary} resolved ${actual || "unknown"}, expected COPILOT_VERSION=${pin}; runtime drift is not a product failure`);
    try {
        if (JSON.parse(readFileSync(join(runtime, "package.json"), "utf8")).version !== pin)
            reject(`${runtime} does not contain COPILOT_VERSION=${pin}`);
    } catch {
        reject(`missing installed runtime ${runtime}; no automatic install`);
    }
    console.log(`copilot-native-smoke: ${binary} resolved ${pin}`);
    const result = spawnSync("node_modules/.bin/tsx", [
        process.argv[2], "--copilot-bin", binary, "--copilot-runtime-dir", runtime, ...forwarded,
    ], { stdio: "inherit" });
    if (result.error) reject(`could not launch smoke: ${result.error.message}`);
    process.exit(result.status ?? 1);
# Real-client draft-safety classifier; requires PIJ_STEP_ON_REAL=1 explicitly.
step-on-probe *ARGS:
    node_modules/.bin/tsx harness/scripts/step-on-probe.ts "$@"
# Read-only installation diagnosis. Does not enable extensions or change settings.
copilot-native-doctor:
    copilot --version
    npm run link -- --doctor-copilot

# Bootstrap reports an absent optional CLI; an installed but broken CLI still fails.
_copilot-native-install-check:
    #!/bin/sh
    set -eu
    if command -v copilot >/dev/null 2>&1; then
        just copilot-native-doctor
    else
        echo "Copilot CLI not installed; skipping optional native doctor."
    fi

# Defender's EDR inspects every launch: compare before/after a change.
# Process launches per second, machine-wide and pij's share (plan 180; macOS).
spawn-rate *ARGS:
    @python3 harness/scripts/spawn-rate.py {{ARGS}}

# F214: pij's warm/cold verdict at each delivery vs the seat's next call's cache
# reads, per harness x model x route, old rule and new. Read-only. Make the
# report first: pij-rs fleet-report ~ --since 7d --threads 2 --out <dir>
cache-ttl-audit *ARGS:
    @harness/scripts/nice19.sh python3 harness/scripts/cache-ttl-audit.py {{ARGS}}

# Procedures (PRD 005): run, list, write and check them. `just proc help`. The runner is a skill tool
# (skills/pij/tools/procedures); `pij proc` is the same thing in any repo.
proc *ARGS:
    @harness/scripts/nice19.sh node --experimental-strip-types --disable-warning=ExperimentalWarning skills/pij/tools/procedures/procedures.ts "$@"

# The procedures drift check (harness checks stage "procedures", PRD 005 req-19): layout, recipe names, links,
# declared paths, and numbered commands outside a procedure folder. One git ls-files, one just --summary per justfile.
procedures-check:
    @harness/scripts/nice19.sh node --experimental-strip-types --disable-warning=ExperimentalWarning skills/pij/tools/procedures/procedures.ts check

# Plan 220 (F92). Run by hand before each verdict request and before READY.
# FINAL (exit 0) only when ls-remote and gh agree on the head, base is main,
# CLEAN, every check's latest run passed, not draft, migrations above main's
# highest, and the Delivers line parses; else each failing condition and its
# next step (exit 1). --worktree makes the detached review worktree at that
# head. Read-only towards the PR; gh and git only. `--prune [--dry-run]` (F107)
# removes review-<pr>-<sha7> worktrees whose PR merged, closed or moved on;
# local changes, a live seat's folder or the cwd of any of this user's processes
# (macOS lsof) inside one spares it. --prune is macOS only; elsewhere it refuses.
# Runs on node's own TypeScript stripping, so it needs no node_modules (F109):
# it works from any review worktree.
# Is a PR head final for verdicts? `just pr-freeze <pr> [--worktree]`
pr-freeze *ARGS:
    node --experimental-strip-types --disable-warning=ExperimentalWarning harness/scripts/pr-freeze.ts "$@"

# Reject user-specific absolute home paths in executable/configuration surfaces.
local-path-check:
    node_modules/.bin/tsx harness/scripts/local-path-check.ts

# F219: OMP's worktree command must not clone the checkout (target/ and
# node_modules included) into new worktrees: .omp/config.yml sets
# worktree.clone false, and OMP itself must answer false from the repo root.
omp-config-check:
    node_modules/.bin/tsx harness/scripts/omp-config-check.ts

# Validate every ddoc under docs/project/ and the community skill examples, and
# check each rendered .dd.md is current. ddocs comes from PIJ_DDOCS, else PATH;
# without it this fails UNAVAILABLE (pass --unavailable=warn to only warn).
ddocs-check *ARGS:
    node_modules/.bin/tsx harness/scripts/ddocs-check.ts {{ARGS}}

# PRD 009 req-04 (plan 239): each page the built pij-rs bundles equals its file.
# Reads the checkout's debug pij-rs (or PIJ_RS_BIN) and never builds it, so an
# edited page fails until pij-rs is rebuilt. No daemon contact.
docs-bundle-check:
    node_modules/.bin/tsx harness/scripts/docs-bundle-check.ts

# Workstream coverage (plan 210, req-31): every PRD requirement is delivered by
# a workstream step (or dropped), every blueprint component is built by one,
# and an umbrella step is complete only when its children are. Known gaps live,
# each with an owner, in harness/scripts/coverage-exemptions.json.
coverage-check:
    node_modules/.bin/tsx harness/scripts/coverage-check.ts

# Route inventory (plan 221, F88): every (method, path) pair the daemon really
# serves (probed through the router from Endpoint::ALL) is classified in
# harness/scripts/route-inventory.json, and nothing stale is listed there.
# Through shared-build into the checkout's one target (F217): niceness 19 only,
# one build at a time (F186: no taskpolicy -b). rust-check skips the probe test
# so a full gate runs it once; CI's workspace run includes it.
route-inventory-check:
    PIJ_SHARED_TARGET="$(bash harness/scripts/cargo-target.sh)" bash harness/scripts/shared-build.sh -- test --locked -p pij-daemon --lib route_inventory_tests

# Report-only attribution scan, scoped after merge-base with main.
pij-commit-trailers *ARGS:
    node_modules/.bin/tsx harness/scripts/pij-commit-trailers.ts "$@"

# Assert every `resolved` source in package-lock.json is allowlisted (npmjs
# registry or the sanctioned minih git source). The compensating control for
# npmjs-scoped host replacement — tamper-DETECTION at CI/review time. Any other
# host hard-fails.
lockfile-allowlist:
    node_modules/.bin/tsx harness/scripts/lockfile-allowlist.ts

# Run the pij CLI in-repo (no global link needed): `just pij list --here`.
# Quote message bodies normally: `just pij send pij-X "hello (world)"`.
pij *ARGS:
    node harness/scripts/pij-cli.cjs "$@"

# Print the production npm release-age value from the typed policy module.
_release-age-days:
    @node --input-type=module -e 'import { MIN_RELEASE_AGE_DAYS } from "./harness/scripts/release-age-policy.ts"; process.stdout.write(String(MIN_RELEASE_AGE_DAYS))'

# Run a fresh npm/Pi resolver with the governed registry (PIJ_NPM_REGISTRY or npmjs), online revalidation,
# and seven-day release-age policy.
_npm-resolution *ARGS:
    @node_modules/.bin/tsx harness/scripts/npm-resolution-run.ts "$@"

# Root lock replay must work before node_modules exists. Strip inherited npm
# policy keys case-insensitively, then retain only the governed authority,
# lock-host replacement, and
# online settings while the CLI argument clears age for this frozen operation.
_root-lock-npm-ci:
    @set -eu; \
      eval "$(env | sed -n 's/=.*//p' | awk '{ lower=tolower($0); if (lower=="npm_config_registry" || lower=="npm_config_replace_registry_host" || lower=="npm_config_prefer_online" || lower=="npm_config_min_release_age" || lower=="npm_config_before") print "unset " $0 }')"; \
      npm_config_registry="${PIJ_NPM_REGISTRY:-https://registry.npmjs.org/}" \
      npm_config_replace_registry_host="npmjs" \
      npm_config_prefer_online="true" \
      npm ci --min-release-age=null

# Prove locked install, fresh-resolution refusal, and audit visibility separately.
release-age-probe:
    @node_modules/.bin/tsx harness/scripts/release-age-probe.ts

# List the GitHub Copilot models your account is actually entitled to.
# Auto-selects the correct API host from the token's proxy-ep claim
# (enterprise vs individual), so it works where pi's models.json host 421s.
#   just copilot-models            # all entitled model ids
#   just copilot-models mai        # filter ids containing "mai"
#   just copilot-models --json     # raw JSON
copilot-models *ARGS:
    @python3 harness/scripts/copilot-models.py "$@"

# --- composite gates ---

# Pre-merge / pre-release gate. Agents MUST run this before reporting a
# task complete — never run npm directly to compose these steps.
self-check:
    just local-path-check
    just omp-config-check
    just ddocs-check
    just coverage-check
    just procedures-check
    just pij-skill-check
    just lockfile-allowlist
    just typecheck
    just lint
    just test
    just copilot-native-test
    just copilot-sdk-contract
    just route-inventory-check
    just rust-check
    just docs-bundle-check
    just smoke
    just pij-commit-trailers

# The Rust gate CI runs: lockfile, fmt, clippy (warnings are errors), tests.
# The build steps go through shared-build into the checkout's one target (F217).
rust-check:
    cargo metadata --locked --format-version 1 >/dev/null
    cargo fmt --all --check
    PIJ_SHARED_TARGET="$(bash harness/scripts/cargo-target.sh)" bash harness/scripts/shared-build.sh -- clippy --locked --workspace --all-targets -- -D warnings --then test --locked --workspace -- --skip route_inventory_tests::every_served_route_is_in_the_inventory_and_classified

# F241: the one-time sweep of the tmux sockets and attach locks pij's test
# fixtures leaked into tmux's shared directory (`$TMUX_TMPDIR` or /tmp, then
# tmux-<uid>). Only fixture-prefixed names, only with no server answering and
# the lock not held, never one touched within 10 min. A dry run (counts and a
# sample) unless `--apply`. In-process probes, no launch per entry; built and
# run through shared-build (F217).
tmux-fixture-sweep *ARGS:
    PIJ_SHARED_TARGET="$(bash harness/scripts/cargo-target.sh)" bash harness/scripts/shared-build.sh -- run --locked -q -p pij-testkit --bin pij-tmux-fixture-sweep -- "$@"

# Cargo into a target several worktrees share, one worktree at a time (plan 198):
# lock, disk floor, fresh sources, CARGO_INCREMENTAL=0, niceness max(19, the
# caller's) on every cargo command (F186, F220: nice19.sh), always released.
# `PIJ_SHARED_TARGET=<abs dir> just shared-build [--timeout <min>] -- test -p pij-store --then clippy -p pij-store`
shared-build *ARGS:
    @bash harness/scripts/shared-build.sh "$@"

# --- ergonomics ---

# Link the pij extension + curated MCP/models into ~/.omp/agent and the native
# Copilot extension into ~/.copilot (canonical checkout only).
link:
    npm run link

unlink:
    npm run link -- --remove
    pij-rs claude-hooks --remove

# Report where the machine's live pij currently resolves — CLI bin, extension,
# skill store, and daemon. The quick answer to "am I on main or the worktree?".
where:
    @echo "pij CLI bin → $(realpath "$(command -v pij)" 2>/dev/null || echo '(not on PATH)')"
    @echo "extension   → $(readlink ~/.omp/agent/extensions/pij 2>/dev/null || echo '(unlinked)')"
    @echo "skill store → $(readlink ~/.agents/skills/pij 2>/dev/null || echo '(unlinked)')"
    @echo "pij-rs bin  → $(realpath "$(command -v pij-rs)" 2>/dev/null || echo '(not on PATH)')"
    @printf 'daemon      → '; pij-rs ping || true

# Structural gates for the /pij router skill (plan 030): registry↔module parity,
# sibling-blindness, line budgets, CLI-verb coverage, duplicated-prose scope.
pij-skill-check:
    bash harness/scripts/pij-skill-check.sh

# Link skills/pij MACHINE-WIDE from the canonical checkout. The shared
# link-global guard refuses linked worktrees before this recipe can remove the
# existing target, preventing a development checkout from hijacking every seat.
pij-skill-link-global:
    #!/bin/sh
    set -eu
    npm run link -- --check-only
    source="$(realpath skills/pij)"
    target="$HOME/.agents/skills/pij"
    mkdir -p "$(dirname "$target")"
    rm -rf "$target"
    ln -sfn "$source" "$target"
    echo "✓ $target → $source (symlink, drift-proof)"

# Link skills/nci (nano-context-iteration) machine-wide, for the shared skill store and for Claude.
# Same guard as above; a real folder or someone else's link at either path is left alone.
nci-skill-link-global:
    #!/bin/sh
    set -eu
    npm run link -- --check-only
    source="$(realpath skills/nci)"
    for target in "$HOME/.agents/skills/nci" "$HOME/.claude/skills/nci"; do
      if [ -e "$target" ] || [ -L "$target" ]; then
        [ "$(readlink "$target" || true)" = "$source" ] || { echo "✗ $target exists and is not this skill; move it first" >&2; exit 1; }
      fi
      mkdir -p "$(dirname "$target")"
      ln -sfn "$source" "$target"
      echo "✓ $target → $source"
    done

# Backwards-compatible alias; global skill installation is link-only.
pij-skill-install:
    just pij-skill-link-global

# Install the official OMP binary (GitHub releases, via https://omp.sh/install).
# Downloads the installer to a file and runs it, rather than `curl … | sh`: in a
# pipe the shell's exit status wins, so a failed download silently feeds an empty
# script to a shell that exits 0 and the caller believes it installed something.
_omp-binary-install *REF:
    #!/bin/sh
    set -eu
    tmp=$(mktemp)
    backup=""
    prev=$(command -v omp 2>/dev/null || true)
    if [ -n "$prev" ]; then
        backup=$(mktemp)
        cp "$prev" "$backup"
    fi
    trap 'rm -f "$tmp" "$backup"' EXIT
    if ! curl -fsSL --connect-timeout 10 --max-time 300 https://omp.sh/install -o "$tmp"; then
        echo "!! could not download the omp installer from https://omp.sh/install" >&2
        exit 1
    fi
    # Do NOT let `set -e` abort here. The upstream installer runs its own start
    # check and exits non-zero on the macOS stale-vnode SIGKILL below — the exact
    # failure the repair path that follows exists to fix. Aborting on its exit
    # code leaves the machine with a downloaded, unrunnable omp and no rollback.
    if [ -n "${1:-}" ]; then
        sh "$tmp" --binary --ref "$1" || true
    else
        sh "$tmp" --binary || true
    fi
    # A failed smoke check means we just replaced a working omp with one that does
    # not run. Put the old one back rather than leaving the machine without omp.
    if just _omp-smoke-check; then
        exit 0
    fi
    # Observed on macOS 25.x: the upstream installer rewrites the binary in place
    # (`curl -o "$INSTALL_DIR/omp"`), and a signed Mach-O rewritten over a vnode the
    # kernel has already validated gets SIGKILLed on launch — rc 137, no output, even
    # though the file is byte-complete, correctly signed and notarized. Re-materialising
    # it at a fresh inode (copy + atomic rename) clears the stale validation.
    now=$(command -v omp 2>/dev/null || true)
    if [ -n "$now" ]; then
        echo "= omp did not launch; re-materialising it at a fresh inode" >&2
        cp "$now" "$now.reinstall"
        chmod +x "$now.reinstall"
        mv "$now.reinstall" "$now"
        if just _omp-smoke-check; then
            exit 0
        fi
    fi
    if [ -n "$prev" ] && [ -n "$backup" ]; then
        echo "= rolling back to the previous omp binary at $prev" >&2
        cp "$backup" "$prev.rollback"
        chmod +x "$prev.rollback"
        mv "$prev.rollback" "$prev"
        echo "= rolled back: $(omp --version 2>/dev/null | head -1 || echo '(still not running)')" >&2
    fi
    exit 1

# A downloaded omp is not an installed omp. A byte-complete, correctly signed and
# notarized binary can still be SIGKILLed on launch (see _omp-binary-install), and a
# version delta alone would report that as a successful update. `--version` is the
# cheapest proof it actually runs.
_omp-smoke-check:
    #!/bin/sh
    set -eu
    if ! v=$(omp --version 2>/dev/null | head -1) || [ -z "$v" ]; then
        echo "!! the installed omp does not run — 'omp --version' produced no version." >&2
        echo "   The download itself may be fine; check 'codesign -v' and the file size" >&2
        echo "   against the release asset before assuming a network or registry fault." >&2
        echo "   Recover by pinning a release known to run here, e.g.:" >&2
        echo "     just _omp-binary-install v17.1.2" >&2
        exit 1
    fi
    echo "= omp runs: $v"

# Explain why omp's own updater could not reach its update source. omp's updater
# fetches https://registry.npmjs.org/@oh-my-pi/pi-coding-agent/latest directly: the
# host is compiled into the binary, so it honours neither `.npmrc` nor
# NPM_CONFIG_REGISTRY. On a machine where npmjs is blocked or proxied, that fetch
# always fails — and omp still exits 0.
_omp-update-diagnose:
    #!/bin/sh
    set -eu
    if curl -fsS --connect-timeout 10 --max-time 20 -o /dev/null https://registry.npmjs.org/ 2>/dev/null; then
        echo "  · registry.npmjs.org is reachable — the cause is not a blocked registry;"
        echo "    read omp's own message above (rate limit, TLS, or a transient network fault)."
    else
        echo "  · registry.npmjs.org is NOT reachable from this machine."
        echo "    omp's updater hardcodes that host, so it ignores your configured registry"
        echo "    (npm config get registry = $(npm config get registry 2>/dev/null || echo unknown))."
        echo "    The GitHub-releases installer used below is the supported path here."
    fi

# Latest omp release tag (bare version, no leading "v") from the same GitHub
# releases feed the installer uses. Prints nothing and fails if unreachable, so
# callers can tell "already latest" apart from "cannot reach any update source".
_omp-latest-release:
    #!/bin/sh
    set -eu
    json=$(curl -fsSL --connect-timeout 10 --max-time 30 \
        https://api.github.com/repos/can1357/oh-my-pi/releases/latest 2>/dev/null) || exit 1
    printf '%s' "$json" \
        | grep -o '"tag_name"[[:space:]]*:[[:space:]]*"[^"]*"' \
        | head -1 \
        | sed -e 's/.*"\(.*\)"/\1/' -e 's/^v//'

# Install OMP from the SAME governed npm proxy as everything else, so the
# supply-chain policy in .npmrc actually applies to it: the configured registry,
# `replace-registry-host`, the `before` cutoff and the 7-day `min-release-age`
# quarantine. `_npm-resolution` supplies that environment; nothing here bakes in
# a registry URL or relaxes policy.
#
# `@latest` here means "newest the PROXY offers that also satisfies the age
# quarantine" — deliberately BEHIND upstream. That lag is the control working,
# not a failure to update.
#
# The npm package is bun-shebanged (`#!/usr/bin/env bun`), so bun is a hard
# runtime dependency. It is installed from the proxy too: the platform binary
# ships as the `@oven/bun-*` optional dependency, i.e. registry payload rather
# than a postinstall download, so the chain stays governed end to end. bun is
# the one install here that must run scripts — its postinstall materialises the
# bin from that optional dependency.
_omp-npm-install:
    #!/bin/sh
    set -eu
    if ! command -v bun >/dev/null 2>&1; then
        echo "= installing bun (omp's runtime) from the governed proxy"
        just _npm-resolution npm install -g bun
    fi
    just _npm-resolution npm install -g --ignore-scripts @oh-my-pi/pi-coding-agent@latest
    just _omp-smoke-check

# Warn when a second omp exists outside the governed install. The GitHub-releases
# installer writes to ~/.local/bin; npm writes to `npm prefix -g`/bin. Whichever
# PATH reaches first wins, so an un-governed copy can silently shadow the vetted
# one — and it reports a HIGHER version, which reads as more up to date rather
# than as policy-evading.
_omp-shadow-check:
    #!/bin/sh
    set -eu
    governed="$(npm prefix -g)/bin/omp"
    active="$(command -v omp 2>/dev/null || true)"
    [ -n "$active" ] || exit 0
    if [ "$active" != "$governed" ] && [ -x "$governed" ]; then
        echo "!! the active omp is NOT the governed install:" >&2
        echo "   active:   $active ($("$active" --version 2>/dev/null | head -1))" >&2
        echo "   governed: $governed ($("$governed" --version 2>/dev/null | head -1))" >&2
        echo "   The active copy bypassed the npm proxy and its quarantine." >&2
        echo "   Remove it, or put $(dirname "$governed") earlier on PATH." >&2
        exit 1
    fi

# Install OMP from the governed registry when absent, then restore pij's managed
# OMP policy: only the pij extension plus the curated MCP and model config.
omp-install:
    #!/bin/sh
    set -eu
    if command -v omp >/dev/null 2>&1; then
        echo "= omp already installed: $(omp --version | head -1)"
    else
        just _omp-npm-install
    fi
    just link
    just omp-doctor

# Update OMP from the governed proxy, then re-apply managed links because
# updates may replace home state.
#
# `omp update` is NOT used, deliberately. Its update source
# (registry.npmjs.org/@oh-my-pi/pi-coding-agent) is compiled into the binary, so
# it honours neither .npmrc nor NPM_CONFIG_REGISTRY: on this machine it cannot
# reach that host at all, and where it could it would fetch a version the
# quarantine has not cleared. Same reason the GitHub-releases installer is no
# longer a fallback here — it is a different host, so reaching it proves the
# network works while proving nothing about the supply chain. That path survives
# as `just _omp-binary-install [REF]` for deliberate, explicitly-chosen recovery
# only; it is never reached automatically.
update-omp:
    #!/bin/sh
    set -eu
    before=$(omp --version 2>/dev/null | head -1 || true)
    if [ -z "$before" ]; then
        echo "= omp not installed — installing from the governed proxy"
    else
        echo "= current: $before"
    fi
    just _omp-npm-install
    after=$(omp --version 2>/dev/null | head -1)
    if [ -z "$before" ]; then
        echo "✓ omp installed: $after"
    elif [ "$before" != "$after" ]; then
        echo "✓ omp updated from the proxy: $before → $after"
    else
        echo "= already on the newest proxy release the quarantine allows: $after"
    fi
    just _omp-shadow-check
    just link
    just omp-doctor

omp-doctor:
    #!/bin/sh
    set -eu
    npm run link -- --check-only
    omp --version
    npm run link -- --doctor-omp

# Run vitest scoped to the flow-pair lib tests (explicit path bypasses vitest
# config include filter; also works with: just test skills/flow-pair/test/).
flow-pair-test *ARGS:
    harness/scripts/nice19.sh node_modules/.bin/vitest run skills/flow-pair/test/ "$@"

# Mutation smoke: PROVE the flow-pair suite actually guards a behaviour. The worker
# writes its own tests, so green != good — this deliberately breaks <file> with a
# sed ERE expr, asserts tests go RED, restores byte-identical, asserts GREEN again.
# A suite that stays green under mutation is decoration. See references/review-rubrics.md
# Dimension 0. Usage:
#   just flow-pair-mutate skills/flow-pair/lib/ledger.ts 's/if \(!ev[A-Za-z]+\.ok\)/if (false)/g'
#   just flow-pair-mutate <file> '<expr>' 'npx vitest run <suite>'   # target the suite that guards <file>
flow-pair-mutate file expr *test_cmd:
    harness/scripts/nice19.sh bash harness/scripts/flow-pair-mutate.sh "{{file}}" '{{expr}}' {{test_cmd}}

# --- pij-rs daemon + CLI ---

_pij-bin-shape-check global_npm_root pij_bin:
    @set -eu; \
      expected="{{global_npm_root}}/pij/harness/scripts/pij-cli.cjs"; \
      test -e "{{pij_bin}}" || { \
        echo "❌ global pij bin is missing: {{pij_bin}}"; \
        echo "   run npm link from the local main checkout, or run: just install"; \
        exit 1; \
      }; \
      test -f "$expected" || { \
        echo "❌ linked pij package has no wrapper at: $expected"; \
        echo "   run npm link from the local main checkout, or run: just install"; \
        exit 1; \
      }; \
      actual="$(realpath "{{pij_bin}}")"; \
      expected="$(realpath "$expected")"; \
      if [ "$actual" != "$expected" ]; then \
        echo "❌ stale global pij bin: {{pij_bin}} -> $actual"; \
        echo "   expected: $expected"; \
        echo "   run npm link from the local main checkout, or run: just install"; \
        exit 1; \
      fi; \
      echo "pij bin: $actual"

# F187: every pij binary on PATH must survive a deleted or cleaned cargo target/.
# What runs is the first `pij` or `pij-*` of each name on an absolute PATH entry that
# is an executable file, links followed: the rule the pij shim uses for pij-rs
# (harness/scripts/pij-cli.cjs, resolvePijRs). Flags one that resolves into a target/,
# and a broken link of a name nothing on PATH runs, with the fix. Read-only.
_pij-bins-path-check:
    #!/bin/sh
    fix() { case $1 in pij-rs) echo "run: just rs-install" ;; *) echo "remove it, or point it at a copy outside target/" ;; esac; }
    bad=0 runs=: broken=
    IFS=:
    for dir in $PATH; do
      case $dir in /*) ;; *) continue ;; esac
      for f in "$dir"/pij "$dir"/pij-*; do
        name=${f##*/}
        case $runs in *:"$name":*) continue ;; esac
        if [ -f "$f" ] && [ -x "$f" ]; then
          runs="$runs$name:"
          real=$(realpath "$f")
          case $real in
            */target/*) echo "❌ $f resolves into a cargo target/ ($real), so deleting or cleaning it takes $name down: $(fix "$name")"; bad=1 ;;
          esac
        elif [ -L "$f" ] && [ ! -e "$f" ]; then
          broken="$broken$f:"
        fi
      done
    done
    set -f
    for f in $broken; do
      name=${f##*/}
      case $runs in *:"$name":*) continue ;; esac
      echo "❌ $f is a broken link (to $(readlink "$f")) and no other $name on PATH runs: $(fix "$name")"
      bad=1
    done
    [ "$bad" -eq 0 ] && echo "pij bins:   none on PATH resolve into a cargo target/"
    exit "$bad"

# Rebuild pij-rs from THIS checkout and restart the production rs daemon in one act
# (sub-second gap; clients reconnect). Standing order after any rs merge. Verifies pid change + ping.
bounce-rs:
    #!/usr/bin/env bash
    set -eu
    # PIJ_IDLE_NUDGE reaches the daemon (and the LaunchAgent plist) only as 1 or 0: any
    # other value is refused here, before anything is built, stopped or written (#196 S196-001).
    case "$(printf %s "${PIJ_IDLE_NUDGE-1}" | tr '[:upper:]' '[:lower:]')" in
      1|on|true) idle_nudge=1 ;;
      0|off|false) idle_nudge=0 ;;
      *) echo "bounce-rs: PIJ_IDLE_NUDGE must be 1, on, true, 0, off or false (case-insensitive); nothing was changed" >&2; exit 2 ;;
    esac
    # F226: built through shared-build (lock, this tree's own sources, clean
    # build inputs), stamped, and copied out under the lock; that private copy is
    # refused unless it carries this checkout's commit, and it is what is
    # installed. A failed build stops here, before anything is installed or the
    # daemon is stopped.
    built="$(bash harness/scripts/release-build.sh)"
    trap 'rm -rf "${built%/*}"' EXIT
    # F187: refresh the installed copy (and the PATH link) from this build and
    # launch that, never target/. The running daemon keeps its own file.
    bin="$(npm prefix -g)/bin"
    sh harness/scripts/install-pij-rs.sh "$built" "$bin" >/dev/null
    bin="$bin/pij-rs"
    managed=no
    os=$(uname -s)
    if [ "$os" = Linux ]; then
      managed=$(bash harness/scripts/rs-systemd.sh state)
    fi
    old=$(lsof -nP -iTCP:7461 -sTCP:LISTEN -t || true)
    # F238: SIGINT, the daemon's graceful stop, so its tmux control client leaves
    # through its teardown; then wait for the old pid before the new one starts.
    # The wait is on the clock, not a count (bash's SECONDS, whole seconds): it
    # ends 29 to 30 s after the signal, plus at most one 0.2 s sleep. Only then
    # SIGKILL, and a second wait (4 to 5 s) for the pid to go. A daemon still
    # there, or a port still held, after that starts nothing: two daemons are
    # worse than none. Absolute /bin/sleep: no PATH search per poll (AGENTS.md).
    if [ -n "$old" ]; then
      # F242, belt and braces: switch `_pij`'s destroy-unattached off on the
      # daemon's tmux server before the signal, so no exit of its control
      # client, the SIGKILL below or a crash included, can destroy `_pij` under
      # it (F237); the new daemon's setup switches it back on. The server is
      # named as the daemon names it, PIJ_TMUX_SERVER's label (-L) or none, and
      # tmux finds the socket itself ($TMUX's, else the default one), with its
      # own check of the socket directory: never -S (S293-001). tmux by the path
      # the shell resolves, once, as the daemon resolves it (a PATH search): no
      # tmux on this PATH is a failure, never a skip (F244). Bounded (P293-001):
      # the call has 1 to 2 s on the clock (bash's SECONDS), then is killed, and
      # gets 1 to 2 s more to go (F244); one that outlives that is left. No
      # server (no socket, or a refusal checked as below, F245) or no
      # `_pij` (a first boot: nothing to protect) and success go on to the
      # signal; a timeout, a missing tmux or any other failure refuses the
      # bounce with the old daemon untouched, unless PIJ_BOUNCE_UNSAFE=1 says a
      # human checked.
      #
      # bounded <pid> <seconds>: wait on the clock for one launched background
      # job, at most 1 to <seconds> s, then kill -9 it and give it 1 to 2 s more
      # to go. Returns the job's own status, 124 once it was killed, or 125 if
      # it outlived kill -9 (left, never waited on). Absolute /bin/sleep per
      # poll. It bounds that launched read only (tmux here, lsof below), not
      # the bounce: the in-shell parsing and file tests around it sit outside
      # every budget (F247).
      bounded() {
        local pid=$1 limit=$2 since=$SECONDS
        while kill -0 "$pid" 2>/dev/null && [ $((SECONDS - since)) -lt "$limit" ]; do /bin/sleep 0.1; done
        if kill -0 "$pid" 2>/dev/null; then
          kill -9 "$pid" 2>/dev/null || true
          since=$SECONDS
          while kill -0 "$pid" 2>/dev/null && [ $((SECONDS - since)) -lt 2 ]; do /bin/sleep 0.1; done
          if kill -0 "$pid" 2>/dev/null; then return 125; fi
          wait "$pid" 2>/dev/null || true
          return 124
        fi
        wait "$pid"
      }
      label="${PIJ_TMUX_SERVER:-}"
      if tmux_bin=$(command -v tmux); then
        set_err="${built%/*}/destroy-unattached.err"
        # stdin and stdout from /dev/null: a tmux client hands both to the
        # server, and a frozen server would hold this recipe's own output open.
        if [ -n "$label" ]; then
          "$tmux_bin" -L "$label" set-option -t _pij: destroy-unattached off </dev/null >/dev/null 2>"$set_err" &
        else
          "$tmux_bin" set-option -t _pij: destroy-unattached off </dev/null >/dev/null 2>"$set_err" &
        fi
        setter=$!
        status=0
        bounded "$setter" 2 || status=$?
        if [ "$status" = 125 ]; then
          unsafe="tmux did not answer in 2 s and outlived kill -9 (pid $setter)"
        elif [ "$status" = 124 ]; then
          unsafe="tmux did not answer in 2 s"
        elif [ "$status" = 0 ]; then
          unsafe=""
        # Linux reports EAGAIN for a full Unix listen queue, not ECONNREFUSED.
        # Only the latter produces this tmux diagnostic. Never skip a timeout.
        elif [[ $os == Linux && $(<"$set_err") == "no server running on "* ]]; then
          unsafe=""
        else
          why=$(<"$set_err")
          case "$why" in
            "no server running on "*)
              # F245: tmux says this when its connect() is refused, and on
              # Darwin a live server with a full listen backlog refuses too.
              # Go on only if no process of ours holds that socket: one
              # /usr/sbin/lsof (PIJ_BOUNCE_LSOF is a test seam), the launch
              # bounded like tmux's, with 1 to 5 s (it reads every process's
              # sockets); the matching below is not. A timeout, or lsof
              # failing, refuses. The uid is bash's own $UID: no launch (F247).
              # macOS's bash 3.2 takes UID from the environment, so one that
              # isn't all digits refuses (S299-N2): refusing adds nothing to
              # launch, and whoever sets this recipe's environment can already
              # set PIJ_BOUNCE_UNSAFE=1, so it is no boundary either way.
              #
              # #298 round 2: a bound path matches by device and inode
              # (`-ef`), never by spelling (bee: tmux's /private/tmp/… is
              # lsof's /tmp/…). lsof escapes bytes (`\\`, `\n`, `\t`, `\xHH`,
              # which printf %b decodes) and writes byte 1 and the two
              # characters `^A` alike, so a `^` refuses (sawfish). Any bound
              # path that can't be looked at now (`-e` fails: unlinked, or a
              # permission) refuses too: it might be this socket by another
              # name. In-shell: no launch per line.
              sock="${why#no server running on }"
              held_out="${built%/*}/socket-holders.out"
              status=0
              case "$UID" in
                '' | *[!0-9]*) status=uid ;;
                *)
                  LC_ALL=C "${PIJ_BOUNCE_LSOF:-/usr/sbin/lsof}" -nP -a -U -u "$UID" -F n </dev/null >"$held_out" 2>/dev/null &
                  reader=$!
                  bounded "$reader" 5 || status=$?
                  ;;
              esac
              if [ "$status" = uid ]; then
                unsafe="tmux was refused, and this shell's UID is not a number (bash 3.2 takes it from the environment), so lsof can't be asked what holds $sock"
              elif [ "$status" = 124 ] || [ "$status" = 125 ]; then
                unsafe="tmux was refused, and lsof did not say in 5 s what holds $sock"
              elif [ "$status" != 0 ]; then
                unsafe="tmux was refused, and what holds $sock could not be read"
              elif [ ! -e "$sock" ]; then
                unsafe="tmux was refused, and $sock could not be looked at"
              else
                unsafe=""
                while IFS= read -r line; do
                  case $line in
                    n/*) ;;
                    *) continue ;;
                  esac
                  case $line in
                    *^*)
                      unsafe="tmux was refused, and lsof named a socket it could not spell exactly (${line#n})"
                      break
                      ;;
                  esac
                  printf -v name '%b' "${line#n}"
                  if ! [ -e "$name" ]; then
                    unsafe="tmux was refused, and lsof named $name, which could not be looked at"
                    break
                  elif [ "$name" -ef "$sock" ]; then
                    unsafe="tmux was refused, but a process holds $sock (a live server with a full backlog)"
                    break
                  fi
                done <"$held_out"
              fi
              ;;
            "error connecting to "*"(No such file or directory)"* | "no such session: _pij"* | "can't find session"*) unsafe="" ;;
            *) unsafe="tmux failed: ${why:-no diagnostic}" ;;
          esac
        fi
      else
        tmux_bin=tmux
        unsafe="tmux is not on PATH"
      fi
      if [ -n "$unsafe" ]; then
        manual="$tmux_bin${label:+ -L $label} set-option -t _pij: destroy-unattached off"
        if [ "${PIJ_BOUNCE_UNSAFE:-}" = 1 ]; then
          echo "bounce-rs: could not run '$manual' ($unsafe); PIJ_BOUNCE_UNSAFE=1, stopping pid $old anyway" >&2
        else
          echo "bounce-rs: could not run '$manual' ($unsafe), so stopping pid $old could crash that tmux server (F237); the daemon was not stopped (the new build is installed). Run it by hand, then just bounce-rs again; or, having checked that server, PIJ_BOUNCE_UNSAFE=1 just bounce-rs" >&2
          exit 1
        fi
      fi
    fi
    if [ "$managed" = active ]; then
      systemctl --user restart pij-rs-daemon.service
    elif [ -n "$old" ]; then
      kill -INT "$old" 2>/dev/null || true
      since=$SECONDS
      while kill -0 "$old" 2>/dev/null && [ $((SECONDS - since)) -lt 30 ]; do /bin/sleep 0.2; done
      if kill -0 "$old" 2>/dev/null; then
        echo "bounce-rs: pid $old did not stop in 30s; killing it" >&2
        kill -9 "$old" 2>/dev/null || true
        since=$SECONDS
        while kill -0 "$old" 2>/dev/null && [ $((SECONDS - since)) -lt 5 ]; do /bin/sleep 0.2; done
      fi
      held=$(lsof -nP -iTCP:7461 -sTCP:LISTEN -t || true)
      if kill -0 "$old" 2>/dev/null || [ -n "$held" ]; then
        echo "bounce-rs: pid $old is still running or :7461 is still held (by ${held:-nothing}); no daemon was started. Stop it, then run just bounce-rs again." >&2
        exit 1
      fi
    fi
    # Telegram worker is OPT-IN by env (crates/daemon/src/lib.rs); a bare restart silently turns it off.
    # The idle-holder nudge is OFF in a bare daemon (Config::idle_nudge, F144) and ON from this recipe
    # and rs-autostart (F147). A managed restart uses the unit's saved environment.
    if [ "$managed" = inactive ]; then
      systemctl --user start pij-rs-daemon.service
    elif [ "$managed" = no ]; then
      mkdir -p "$HOME/.pij-rs"
      (PIJ_RETIRED_HARNESSES="${PIJ_RETIRED_HARNESSES-pi}" PIJ_TELEGRAM_ENV="${PIJ_TELEGRAM_ENV:-$HOME/.pij/telegram.env}" PIJ_IDLE_NUDGE="$idle_nudge" nohup "$bin" daemon >> "$HOME/.pij-rs/daemon.log" 2>&1 &)
    fi
    sleep 1.5
    new=$(lsof -nP -iTCP:7461 -sTCP:LISTEN -t || true)
    [ -n "$new" ] && [ "$new" != "$old" ] || { echo "bounce-rs: daemon did not come back (old=$old new=$new)" >&2; exit 1; }
    "$bin" ping
    echo "bounce-rs: pid $old -> $new"

# Start the production rs daemon at login (systemd user service or launchd LaunchAgent).
# launchd execs Apple-signed /bin/sh, which execs pij-rs: after the 2026-09-27 macOS
# upgrade launchd killed the ad-hoc (cargo linker-signed) binary at login with
# OS_REASON_CODESIGNING "Launch Constraint Violation" while a shell ran it fine.
# No KeepAlive on purpose: bounce-rs kills and relaunches by port, and a KeepAlive
# respawn would race it for 7461. Env mirrors bounce-rs (the idle nudge ON unless
# PIJ_IDLE_NUDGE=0 when this runs, F147); PATH is captured from this shell.
# The plist execs npm's bin/pij-rs, the PATH link to the copy rs-install and
# bounce-rs install (F187), so it never runs out of target/.
rs-autostart:
    #!/usr/bin/env sh
    set -eu
    # PIJ_IDLE_NUDGE reaches the daemon (and the LaunchAgent plist) only as 1 or 0: any
    # other value is refused here, before anything is built, stopped or written (#196 S196-001).
    case "$(printf %s "${PIJ_IDLE_NUDGE-1}" | tr '[:upper:]' '[:lower:]')" in
      1|on|true) idle_nudge=1 ;;
      0|off|false) idle_nudge=0 ;;
      *) echo "rs-autostart: PIJ_IDLE_NUDGE must be 1, on, true, 0, off or false (case-insensitive); nothing was changed" >&2; exit 2 ;;
    esac
    if [ "$(uname -s)" = Linux ]; then exec bash harness/scripts/rs-systemd.sh on "$idle_nudge"; fi
    label=dev.pij.rs-daemon
    bin="$(npm prefix -g)/bin/pij-rs"
    plist="$HOME/Library/LaunchAgents/$label.plist"
    mkdir -p "$HOME/Library/LaunchAgents"
    cat > "$plist" <<PLIST
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0"><dict>
      <key>Label</key><string>$label</string>
      <key>ProgramArguments</key><array><string>/bin/sh</string><string>-c</string><string>exec "$bin" daemon</string></array>
      <key>EnvironmentVariables</key><dict>
        <key>PATH</key><string>$PATH</string>
        <key>PIJ_RETIRED_HARNESSES</key><string>${PIJ_RETIRED_HARNESSES-pi}</string>
        <key>PIJ_TELEGRAM_ENV</key><string>${PIJ_TELEGRAM_ENV:-$HOME/.pij/telegram.env}</string>
        <key>PIJ_IDLE_NUDGE</key><string>$idle_nudge</string>
      </dict>
      <key>RunAtLoad</key><true/>
      <key>StandardOutPath</key><string>$HOME/.pij-rs/daemon.log</string>
      <key>StandardErrorPath</key><string>$HOME/.pij-rs/daemon.log</string>
    </dict></plist>
    PLIST
    plutil -lint "$plist"
    # Register without starting now if a daemon already holds 7461 (it would just fail to bind).
    launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
    if lsof -nP -iTCP:7461 -sTCP:LISTEN -t >/dev/null; then
      echo "rs-autostart: installed $plist (daemon already running; takes effect at next login)"
    else
      launchctl bootstrap "gui/$(id -u)" "$plist" && echo "rs-autostart: installed and started $label"
    fi

# Remove the LaunchAgent or stop and disable the systemd user service.
rs-autostart-off:
    #!/bin/sh
    set -eu
    if [ "$(uname -s)" = Linux ]; then exec bash harness/scripts/rs-systemd.sh off; fi
    launchctl bootout "gui/$(id -u)/dev.pij.rs-daemon" 2>/dev/null || true
    rm -f "$HOME/Library/LaunchAgents/dev.pij.rs-daemon.plist"
    echo "rs-autostart: removed"

# Run the Copilot cache-proxy sidecar (plan 228) at login and keep it running:
# `pij-rs cache-proxy` on 127.0.0.1:7471, its own LaunchAgent, so a daemon bounce
# never touches it. Same shape as rs-autostart (Apple-signed /bin/sh execs npm's
# bin/pij-rs, PATH captured here so the sidecar finds gh), plus KeepAlive with
# ThrottleInterval 10: unlike the daemon nothing relaunches it by port, so launchd
# restarts it after a crash, at most every 10 s. `just cache-proxy-autostart <path>`
# only writes and lints the plist at <path> (no launchctl), for proof on a machine
# that must not install it.
cache-proxy-autostart out="":
    #!/usr/bin/env sh
    set -eu
    label=dev.pij.cache-proxy
    bin="$(npm prefix -g)/bin/pij-rs"
    plist="{{out}}"
    if [ -z "$plist" ]; then
      plist="$HOME/Library/LaunchAgents/$label.plist"
      mkdir -p "$HOME/Library/LaunchAgents"
    fi
    cat > "$plist" <<PLIST
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0"><dict>
      <key>Label</key><string>$label</string>
      <key>ProgramArguments</key><array><string>/bin/sh</string><string>-c</string><string>exec "$bin" cache-proxy</string></array>
      <key>EnvironmentVariables</key><dict>
        <key>PATH</key><string>$PATH</string>
      </dict>
      <key>RunAtLoad</key><true/>
      <key>KeepAlive</key><true/>
      <key>ThrottleInterval</key><integer>10</integer>
      <key>StandardOutPath</key><string>$HOME/.pij-rs/cache-proxy.log</string>
      <key>StandardErrorPath</key><string>$HOME/.pij-rs/cache-proxy.log</string>
    </dict></plist>
    PLIST
    plutil -lint "$plist"
    if [ -n "{{out}}" ]; then
      echo "cache-proxy-autostart: wrote $plist only (no launchctl)"
      exit 0
    fi
    launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
    if lsof -nP -iTCP:7471 -sTCP:LISTEN -t >/dev/null; then
      echo "cache-proxy-autostart: installed $plist (something already listens on 7471; takes effect at next login)"
    else
      launchctl bootstrap "gui/$(id -u)" "$plist" && echo "cache-proxy-autostart: installed and started $label"
    fi

# Remove the cache-proxy LaunchAgent; booting it out also stops the sidecar.
cache-proxy-autostart-off:
    launchctl bootout "gui/$(id -u)/dev.pij.cache-proxy" 2>/dev/null || true
    rm -f "$HOME/Library/LaunchAgents/dev.pij.cache-proxy.plist"
    @echo "cache-proxy-autostart: removed"
