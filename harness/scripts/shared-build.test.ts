import { type ChildProcess, type SpawnOptions, spawn, spawnSync } from "node:child_process";
import {
	chmodSync,
	existsSync,
	lstatSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	statSync,
	symlinkSync,
	utimesSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { gitEnv } from "../driver/git-env.js";
import { scaled } from "../driver/time-scale.js";

// Plan 198: `just shared-build`, driven with a fake cargo and a fake df in
// temporary directories. Never the real shared target.
const SCRIPT = resolve(import.meta.dirname, "shared-build.sh");
const GIB_KIB = 1_048_576;
const roots: string[] = [];
/**
 * Git that reads no user or system config: a global `trace2.eventtarget`
 * hands every git command to a machine-wide daemon (git-ai), which then
 * writes into the fixture's .git and races teardown (ENOTEMPTY).
 */
const HERMETIC_GIT = { GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_NOSYSTEM: "1" };

/** The script's KILL escalation, read from it so a wait here never gives up first. */
const DRAIN_MS = Number(/^DRAIN_TICKS=(\d+)/m.exec(readFileSync(SCRIPT, "utf8"))?.[1]) * 100;
if (!Number.isFinite(DRAIN_MS)) throw new Error(`no DRAIN_TICKS=<n> line in ${SCRIPT}`);
/** Every process this file starts that can outlive its test, each its own process group (detached). */
const fixtures: ChildProcess[] = [];

afterEach(
	async () => {
		const left = await stopFixtures();
		for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
		expect(left, "fixture process groups still alive after teardown").toEqual([]);
	},
	scaled(DRAIN_MS + 10_000),
);

function track(child: ChildProcess): ChildProcess {
	fixtures.push(child);
	return child;
}

/** What teardown does to process groups; a test swaps it for a mock. */
interface GroupSignals {
	/** The groups of these running leaders and their live descendants, read now. */
	groupsOf(leaders: number[]): number[];
	alive(group: number): boolean;
	signal(group: number, signal: "SIGTERM" | "SIGKILL"): void;
	now(): number;
	tick(): Promise<void>;
}

const realSignals: GroupSignals = {
	groupsOf: fixtureGroups,
	alive(group) {
		try {
			process.kill(-group, 0);
			return true;
		} catch (error) {
			return (error as NodeJS.ErrnoException).code === "EPERM";
		}
	},
	signal(group, signal) {
		try {
			process.kill(-group, signal);
		} catch {}
	},
	now: Date.now,
	tick: () => new Promise((r) => setTimeout(r, 100)),
};

/**
 * The groups of every fixture still running and of each of its descendants
 * (the script's jobs run in groups of their own): one /bin/ps, only when a
 * fixture still runs. Only groups this file started, never by pattern (rule 6).
 */
function fixtureGroups(leaders: number[]): number[] {
	if (leaders.length === 0) return [];
	const rows = (
		spawnSync("/bin/ps", ["-A", "-o", "pid=,ppid=,pgid="], { timeout: scaled(5_000) }).stdout ?? ""
	)
		.toString()
		.trim()
		.split("\n")
		.map((row) => row.trim().split(/\s+/).map(Number));
	const tree = new Set(leaders);
	for (let grew = true; grew; ) {
		grew = false;
		for (const [pid, ppid] of rows) {
			if (pid !== undefined && ppid !== undefined && tree.has(ppid) && !tree.has(pid)) {
				tree.add(pid);
				grew = true;
			}
		}
	}
	const groups = new Set(leaders);
	for (const [pid, , pgid] of rows)
		if (pid !== undefined && pgid && tree.has(pid)) groups.add(pgid);
	return [...groups];
}

/**
 * F281: stops every fixture still running, by its own process groups: TERM
 * each tick (as the script's drain does), KILL past the script's own KILL
 * escalation. Returns the groups still alive after, which teardown fails on.
 */
function stopFixtures(): Promise<number[]> {
	const started = fixtures.splice(0);
	return stopGroups(() =>
		started.flatMap((child) =>
			child.pid !== undefined && child.exitCode === null && child.signalCode === null
				? [child.pid]
				: [],
		),
	);
}

/**
 * A group recorded from a running fixture's tree stays ours after its leader
 * exits, but only until it is first seen gone: its number can then be reused
 * by a group that is not ours, so it is retired, and comes back only if a
 * running fixture's tree names it again (B350-R1-01, rule 6).
 */
async function stopGroups(
	running: () => number[],
	io: GroupSignals = realSignals,
): Promise<number[]> {
	const groups = new Set<number>();
	const killAt = io.now() + scaled(DRAIN_MS + 5_000);
	const giveUpAt = killAt + scaled(2_000);
	for (;;) {
		for (const group of io.groupsOf(running())) groups.add(group);
		for (const group of groups) if (!io.alive(group)) groups.delete(group);
		if (groups.size === 0 || io.now() > giveUpAt) return [...groups];
		for (const group of groups) io.signal(group, io.now() < killAt ? "SIGTERM" : "SIGKILL");
		await io.tick();
	}
}

function executable(path: string, body: string): void {
	writeFileSync(path, `#!/bin/sh\n${body}\n`);
	chmodSync(path, 0o755);
}

interface Fixture {
	root: string;
	worktree: string;
	target: string;
	lock: string;
	log: string;
	free: string;
	env: NodeJS.ProcessEnv;
}

function fixture(): Fixture {
	const root = realpathSync(mkdtempSync(join(tmpdir(), "pij-shared-build-")));
	roots.push(root);
	const bin = join(root, "bin");
	const worktree = join(root, "worktree");
	mkdirSync(bin);
	for (const [crate, file] of [
		["alpha", "lib.rs"],
		["beta", "main.rs"],
	]) {
		mkdirSync(join(worktree, "crates", crate, "src"), { recursive: true });
		writeFileSync(join(worktree, "crates", crate, "src", file), "\n");
	}
	spawnSync("git", ["init", "-q", worktree], { env: gitEnv(HERMETIC_GIT) });
	const target = join(root, "target");
	const log = join(root, "cargo.log");
	const free = join(root, "free-kib");
	writeFileSync(free, String(40 * GIB_KIB));
	// Logs each run's start and end, its environment and the lock owner seen
	// while it runs; `drop` lowers the free space, `fail` exits non-zero.
	executable(
		join(bin, "cargo"),
		[
			// cargo 1.98 refuses `--doc` with `--no-run`: doctests build as they run.
			'case " $* " in *" --doc "*) case " $* " in *" --no-run "*) echo "error: can\'t skip running doc tests with --no-run" >&2; exit 101;; esac;; esac',
			'echo "start $1 target=$CARGO_TARGET_DIR incremental=$CARGO_INCREMENTAL" >> "$LOG"',
			'cat "$CARGO_TARGET_DIR.lock/owner" >> "$LOG"',
			// The parallelism cap that reached cargo (F126).
			'echo "jobs $1 build=$CARGO_BUILD_JOBS test=$RUST_TEST_THREADS" >> "$LOG"',
			'[ "$1" = drop ] && echo 1024 > "$FREE"',
			// The scheduling cargo runs under: its niceness, and the flag a fake
			// taskpolicy passed down, had one wrapped it (F186: none ever does).
			'[ -n "$NICENESS" ] && echo "niceness=$(ps -o nice= -p $$ | tr -d \' \') taskpolicy=$FAKE_TASKPOLICY args=$*" >> "$LOG"',
			// The script's own niceness (nice execs into cargo, so the parent is it).
			'[ -n "$NICENESS" ] && echo "parent-niceness=$(ps -o nice= -p $PPID | tr -d \' \')" >> "$LOG"',
			// A build child (rustc, a build script) that ticks into the log
			// while alive; cargo waits for it, as cargo waits for rustc.
			'[ -n "$WORKER" ] && ( i=0; while [ $i -lt 25 ]; do echo "tick $1" >> "$LOG"; sleep 0.2; i=$((i+1)); done ) </dev/null >/dev/null 2>&1 &',
			// F281 (N5): `cargo test -v` prints each compile as `Running \`rustc …\``.
			'[ -n "$VERBOSE" ] && [ "$1" = test ] && echo "     Running \\`rustc --crate-name alpha src/lib.rs\\`" >&2',
			// An orphaned sleep must not hold the test's stderr pipe open.
			'[ -n "$NAP" ] && sleep "$NAP" </dev/null >/dev/null 2>&1',
			// F273: a test run that closes its output `CLOSE` s in and ends
			// `CLOSE` s after that, as cargo does after its last test binary.
			'[ -n "$CLOSE" ] && [ "$1" = test ] && sleep "$CLOSE" && exec >/dev/null 2>&1 && sleep "$CLOSE"',
			// F281: a test run's output, as cargo and libtest print it: the
			// first test binary's `Running` line on stderr, a result on stdout;
			// under -v, the binary's command line, then libtest's own count.
			'[ "$RUNNING" = 1 ] && [ "$1" = test ] && echo "     Running unittests src/lib.rs (target/debug/deps/alpha-0123)" >&2 && echo "test alpha::first ... ok"',
			'[ "$RUNNING" = verbose ] && [ "$1" = test ] && echo "     Running \\`target/debug/deps/alpha-0123\\`" >&2 && echo "running 1 test" && echo "test alpha::first ... ok"',
			// F281 (N4): a serial run's unfinished line, as libtest leaves it.
			'[ -n "$PARTIAL" ] && [ "$1" = test ] && printf "test b_hangs ... "',
			// A test binary that never ends (F273): `HANG` names it; it runs only
			// for `cargo test`, in cargo's group, as libtest's binary does.
			'[ -n "$HANG" ] && [ "$1" = test ] && "$HANG" </dev/null >/dev/null 2>&1',
			// An artifact in the profile's deps, as a real build leaves (F243).
			// `ARTIFACT_AT` puts it elsewhere, relative to the target (a target triple's layout).
			'[ -n "$ARTIFACT_AT" ] || ARTIFACT_AT=debug/deps/libalpha.rlib',
			'[ -n "$ARTIFACT" ] && at="$CARGO_TARGET_DIR/$ARTIFACT_AT" && mkdir -p "$(dirname "$at")" && date > "$at"',
			"wait",
			'echo "end $1" >> "$LOG"',
			'[ "$1" = fail ] && exit 7',
			// F281 (N6): a test run that fails, with libtest's status.
			'[ -n "$TEST_STATUS" ] && [ "$1" = test ] && exit "$TEST_STATUS"',
			"exit 0",
		].join("\n"),
	);
	const df = join(root, "df");
	executable(
		df,
		[
			'echo "Filesystem 1024-blocks Used Available Capacity Mounted on"',
			'echo "fake 100000000 0 $(cat "$FREE") 0% /"',
		].join("\n"),
	);
	return {
		root,
		worktree,
		target,
		lock: `${target}.lock`,
		log,
		free,
		env: {
			...gitEnv(HERMETIC_GIT),
			PATH: `${bin}:${process.env.PATH}`,
			PIJ_SHARED_TARGET: target,
			PIJ_SHARED_BUILD_DF: df,
			PIJ_SHARED_BUILD_POLL_SECONDS: "1",
			PIJ_DISK_FLOOR_GB: "25",
			// Unset unless a test supplies them: the caps default to 4.
			PIJ_CARGO_JOBS: "",
			RUST_TEST_THREADS: "",
			// Absent, not empty, so only the script's own export can set it (an
			// ambient one would reach cargo, since bash keeps it exported).
			CARGO_BUILD_JOBS: undefined,
			PIJ_ID: "pij-test-seat",
			LOG: log,
			FREE: free,
			NAP: "",
			WORKER: "",
			NICENESS: "",
			HANG: "",
			RUNNING: "",
			VERBOSE: "",
			TEST_STATUS: "",
			PARTIAL: "",
			CLOSE: "",
			PIJ_SHARED_BUILD_FILTERED_TEST_LIMIT: undefined,
			PIJ_SHARED_BUILD_TEST_IDLE: undefined,
			HANG_PID: join(root, "hang.pid"),
			PIJ_SHARED_BUILD_TEST_LIMIT: undefined,
			PIJ_TEST_TIME_SCALE: undefined,
			ARTIFACT: "",
			ARTIFACT_AT: "",
			FAKE_TASKPOLICY: "none",
		},
	};
}

interface Run {
	code: number | null;
	stdout: string;
	stderr: string;
}

function start(
	f: Fixture,
	args: string[],
	env: NodeJS.ProcessEnv = {},
	umask?: string,
	parentNice: readonly number[] = [],
) {
	const options: SpawnOptions = { cwd: f.worktree, env: { ...f.env, ...env }, detached: true };
	// The caller's own niceness: each entry wraps the script in one more nice.
	const niced = parentNice.flatMap((n) => ["/usr/bin/nice", "-n", String(n)]);
	const child = umask
		? spawn("sh", ["-c", `umask ${umask} && exec bash "$0" "$@"`, SCRIPT, ...args], options)
		: niced.length > 0
			? spawn(niced[0] ?? "", [...niced.slice(1), "bash", SCRIPT, ...args], options)
			: spawn("bash", [SCRIPT, ...args], options);
	track(child);
	let stdout = "";
	let stderr = "";
	child.stdout?.on("data", (chunk: Buffer) => {
		stdout += chunk.toString();
	});
	child.stderr?.on("data", (chunk: Buffer) => {
		stderr += chunk.toString();
	});
	const { promise: done, resolve: resolveRun } = Promise.withResolvers<Run>();
	child.on("close", (code) => resolveRun({ code, stdout, stderr }));
	return { child, done, stderr: () => stderr };
}

function run(f: Fixture, args: string[], env: NodeJS.ProcessEnv = {}): Promise<Run> {
	return start(f, args, env).done;
}

function log(f: Fixture): string[] {
	return existsSync(f.log) ? readFileSync(f.log, "utf8").trim().split("\n") : [];
}

function escapeRegExp(text: string): string {
	return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

async function until(check: () => boolean): Promise<void> {
	for (let i = 0; i < 200 && !check(); i++) await new Promise((r) => setTimeout(r, 50));
	expect(check()).toBe(true);
}

describe("just shared-build", () => {
	it("refuses by name without an absolute PIJ_SHARED_TARGET and runs no cargo", async () => {
		const f = fixture();
		const unset = await run(f, ["--", "build"], { PIJ_SHARED_TARGET: "" });
		expect(unset.code).toBe(2);
		expect(unset.stderr).toContain("PIJ_SHARED_TARGET is not set");
		const relative = await run(f, ["--", "build"], { PIJ_SHARED_TARGET: "target" });
		expect(relative.code).toBe(2);
		expect(relative.stderr).toContain("must be absolute");
		expect(log(f)).toEqual([]);
		expect(existsSync(f.lock)).toBe(false);
	});

	it("caps cargo's jobs and test threads at 4 by default, prints the cap, and PIJ_CARGO_JOBS sets both (F126)", async () => {
		const jobs = (f: Fixture) => log(f).filter((line) => line.startsWith("jobs "));
		const capped = fixture();
		const result = await run(capped, ["--", "build", "--then", "test"]);
		expect(result.code).toBe(0);
		expect(result.stderr).toContain(
			"shared-build: cargo jobs: 4 (PIJ_CARGO_JOBS), test threads: 4 (RUST_TEST_THREADS)",
		);
		// The build and the test (one step, F186) both see the cap.
		expect(jobs(capped)).toEqual(["jobs build build=4 test=4", "jobs test build=4 test=4"]);

		const two = fixture();
		const set = await run(two, ["--", "build"], { PIJ_CARGO_JOBS: "2" });
		expect(set.stderr).toContain("cargo jobs: 2 (PIJ_CARGO_JOBS), test threads: 2");
		expect(jobs(two)).toEqual(["jobs build build=2 test=2"]);

		// A caller's own RUST_TEST_THREADS wins over the default test cap.
		const own = fixture();
		await run(own, ["--", "test"], { PIJ_CARGO_JOBS: "6", RUST_TEST_THREADS: "1" });
		expect(jobs(own)).toEqual(["jobs test build=6 test=1"]);
	});

	it("refuses a PIJ_CARGO_JOBS that is not a positive whole number, before the lock and any cargo", async () => {
		for (const bad of ["0", "four", "-2"]) {
			const f = fixture();
			const result = await run(f, ["--", "build"], { PIJ_CARGO_JOBS: bad });
			expect(result.code).toBe(2);
			expect(result.stderr).toContain("PIJ_CARGO_JOBS must be a positive whole number");
			expect(log(f)).toEqual([]);
			expect(existsSync(f.lock)).toBe(false);
		}
	});

	it("holds one lock for a --then batch, with the shared env, an owner line and fresh sources", async () => {
		const f = fixture();
		const lib = join(f.worktree, "crates", "alpha", "src", "lib.rs");
		utimesSync(lib, 1_000_000, 1_000_000);
		const result = await run(f, [
			"--",
			"build",
			"-p",
			"pij-core",
			"--then",
			"test",
			"-p",
			"pij-core",
		]);
		expect(result.code).toBe(0);
		const lines = log(f);
		// One cargo call per command (F186: no --no-run compile step).
		expect(lines.filter((line) => line.startsWith("start"))).toEqual([
			`start build target=${f.target} incremental=0`,
			`start test target=${f.target} incremental=0`,
		]);
		const owners = lines.filter((line) => line.startsWith("seat="));
		expect(owners).toHaveLength(2);
		expect(new Set(owners).size).toBe(1);
		expect(owners[0]).toMatch(
			new RegExp(
				`^seat=pij-test-seat pid=\\d+ worktree=${escapeRegExp(f.worktree)} started=\\d{4}-\\d\\d-\\d\\dT`,
			),
		);
		expect(statSync(lib).mtimeMs).toBeGreaterThan(1_000_000_000);
		expect(existsSync(f.lock)).toBe(false);
	});

	it("touches this tree's crate roots only after another tree, or a build it did not finish, wrote the target (F243)", async () => {
		const f = fixture();
		const lib = join(f.worktree, "crates", "alpha", "src", "lib.rs");
		const touched = async (from: Fixture, args = ["--", "build"]) => {
			utimesSync(lib, 1_000_000, 1_000_000);
			await run(from, args, { ARTIFACT: "1" });
			return statSync(lib).mtimeMs > 1_000_000_000;
		};
		// Nothing recorded yet: this tree's sources are made newer than any artifact.
		expect(await touched(f)).toBe(true);
		// This tree again, and nothing else built since: cargo's own mtimes hold.
		expect(await touched(f)).toBe(false);
		expect(await touched(f)).toBe(false);
		// Another worktree builds into the same target: this tree's next run touches.
		const other = join(f.root, "other");
		mkdirSync(join(other, "crates", "alpha", "src"), { recursive: true });
		writeFileSync(join(other, "crates", "alpha", "src", "lib.rs"), "\n");
		spawnSync("git", ["init", "-q", other], { env: gitEnv(HERMETIC_GIT) });
		await run({ ...f, worktree: other }, ["--", "build"], { ARTIFACT: "1" });
		expect(await touched(f)).toBe(true);
		expect(await touched(f)).toBe(false);
		// A bare cargo build wrote an artifact after the last finished run.
		const bare = join(f.target, "debug", "deps", "libbare.rlib");
		writeFileSync(bare, "x");
		const later = Date.now() / 1000 + 60;
		utimesSync(bare, later, later);
		expect(await touched(f)).toBe(true);
		rmSync(bare);
		// A failed run records nothing, so its artifacts count as another build.
		expect(await touched(f, ["--", "fail"])).toBe(false);
		expect(await touched(f)).toBe(true);
	});

	it("never writes the stamp through a link or into a directory planted at its path, and then always touches", async () => {
		const f = fixture();
		const lib = join(f.worktree, "crates", "alpha", "src", "lib.rs");
		const elsewhere = join(f.root, "elsewhere");
		mkdirSync(elsewhere);
		mkdirSync(f.target);
		symlinkSync(elsewhere, join(f.target, ".pij-shared-build-tree"));
		for (let i = 0; i < 2; i++) {
			utimesSync(lib, 1_000_000, 1_000_000);
			expect((await run(f, ["--", "build"], { ARTIFACT: "1" })).code).toBe(0);
			expect(statSync(lib).mtimeMs).toBeGreaterThan(1_000_000_000);
		}
		expect(readdirSync(elsewhere)).toEqual([]);
		expect(lstatSync(join(f.target, ".pij-shared-build-tree")).isSymbolicLink()).toBe(true);
		expect(
			readdirSync(f.target).filter((name) => name.startsWith(".pij-shared-build-tree.")),
		).toEqual([]);
	});

	it("touches after another tree's batch built and then failed, in any cargo layout (R297-001)", async () => {
		const f = fixture();
		const lib = join(f.worktree, "crates", "alpha", "src", "lib.rs");
		const other = join(f.root, "other");
		mkdirSync(join(other, "crates", "alpha", "src"), { recursive: true });
		writeFileSync(join(other, "crates", "alpha", "src", "lib.rs"), "\n");
		spawnSync("git", ["init", "-q", other], { env: gitEnv(HERMETIC_GIT) });
		const touchedAfter = async (env: NodeJS.ProcessEnv, from: Fixture, args: string[]) => {
			await run(f, ["--", "build"], { ARTIFACT: "1" });
			utimesSync(lib, 1_000_000, 1_000_000);
			await run(f, ["--", "build"], { ARTIFACT: "1" });
			expect(statSync(lib).mtimeMs).toBe(1_000_000_000);
			await run(from, args, { ARTIFACT: "1", ...env });
			await run(f, ["--", "build"]);
			return statSync(lib).mtimeMs > 1_000_000_000;
		};
		// termite's case: another tree's build succeeds into an explicit
		// --target layout, then a later command of the same batch fails.
		const triple = { ARTIFACT_AT: "aarch64-apple-darwin/debug/deps/libalpha.rlib" };
		expect(
			await touchedAfter(triple, { ...f, worktree: other }, ["--", "build", "--then", "fail"]),
		).toBe(true);
		// The same failed batch, whatever it wrote and wherever (here no deps file).
		const binary = { ARTIFACT_AT: "debug/pij-rs" };
		expect(
			await touchedAfter(binary, { ...f, worktree: other }, ["--", "build", "--then", "fail"]),
		).toBe(true);
		// A round-1 stamp (bare `<tree>`) that a failed batch left trusted and
		// newer than the other tree's artifacts (snail): each tree touches once
		// on adoption, then trusts its own finished stamp again.
		await run({ ...f, worktree: other }, ["--", "build", "--then", "fail"], {
			...triple,
			ARTIFACT: "1",
		});
		const legacy = join(f.target, ".pij-shared-build-tree");
		writeFileSync(legacy, `${f.worktree}\n`);
		const ahead = Date.now() / 1000 + 120;
		utimesSync(legacy, ahead, ahead);
		utimesSync(lib, 1_000_000, 1_000_000);
		await run(f, ["--", "build"]);
		expect(statSync(lib).mtimeMs).toBeGreaterThan(1_000_000_000);
		utimesSync(lib, 1_000_000, 1_000_000);
		await run(f, ["--", "build"]);
		expect(statSync(lib).mtimeMs).toBe(1_000_000_000);
		// Bare cargo outside any run, into a target triple's deps.
		utimesSync(lib, 1_000_000, 1_000_000);
		await run(f, ["--", "build"], { ARTIFACT: "1" });
		const bare = join(f.target, "aarch64-apple-darwin", "release", "deps", "libbare.rlib");
		mkdirSync(join(bare, ".."), { recursive: true });
		writeFileSync(bare, "x");
		const later = Date.now() / 1000 + 60;
		utimesSync(bare, later, later);
		utimesSync(lib, 1_000_000, 1_000_000);
		await run(f, ["--", "build"]);
		expect(statSync(lib).mtimeMs).toBeGreaterThan(1_000_000_000);
	});

	it("removes a stamp it cannot replace, so another tree's build never leaves an earlier one trusted (F246)", async () => {
		const f = fixture();
		const lib = join(f.worktree, "crates", "alpha", "src", "lib.rs");
		const other = join(f.root, "other");
		mkdirSync(join(other, "crates", "alpha", "src"), { recursive: true });
		writeFileSync(join(other, "crates", "alpha", "src", "lib.rs"), "\n");
		spawnSync("git", ["init", "-q", other], { env: gitEnv(HERMETIC_GIT) });
		const stamp = join(f.target, ".pij-shared-build-tree");
		const noMktemp = join(f.root, "no-mktemp");
		executable(noMktemp, "exit 1");
		// This tree finished here; then the other tree builds a binary outside
		// any deps (so no scan sees it) and can't write its stamps.
		expect((await run(f, ["--", "build"], { ARTIFACT: "1" })).code).toBe(0);
		const failed = await run({ ...f, worktree: other }, ["--", "build"], {
			ARTIFACT: "1",
			ARTIFACT_AT: "debug/pij-rs",
			PIJ_SHARED_BUILD_MKTEMP: noMktemp,
		});
		expect(failed.code).toBe(0);
		utimesSync(lib, 1_000_000, 1_000_000);
		await run(f, ["--", "build"]);
		expect(statSync(lib).mtimeMs).toBeGreaterThan(1_000_000_000);
		expect(failed.stderr).toContain(`could not write ${stamp}; removed it`);
		// A stamp that can be neither replaced nor removed refuses before cargo.
		const before = readFileSync(f.log, "utf8");
		chmodSync(f.target, 0o555);
		try {
			const refused = await run({ ...f, worktree: other }, ["--", "build"], {
				PIJ_SHARED_BUILD_MKTEMP: noMktemp,
			});
			expect(refused.code).toBe(7);
			expect(refused.stderr).toContain(`could not write or remove ${stamp}`);
		} finally {
			chmodSync(f.target, 0o755);
		}
		expect(readFileSync(f.log, "utf8")).toBe(before);
		expect(readFileSync(stamp, "utf8")).toBe(`finished ${f.worktree}\n`);
	});

	it("names the seat in the owner line from PIJ_SESSION_ID or whoami when PIJ_ID is unset, else the user", async () => {
		const f = fixture();
		const whoami = join(f.root, "fake-whoami");
		writeFileSync(
			whoami,
			'#!/bin/sh\n[ "$1 $2" = "whoami --json" ] && echo \'{"ok":true,"data":{"id":"pij-whoami-seat","proc":{"id":"x"}}}\'\n',
		);
		chmodSync(whoami, 0o755);
		const silent = join(f.root, "silent-whoami");
		writeFileSync(silent, "#!/bin/sh\nexit 1\n");
		chmodSync(silent, 0o755);
		const owner = async (env: NodeJS.ProcessEnv) => {
			writeFileSync(f.log, "");
			expect((await run(f, ["--", "build"], env)).code).toBe(0);
			return log(f)
				.find((line) => line.startsWith("seat="))
				?.split(" ")[0];
		};
		const unset = { PIJ_ID: undefined, PIJ_SESSION_ID: undefined };
		expect(await owner({ ...unset, PIJ_SESSION_ID: "pij-session-seat" })).toBe(
			"seat=pij-session-seat",
		);
		expect(await owner({ ...unset, PIJ_SHARED_BUILD_WHOAMI: whoami })).toBe("seat=pij-whoami-seat");
		expect(await owner({ ...unset, PIJ_SHARED_BUILD_WHOAMI: silent, USER: "someone" })).toBe(
			"seat=someone",
		);
	});

	it("runs every cargo command under nice 19 alone, as given, never in taskpolicy (F186)", async () => {
		const f = fixture();
		// A taskpolicy to find, on PATH and at the retired seam: nothing may wrap
		// cargo in it (Jordan's ruling of 2026-11-11 dropped background QoS).
		const taskpolicy = join(f.root, "bin", "taskpolicy");
		executable(taskpolicy, 'FAKE_TASKPOLICY="$1"; export FAKE_TASKPOLICY; shift; exec "$@"');
		const result = await run(
			f,
			[
				"--",
				"build",
				"--then",
				"test",
				"-p",
				"x",
				"--",
				"name",
				"--then",
				"test",
				"-p",
				"x",
				"--doc",
				"--",
				"name",
			],
			{ NICENESS: "1", PIJ_SHARED_BUILD_TASKPOLICY: taskpolicy },
		);
		// Nothing but the cap line (F126): no cargo refusal of `--doc --no-run`.
		expect(result.stderr).toBe(
			"shared-build: cargo jobs: 4 (PIJ_CARGO_JOBS), test threads: 4 (RUST_TEST_THREADS)\n",
		);
		expect(result.code).toBe(0);
		// One step per command: a test is no longer split into a --no-run compile
		// and a run (F63's split fell away with background QoS). Each runs at
		// max(19, the runner's niceness): 19 under bare `npm test` or `just test`,
		// 20 under an outer nice on a recipe that already nices (F220).
		const runner = Number(
			log(f)
				.find((line) => line.startsWith("parent-niceness="))
				?.slice("parent-niceness=".length),
		);
		const niceness = Math.max(19, runner);
		expect(log(f).filter((line) => line.startsWith("niceness="))).toEqual([
			`niceness=${niceness} taskpolicy=none args=build`,
			`niceness=${niceness} taskpolicy=none args=test -p x -- name`,
			`niceness=${niceness} taskpolicy=none args=test -p x --doc -- name`,
		]);
		expect(existsSync(f.lock)).toBe(false);
	});

	// R257-001: `just test` runs vitest under nice -n 19, so this script ran with a
	// niced parent and its own nice -n 19 stacked cargo to 20. Cargo ends at the
	// script's niceness or 19, whichever is higher: below 19 it is raised to 19,
	// and at 19 or above nothing is added. The test runner's own niceness (0 in
	// CI, 19 under `just test`) is why the script's is read, not assumed.
	it.each([
		[[5]],
		[[19]],
		[[19, 19]],
	] as const)("never stacks nice on a parent already niced by %j", async (parentNice) => {
		const f = fixture();
		const result = await start(f, ["--", "build"], { NICENESS: "1" }, undefined, parentNice).done;
		expect(result.code, result.stderr).toBe(0);
		const value = (prefix: string): number =>
			Number(
				log(f)
					.find((line) => line.startsWith(prefix))
					?.slice(prefix.length)
					.split(" ")[0],
			);
		const script = value("parent-niceness=");
		expect(script).toBeGreaterThanOrEqual(Math.min(...parentNice));
		expect(value("niceness=")).toBe(Math.max(19, script));
	});

	it("releases the lock when cargo fails and runs nothing after the failure", async () => {
		const f = fixture();
		const result = await run(f, ["--", "fail", "--then", "build"]);
		expect(result.code).toBe(7);
		expect(log(f).filter((line) => line.startsWith("start"))).toHaveLength(1);
		expect(existsSync(f.lock)).toBe(false);
	});

	for (const [signal, code] of [
		["SIGTERM", 143],
		["SIGINT", 130],
		["SIGHUP", 129],
		// Untrapped: bash dies of it, but runs its EXIT trap first (F48).
		["SIGUSR1", null],
	] as const) {
		it(`on ${signal}, stops cargo's whole process tree before another batch can enter`, async () => {
			const f = fixture();
			const first = start(f, ["--", "first"], { WORKER: "1" });
			await until(() => log(f).some((line) => line === "tick first"));
			expect(existsSync(f.lock)).toBe(true);
			first.child.kill(signal);
			const stopped = await first.done;
			expect(stopped.code).toBe(code);
			expect(existsSync(f.lock)).toBe(false);
			// The worker would tick for 5 s more if it had survived its cargo.
			const second = await run(f, ["--", "second"], { NAP: "1.5" });
			expect(second.code).toBe(0);
			const lines = log(f);
			const entered = lines.indexOf(`start second target=${f.target} incremental=0`);
			expect(entered).toBeGreaterThan(0);
			expect(lines.slice(entered).filter((line) => line.includes("first"))).toEqual([]);
			expect(lines).not.toContain("end first");
		});
	}

	// F281: bash can lose a signal that lands while it runs a command
	// substitution (the trap never runs, or bash dies of a raw SIGINT), so
	// nothing the script runs once its traps are set may use one.
	it("runs no command substitution once its signal traps can fire", () => {
		const text = readFileSync(SCRIPT, "utf8");
		const from = text.indexOf("\nseat=$(seat_id)\n");
		expect(from).toBeGreaterThan(0);
		const found = text
			.slice(from + "\nseat=$(seat_id)\n".length)
			.split("\n")
			.filter((line) => !/^\s*#/.test(line) && /\$\((?!\()/.test(line));
		expect(found).toEqual([]);
	});

	// F281 (N1): a signal can land between a job's fork and the line that
	// records it, or while the relays still block opening their FIFOs. Signals
	// sent from the FIFOs' creation through cargo's start sweep that window; a
	// relay or cargo left behind holds the run's stdout or stderr open, so its
	// `close` never comes. Real time on purpose: the race is between a real
	// bash process's forks and a real signal, which fake timers cannot drive.
	it("on a signal while a test run's relays start, leaves no relay, monitor or cargo behind", async () => {
		const f = fixture();
		const hung = join(f.root, "bin", "pij_core-0123abcd");
		executable(hung, 'echo $$ > "$HANG_PID"\n/bin/sleep 600');
		const fifo = join(f.lock, "act");
		for (const delay of [0, 1, 2, 3, 5, 8, 12, 16, 20, 25, 30, 40, 60]) {
			const run1 = start(f, ["--", "test"], { RUNNING: "1", HANG: hung });
			for (let i = 0; i < 10_000 && !existsSync(fifo); i++) {
				await new Promise((r) => setTimeout(r, 1));
			}
			await new Promise((r) => setTimeout(r, delay));
			run1.child.kill("SIGINT");
			const sent = Date.now();
			// Past the script's own KILL escalation, so this never gives up before it.
			const timeout = new Promise<"leaked">((r) =>
				setTimeout(() => r("leaked"), scaled(DRAIN_MS + 5_000)),
			);
			const stopped = await Promise.race([run1.done, timeout]);
			if (stopped === "leaked") {
				throw new Error(
					`after a SIGINT ${delay} ms past the FIFOs, a process kept the run's output open`,
				);
			}
			expect(stopped.code, `${delay} ms`).toBe(130);
			// A stop that took the KILL escalation lost its TERM (drain re-sends it).
			expect(Date.now() - sent, `${delay} ms: drained only by KILL`).toBeLessThan(DRAIN_MS);
			expect(existsSync(f.lock)).toBe(false);
		}
		if (existsSync(join(f.root, "hang.pid"))) {
			const hungPid = Number(readFileSync(join(f.root, "hang.pid"), "utf8"));
			expect(() => process.kill(hungPid, 0)).toThrow();
		}
	}, 120_000);

	// F281: bash 3.2 drops a TERM that lands on a job it has just forked (86
	// of 300 in a probe), which the race above reaches only rarely. A test
	// binary that drops its first TERM stands in for it, deterministically:
	// drain sends TERM again on its next tick, never waiting for the KILL.
	it("re-sends TERM to a group that dropped the first one, never waiting for the KILL (F281)", async () => {
		const f = fixture();
		const dropper = join(f.root, "bin", "pij_drop-0123abcd");
		executable(
			dropper,
			[
				"trap 'trap - TERM' TERM",
				'echo $$ > "$HANG_PID"',
				"while :; do /bin/sleep 0.05; done",
			].join("\n"),
		);
		const run1 = start(f, ["--", "test"], { RUNNING: "1", HANG: dropper });
		await until(() => existsSync(join(f.root, "hang.pid")));
		const dropperPid = Number(readFileSync(join(f.root, "hang.pid"), "utf8"));
		const sent = Date.now();
		run1.child.kill("SIGTERM");
		expect((await run1.done).code).toBe(143);
		expect(Date.now() - sent, "drained only by KILL").toBeLessThan(DRAIN_MS);
		expect(() => process.kill(dropperPid, 0)).toThrow();
		expect(existsSync(f.lock)).toBe(false);
	});

	// B350-R1-01 (rule 6): mocked signals. Fixture 100 records its job's
	// group 200 and exits; 200 is still stopped after (ours, recorded), then
	// goes, then its number is reused while fixture 300 keeps teardown going:
	// the reused 200 is never signalled.
	it("teardown retires a group at its first absence and never signals its reused number", async () => {
		let tick = 0;
		const live = (group: number) =>
			group === 100 ? tick < 1 : group === 200 ? tick < 2 || tick >= 3 : tick < 5;
		const signalled: [number, number][] = [];
		const io: GroupSignals = {
			groupsOf: (leaders) => leaders.flatMap((l) => (l === 100 ? [100, 200] : [l])),
			alive: live,
			signal: (group) => {
				signalled.push([tick, group]);
			},
			now: () => tick,
			tick: async () => {
				tick++;
			},
		};
		const left = await stopGroups(() => [100, 300].filter((l) => live(l)), io);
		expect(left).toEqual([]);
		expect(signalled.filter(([, g]) => g === 200)).toEqual([
			[0, 200],
			[1, 200],
		]);
		expect(signalled.filter(([t]) => t >= 3).map(([, g]) => g)).toEqual([300, 300]);
	});

	// F281: a fixture a failed or timed-out test left running (lane A, three
	// scripts alive for 3 h after a vitest run) is stopped at teardown by its
	// own process groups, its jobs' groups included, and teardown fails on any
	// group still alive.
	it("stops every fixture still running at teardown, its jobs' process groups too", async () => {
		const f = fixture();
		const hung = join(f.root, "bin", "pij_left-0123abcd");
		executable(hung, 'echo $$ > "$HANG_PID"\n/bin/sleep 600');
		const left = start(f, ["--", "test"], { RUNNING: "1", HANG: hung });
		await until(() => existsSync(join(f.root, "hang.pid")));
		const hungPid = Number(readFileSync(join(f.root, "hang.pid"), "utf8"));
		expect(await stopFixtures()).toEqual([]);
		expect(() => process.kill(hungPid, 0)).toThrow();
		expect((await left.done).code).toBe(143);
		expect(existsSync(f.lock)).toBe(false);
	});

	it("refuses under the disk floor before the lock, and releases if the floor is crossed while holding", async () => {
		const f = fixture();
		writeFileSync(f.free, String(10 * GIB_KIB));
		const before = await run(f, ["--", "build"]);
		expect(before.code).toBe(3);
		expect(before.stderr).toMatch(
			/disk floor: 10\.00 GiB free .* below PIJ_DISK_FLOOR_GB=25; no cargo run/,
		);
		expect(log(f)).toEqual([]);
		expect(existsSync(f.lock)).toBe(false);

		writeFileSync(f.free, String(40 * GIB_KIB));
		const during = await run(f, ["--", "drop", "--then", "build"]);
		expect(during.code).toBe(3);
		expect(log(f).filter((line) => line.startsWith("start"))).toEqual([
			`start drop target=${f.target} incremental=0`,
		]);
		expect(existsSync(f.lock)).toBe(false);
	});

	it("never overlaps two concurrent batches: the second waits for the first to release", async () => {
		const f = fixture();
		const first = start(f, ["--", "first"], { NAP: "2" });
		await until(() => log(f).some((line) => line.startsWith("start first")));
		const second = start(f, ["--", "second"], { NAP: "1" });
		const [a, b] = await Promise.all([first.done, second.done]);
		expect([a.code, b.code]).toEqual([0, 0]);
		expect(
			log(f)
				.filter((line) => /^(start|end) /.test(line))
				.map((line) => line.split(" ").slice(0, 2).join(" ")),
		).toEqual(["start first", "end first", "start second", "end second"]);
		expect(b.stderr).toContain(`waiting for ${f.lock}, held by: seat=pij-test-seat`);
		expect(existsSync(f.lock)).toBe(false);
	});

	it("finds nice19.sh and copies out a release after probing a live lock owner", async () => {
		const f = fixture();
		mkdirSync(f.lock);
		writeFileSync(join(f.lock, "owner"), `seat=pij-other pid=${process.pid}\n`);
		const artifact = "release/pij-rs";
		const dest = join(f.root, "copy");
		const waiter = start(f, ["--copy-out", artifact, dest, "--", "build", "--release"], {
			ARTIFACT: "1",
			ARTIFACT_AT: artifact,
		});
		await until(() => waiter.stderr().includes(`held by: seat=pij-other pid=${process.pid}`));
		rmSync(f.lock, { recursive: true });
		const result = await waiter.done;
		expect(result.code, result.stderr).toBe(0);
		expect(readFileSync(dest)).toEqual(readFileSync(join(f.target, artifact)));
		expect(existsSync(f.lock)).toBe(false);
	});

	it("gives up by name after --timeout and leaves a live owner's lock alone", async () => {
		const f = fixture();
		mkdirSync(f.lock);
		writeFileSync(
			join(f.lock, "owner"),
			`seat=pij-other pid=${process.pid} worktree=/elsewhere started=now\n`,
		);
		const result = await run(f, ["--timeout", "2s", "--", "build"]);
		expect(result.code).toBe(4);
		expect(result.stderr).toContain("gave up after --timeout 2s");
		expect(log(f)).toEqual([]);
		expect(existsSync(join(f.lock, "owner"))).toBe(true);
	});

	it("stops a `cargo test` past its limit by name, in its own process group only, and releases the lock (F273)", async () => {
		const f = fixture();
		// The hung test binary, and a bystander running the same file outside
		// the run's group: only the run's own group is ever stopped.
		const hung = join(f.root, "bin", "pij_rs-0123abcd");
		executable(hung, 'echo $$ > "$HANG_PID"\n/bin/sleep 600');
		const bystander = track(
			spawn(hung, [], {
				detached: true,
				stdio: "ignore",
				env: { ...f.env, HANG_PID: join(f.root, "bystander.pid") },
			}),
		);
		const started = Date.now();
		const result = await run(f, ["--", "test", "--then", "build"], {
			HANG: hung,
			PIJ_SHARED_BUILD_TEST_LIMIT: "1s",
			PIJ_TEST_TIME_SCALE: "2",
		});
		expect(result.code).toBe(8);
		expect(result.stderr).toContain(
			"cargo test ran past its test limit of 2s (PIJ_SHARED_BUILD_TEST_LIMIT=1s, PIJ_TEST_TIME_SCALE=2)",
		);
		expect(result.stderr).toContain("pij_rs-0123abcd");
		expect(result.stderr).toContain("/bin/sleep 600");
		expect(result.stderr).toContain("stopping that process group, and only it");
		expect(Date.now() - started).toBeLessThan(15_000);
		expect(existsSync(f.lock)).toBe(false);
		expect(log(f).filter((line) => line.startsWith("start"))).toEqual([
			`start test target=${f.target} incremental=0`,
		]);
		const hungPid = Number(readFileSync(join(f.root, "hang.pid"), "utf8"));
		expect(() => process.kill(hungPid, 0)).toThrow();
		const bystanderPid = bystander.pid;
		if (bystanderPid === undefined) throw new Error("the bystander never started");
		expect(() => process.kill(bystanderPid, 0)).not.toThrow();
		// Its own group (detached): the bystander and its sleep, nothing else.
		process.kill(-bystanderPid, "SIGKILL");
	});

	it("limits only `cargo test`, never past a finished run, and refuses a malformed limit before the lock (F273)", async () => {
		const f = fixture();
		// Started 0.15 s before a wall-clock second, a run that closes its
		// output 0.3 s in crosses a tick of bash's $SECONDS: a 1 s limit fell
		// there, with cargo still ending (F273's CI flake). It never falls early.
		await new Promise((r) => setTimeout(r, 1_850 - (Date.now() % 1_000)));
		const quick = await run(f, ["--", "test", "--then", "build"], {
			PIJ_SHARED_BUILD_TEST_LIMIT: "1s",
			CLOSE: "0.3",
		});
		expect(quick.code).toBe(0);
		expect(quick.stderr).not.toContain("ran past");
		const slowBuild = await run(f, ["--", "build"], {
			PIJ_SHARED_BUILD_TEST_LIMIT: "1s",
			NAP: "1.5",
		});
		expect(slowBuild.code).toBe(0);
		const none = await run(f, ["--", "test"], { PIJ_SHARED_BUILD_TEST_LIMIT: "0", NAP: "1.5" });
		expect(none.code).toBe(0);
		// F281 (N6): a failing test run, through the relays (the default
		// limits), exits with cargo's own status and runs nothing after it.
		const builds = () => log(f).filter((line) => line.startsWith("start build")).length;
		const buildsBefore = builds();
		const failed = await run(f, ["--", "test", "--then", "build"], {
			RUNNING: "1",
			TEST_STATUS: "101",
		});
		expect(failed.code).toBe(101);
		expect(failed.stdout).toBe("test alpha::first ... ok\n");
		expect(builds()).toBe(buildsBefore);
		// F281 (N2, rule 5): the relays and the monitor are the script's own
		// subshells, so the script itself runs at max(19, the caller's)
		// before they fork, never at a lower caller's niceness.
		const niced = await start(f, ["--", "test"], { NICENESS: "1", RUNNING: "1" }, undefined, [5])
			.done;
		expect(niced.code, niced.stderr).toBe(0);
		const script = log(f)
			.filter((line) => line.startsWith("parent-niceness="))
			.at(-1);
		expect(Number(script?.slice("parent-niceness=".length))).toBeGreaterThanOrEqual(19);
		for (const [name, value] of [
			["PIJ_SHARED_BUILD_TEST_LIMIT", "soon"],
			["PIJ_SHARED_BUILD_FILTERED_TEST_LIMIT", "3x"],
			["PIJ_SHARED_BUILD_TEST_IDLE", "-1"],
			["PIJ_TEST_TIME_SCALE", "0.5"],
		]) {
			const before = log(f).length;
			const bad = await run(f, ["--", "test"], { [name]: value });
			expect(bad.code).toBe(2);
			expect(bad.stderr).toContain(name);
			expect(log(f)).toHaveLength(before);
			expect(existsSync(f.lock)).toBe(false);
		}
	});

	it("stops a test run that writes nothing for its idle limit, whatever the test limit, naming the limit and the last test line (F281)", async () => {
		const f = fixture();
		const hung = join(f.root, "bin", "pij_daemon-0123abcd");
		executable(hung, 'echo $$ > "$HANG_PID"\n/bin/sleep 600');
		const started = Date.now();
		// A quiet compile (1.5 s, longer than the idle limit) before the first
		// test binary does not count; the binary's silence after it does.
		const result = await run(f, ["--", "test"], {
			NAP: "1.5",
			RUNNING: "1",
			HANG: hung,
			PIJ_SHARED_BUILD_TEST_LIMIT: "0",
			PIJ_SHARED_BUILD_TEST_IDLE: "1s",
		});
		expect(result.code).toBe(8);
		expect(result.stderr).toContain(
			"cargo test wrote nothing for 1s, its idle limit (PIJ_SHARED_BUILD_TEST_IDLE=1s, PIJ_TEST_TIME_SCALE=1); last full test line: test alpha::first ... ok (libtest ends a test's line only when the test ends);",
		);
		expect(result.stderr).toContain("pij_daemon-0123abcd");
		// The output itself reached its own stream, unchanged.
		expect(result.stdout).toBe("test alpha::first ... ok\n");
		expect(result.stderr).toContain(
			"     Running unittests src/lib.rs (target/debug/deps/alpha-0123)\n",
		);
		expect(Date.now() - started).toBeGreaterThan(2_000);
		expect(Date.now() - started).toBeLessThan(15_000);
		expect(existsSync(f.lock)).toBe(false);
		const hungPid = Number(readFileSync(join(f.root, "hang.pid"), "utf8"));
		expect(() => process.kill(hungPid, 0)).toThrow();
		// F281 (N5): -v prints each compile as `Running \`rustc …\``, which is
		// not a test binary: a quiet compile after one still does not count.
		const idle = { PIJ_SHARED_BUILD_TEST_LIMIT: "0", PIJ_SHARED_BUILD_TEST_IDLE: "1s" };
		const verboseCompile = await run(f, ["--", "test", "-v"], { ...idle, VERBOSE: "1", NAP: "3" });
		expect(verboseCompile.code, verboseCompile.stderr).toBe(0);
		// Under -v the test binary's own line is its command line; libtest's
		// `running N tests` arms the clocks instead.
		const verboseBinary = await run(f, ["--", "test", "-v"], {
			...idle,
			VERBOSE: "1",
			RUNNING: "verbose",
			HANG: hung,
		});
		expect(verboseBinary.code).toBe(8);
		expect(verboseBinary.stderr).toContain("cargo test -v wrote nothing for 1s, its idle limit");
		// F281 (N4): a serial run's unfinished `test b_hangs ... ` is copied
		// once, and nothing is copied again after the stop.
		const partial = await run(f, ["--", "test"], {
			...idle,
			RUNNING: "1",
			PARTIAL: "1",
			HANG: hung,
		});
		expect(partial.code).toBe(8);
		expect(partial.stdout).toBe("test alpha::first ... ok\ntest b_hangs ... \n");
	});

	it("gives a run with a test name filter its filtered-run limit, and no other run, unless the test limit is set (F281)", async () => {
		const f = fixture();
		// A test binary that runs 3 s, past a 1 s filtered-run limit (which
		// falls 1 to 2 s in: never early on a whole-second clock), then ends.
		const slow = join(f.root, "bin", "pij_store-0123abcd");
		executable(slow, "/bin/sleep 3");
		const env = {
			RUNNING: "1",
			HANG: slow,
			PIJ_SHARED_BUILD_FILTERED_TEST_LIMIT: "1s",
			PIJ_SHARED_BUILD_TEST_IDLE: "0",
		};
		for (const filtered of [
			["test", "-p", "alpha", "first"],
			["test", "--lib", "--", "--exact", "alpha::first"],
			["test", "-p", "alpha", "--", "--skip", "x", "first"],
		]) {
			const result = await run(f, ["--", ...filtered], env);
			expect(result.code, filtered.join(" ")).toBe(8);
			expect(result.stderr).toContain(
				`cargo ${filtered.join(" ")} ran past its filtered-run limit of 1s after its first test binary started (a test name filter; PIJ_SHARED_BUILD_FILTERED_TEST_LIMIT=1s, PIJ_TEST_TIME_SCALE=1); last full test line: test alpha::first ... ok (`,
			);
		}
		for (const whole of [
			["test", "-p", "alpha", "--test", "integration", "--features", "x"],
			["test", "--workspace", "--", "--skip", "first", "--test-threads", "1", "--nocapture"],
		]) {
			const result = await run(f, ["--", ...whole], env);
			expect(result.code, whole.join(" ")).toBe(0);
		}
		const explicit = await run(f, ["--", "test", "-p", "alpha", "first"], {
			...env,
			PIJ_SHARED_BUILD_TEST_LIMIT: "30s",
		});
		expect(explicit.code).toBe(0);
	});

	it("takes one lock for a symlink and its real directory, and builds into the physical path", async () => {
		const f = fixture();
		mkdirSync(f.target);
		const alias = join(f.root, "alias");
		symlinkSync(f.target, alias);
		const first = start(f, ["--", "first"], { NAP: "2" });
		await until(() => log(f).some((line) => line.startsWith("start first")));
		const second = await run(f, ["--", "second"], { PIJ_SHARED_TARGET: alias, NAP: "0.2" });
		expect((await first.done).code).toBe(0);
		expect(second.code).toBe(0);
		expect(second.stderr).toContain(`waiting for ${f.lock}`);
		expect(log(f).filter((line) => /^(start|end) /.test(line))).toEqual([
			`start first target=${f.target} incremental=0`,
			"end first",
			`start second target=${f.target} incremental=0`,
			"end second",
		]);
		const later = join(f.target, "not-yet", "built");
		const missing = await run(f, ["--", "third"], {
			PIJ_SHARED_TARGET: join(alias, "not-yet", "built"),
		});
		expect(missing.code).toBe(0);
		expect(log(f)).toContain(`start third target=${later} incremental=0`);
		expect(existsSync(`${later}.lock`)).toBe(false);
	});

	it("takes one lock for `target/` and `target` while the target does not exist yet", async () => {
		const f = fixture();
		expect(existsSync(f.target)).toBe(false);
		const first = start(f, ["--", "first"], { PIJ_SHARED_TARGET: `${f.target}/`, NAP: "2" });
		await until(() => log(f).some((line) => line.startsWith("start first")));
		const second = await run(f, ["--", "second"], { PIJ_SHARED_TARGET: f.target, NAP: "0.2" });
		expect((await first.done).code).toBe(0);
		expect(second.code).toBe(0);
		expect(second.stderr).toContain(`waiting for ${f.lock}`);
		expect(log(f).filter((line) => /^(start|end) /.test(line))).toEqual([
			`start first target=${f.target} incremental=0`,
			"end first",
			`start second target=${f.target} incremental=0`,
			"end second",
		]);
		expect(existsSync(join(f.target, ".lock"))).toBe(false);
	});

	it("under a permissive umask (002) the lock is private: 0700 while held", async () => {
		const f = fixture();
		const held = start(f, ["--", "first"], { NAP: "1.5" }, "002");
		await until(() => log(f).some((line) => line.startsWith("start first")));
		expect(statSync(f.lock).mode & 0o777).toBe(0o700);
		expect((await held.done).code).toBe(0);
		expect(existsSync(f.lock)).toBe(false);
	});

	it("refuses an owner path planted after the lock is made, and never follows it", async () => {
		const f = fixture();
		const victim = join(f.root, "victim");
		writeFileSync(victim, "keep\n");
		const plant = join(f.root, "planting-mkdir");
		executable(
			plant,
			[
				'/bin/mkdir "$@" || exit $?',
				"for last; do :; done",
				`ln -s "${victim}" "$last/owner"`,
			].join("\n"),
		);
		const result = await start(f, ["--", "build"], { PIJ_SHARED_BUILD_MKDIR: plant }, "002").done;
		expect(result.code).toBe(2);
		expect(result.stderr).toContain(`something already sits at ${f.lock}/owner; no cargo run`);
		expect(readFileSync(victim, "utf8")).toBe("keep\n");
		expect(lstatSync(victim).isFile()).toBe(true);
		expect(log(f)).toEqual([]);
		expect(existsSync(f.lock)).toBe(false);
	});

	it("reports a dead owner's lock as stale with the clear command, and never clears it", async () => {
		const f = fixture();
		const gone = spawnSync("sh", ["-c", "echo $$"]).stdout.toString().trim();
		mkdirSync(f.lock);
		writeFileSync(
			join(f.lock, "owner"),
			`seat=pij-gone pid=${gone} worktree=/elsewhere started=then\n`,
		);
		const result = await run(f, ["--", "build"]);
		expect(result.code).toBe(5);
		expect(result.stderr).toContain(
			`stale lock ${f.lock}: its owner is gone (seat=pij-gone pid=${gone}`,
		);
		expect(result.stderr).toContain(`clear it with: rm -rf '${f.lock}'`);
		expect(log(f)).toEqual([]);
		expect(existsSync(join(f.lock, "owner"))).toBe(true);
	});

	// F226, R271-001: the deploy build installs the bytes it built, so the copy
	// is taken before the lock lets another tree build into the target.
	it("copies an artifact out only after every command succeeded, then releases", async () => {
		const f = fixture();
		mkdirSync(join(f.target, "release"), { recursive: true });
		writeFileSync(join(f.target, "release", "pij-rs"), "built\n");
		const dest = join(f.root, "copy");
		const ok = await run(f, ["--copy-out", "release/pij-rs", dest, "--", "build"]);
		expect(ok.code, ok.stderr).toBe(0);
		expect(readFileSync(dest, "utf8")).toBe("built\n");
		expect(existsSync(f.lock)).toBe(false);
		const again = await run(f, ["--copy-out", "release/pij-rs", dest, "--", "build"]);
		expect(again.code, "an existing destination is never overwritten").toBe(6);
		expect(existsSync(f.lock)).toBe(false);
		const never = join(f.root, "never");
		const failed = await run(f, ["--copy-out", "release/pij-rs", never, "--", "fail"]);
		expect(failed.code).toBe(7);
		expect(existsSync(never), "a failed build copies nothing").toBe(false);
	});
});
