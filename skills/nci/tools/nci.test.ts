import { spawnSync } from "node:child_process";
import {
	chmodSync,
	cpSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	rmSync,
	symlinkSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join, resolve } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

const NCI = resolve(import.meta.dirname, "nci.mjs");

interface Doc {
	sections: Array<{ name: string; value: unknown }>;
}
type Row = Record<string, unknown>;

let repo = "";
let run = "";
let path = "";

beforeEach(() => {
	repo = mkdtempSync(join(tmpdir(), "nci-"));
	run = join(repo, "face");
	// CI has no ddocs; the gate under test is nci's own, so a stand-in that always agrees will do.
	const bin = join(repo, "bin");
	mkdirSync(bin);
	writeFileSync(join(bin, "ddocs"), "#!/bin/sh\nexit 0\n");
	chmodSync(join(bin, "ddocs"), 0o755);
	// No seat in these tests has a session, and this machine's own must not be asked.
	stub("pij", "exit 1");
	// The nci this machine has installed, as a run's own copy looks for it.
	mkdirSync(join(repo, ".agents/skills"), { recursive: true });
	symlinkSync(resolve(import.meta.dirname, ".."), join(repo, ".agents/skills/nci"));
	path = [bin, process.env.PATH ?? ""].join(delimiter);
	git("init", "-q");
	git(
		"-c",
		"user.name=t",
		"-c",
		"user.email=t@example.com",
		"commit",
		"-q",
		"--allow-empty",
		"-m",
		"start",
	);
});

afterEach(() => rmSync(repo, { recursive: true, force: true }));

/** Puts a stand-in for a program first on the PATH. */
function stub(name: string, script: string): void {
	writeFileSync(join(repo, "bin", name), `#!/bin/sh\n${script}\n`);
	chmodSync(join(repo, "bin", name), 0o755);
}

function git(...args: string[]): string {
	return spawnSync("git", args, { cwd: repo, encoding: "utf8" }).stdout.trim();
}

function nci(...args: string[]): { code: number | null; text: string } {
	const result = spawnSync(process.execPath, [NCI, ...args], {
		cwd: repo,
		encoding: "utf8",
		env: { ...process.env, PATH: path, HOME: repo },
	});
	return { code: result.status, text: result.stdout + result.stderr };
}

function edit(generation: string, change: (section: (name: string) => unknown) => void): void {
	const file = join(run, "generations", generation, "generation.dd.json");
	const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
	change((name) => doc.sections.find((entry) => entry.name === name)?.value);
	writeFileSync(file, JSON.stringify(doc));
}

function review(generation: string, as: string, pass = 1, verdict = "accept"): void {
	edit(generation, (section) => {
		(section("reviews") as Row[]).push({
			id: `rv-${as}-${pass}-${verdict}`,
			as,
			seat: as.startsWith("g") ? `maker-${as}` : `seat-of-${as}`,
			pass,
			verdict,
			work: "closer",
			instructions: "none",
		});
	});
}

function fill(generation: string, reviewers: string[]): void {
	writeFileSync(join(run, "generations", generation, "front.png"), "");
	const report = join(run, "report.md");
	writeFileSync(
		report,
		readFileSync(report, "utf8").replace(
			"## Good ideas",
			`### A flat cheek (${generation}, pass 1; guess)\n- **Why:** no bone\n\n## Good ideas`,
		),
	);
	edit(generation, (section) => {
		Object.assign(section("start_from") as Row, { kind: "git", ref: "HEAD", why: "best" });
		Object.assign(section("work") as Row, {
			focus: "jaw",
			focus_from: "previous",
			did: "softened it",
			against_best: "better",
			done: "no",
			where: "side view",
			commit: "HEAD",
		});
		Object.assign(section("experience") as Row, {
			helped: "views",
			slowed: "none",
			wished: "none",
			gift: "a faster preview",
			next: "the ears",
			handover: "the jaw is new",
		});
		(section("inherited") as Row[]).push({
			id: "in-1",
			from: "seat-0",
			what: "the preview command",
			result: "helped",
			note: "saved a build",
		});
		(section("steps") as Row[]).push({
			id: "st-1",
			pass: 1,
			what: "jaw",
			kind: "make",
			minutes: 0.1,
			at: new Date().toISOString(),
		});
		(section("artefacts") as Row[]).push({ id: "ar-1", path: "front.png", what: "front" });
		(section("instruction_changes") as Row[]).push({
			id: "ic-1",
			action: "none",
			what: "none",
			why: "all used",
			by: "maker",
			outcome: "applied",
		});
		for (const check of section("checks") as Row[]) check.state = "checked";
	});
	for (const as of reviewers) review(generation, as);
}

/** Opens a generation after the first, with the slowdown named and left for now. */
function openNext(
	seat: string,
	slowest = `thing before ${seat}`,
): { code: number | null; text: string } {
	return nci("open", run, "--seat", seat, "--slowest", slowest, "--costs", "4m", "--leave", "rare");
}

function runGeneration(name: string, reviewers: string[]): void {
	expect(openNext(`maker-${name}`).code).toBe(0);
	fill(name, reviewers);
	expect(nci("close", run).text).toContain(`${name} closed`);
}

describe("nci", () => {
	it("keeps a run named without a path in nci/, with its films out of git and its tools in", () => {
		nci("init", "walk", "--goal", "x");
		const dir = join(repo, "nci/walk");
		expect(nci("open", "walk", "--seat", "a").text).toContain(join(dir, "generations/g001"));
		writeFileSync(join(dir, "generations/g001/ride.mp4"), "");
		writeFileSync(join(dir, "tools/look.py"), "");
		const seen = git("status", "--porcelain", "-uall");
		expect(seen).toContain("nci/walk/tools/look.py");
		expect(seen).not.toContain("ride.mp4");
	});

	it("warns at the start about makers it can't measure, and only about those", () => {
		const makers = ["--maker", "claude:opus", "--maker", "copilot:x"];
		expect(nci("init", "walk", "--goal", "x", ...makers).text).toContain(
			"can't measure seats on copilot;",
		);
		const measured = nci("init", "jaw", "--goal", "x", "--maker", "claude", "--maker", "codex");
		expect(measured.text).not.toContain("WARNING");
	});

	it("never takes an ordinary folder of the same name for the run", () => {
		mkdirSync(join(repo, "walk"));
		nci("init", "walk", "--goal", "x");
		expect(existsSync(join(repo, "walk/run.dd.json"))).toBe(false);
		expect(existsSync(join(repo, "nci/walk/run.dd.json"))).toBe(true);
	});

	it("keeps the last N makers as reviewers and names the one to close", () => {
		nci("init", run, "--goal", "like the picture", "--previous", "2");
		runGeneration("g001", ["seat-0"]);
		runGeneration("g002", ["g001", "seat-0"]);
		expect(openNext("c").text).toContain("reviewers: g001, g002, seat-0");
		fill("g003", ["g002", "seat-0"]);
		expect(nci("close", run).text).toContain("no review of pass 1 from g001");
		review("g003", "g001");
		expect(nci("close", run).text).toContain("no longer needed for review: maker-g001 (g001)");
		expect(openNext("d").text).toContain("reviewers: g002, g003, seat-0");
		expect(git("tag")).toContain("nci/face/g003");
	});

	it("refuses to close while anything required is empty, and leaves it open", () => {
		nci("init", run, "--goal", "like the picture");
		nci("open", run, "--seat", "a");
		const refused = nci("close", run);
		expect(refused.code).toBe(1);
		expect(refused.text).toContain("steps is empty");
		expect(refused.text).toContain("experience/slowed is not filled in");
		expect(refused.text).toContain("check ck-0001 is unchecked");
		expect(nci("open", run, "--seat", "b").text).toContain("g001 is still open");
	});

	it("needs a second look after a reviewer asks for changes, and refuses self-review", () => {
		nci("init", run, "--goal", "like the picture");
		nci("open", run, "--seat", "a");
		fill("g001", []);
		review("g001", "seat-0", 1, "changes");
		expect(nci("close", run).text).toContain("seat-0 has not accepted (changes)");
		review("g001", "seat-0");
		edit("g001", (section) => {
			(section("meta") as Row).seat = "seat-of-seat-0";
		});
		expect(nci("close", run).text).toContain("is by the seat that did the work");
	});

	it("trusts only the seat that made a generation to review as it, and the latest word counts", () => {
		nci("init", run, "--goal", "like the picture");
		runGeneration("g001", ["seat-0"]);
		openNext("b");
		fill("g002", ["g001", "seat-0"]);
		edit("g002", (section) => {
			Object.assign((section("reviews") as Row[])[0] ?? {}, { seat: "someone" });
			(section("artefacts") as Row[]).push({ id: "ar-2", path: "lost.png", what: "side" });
			(section("work") as Row).commit = "nope";
		});
		review("g002", "seat-0", 1, "changes");
		const refused = nci("close", run).text;
		expect(refused).toContain("g001 is maker-g001, but that review is by someone");
		expect(refused).toContain("seat-0 has not accepted (changes)");
		expect(refused).toContain("lost.png");
		expect(refused).toContain('"nope" is not a commit here');
	});

	it("refuses a run name that could not be tagged, or is already used", () => {
		expect(nci("init", join(repo, "my face"), "--goal", "x").text).toContain(
			"can't be used in a git tag",
		);
		git("tag", "nci/face/g001");
		expect(nci("init", run, "--goal", "x").text).toContain("already has tags");
	});

	it("refuses to close with much of the time unrecorded", () => {
		nci("init", run, "--goal", "like the picture");
		nci("open", run, "--seat", "a");
		fill("g001", ["seat-0"]);
		edit("g001", (section) => {
			(section("meta") as Row).started = new Date(Date.now() - 20 * 60_000).toISOString();
		});
		expect(nci("close", run).text).toMatch(/19\.9\d* of 20(\.\d+)? minutes are not in steps/);
		expect(nci("lap", run, "--kind", "wait", "--what", "queue").code).toBe(0);
	});

	it("warns when building dwarfs the work, and reviews each extra pass up to the limit", () => {
		nci("init", run, "--goal", "like the picture", "--passes", "2");
		nci("open", run, "--seat", "a");
		fill("g001", []);
		edit("g001", (section) => {
			(section("steps") as Row[]).push({
				id: "st-2",
				pass: 1,
				what: "game",
				kind: "build",
				minutes: 20,
				at: "2027-01-01",
			});
		});
		expect(nci("status", run).text).toContain(
			"inherited: 1 helped, 0 unused, 0 hurt; gift: a faster preview",
		);
		expect(nci("status", run).text).toContain("WARNING: 0.1m hands-on against 20m");
		const pass = () => nci("pass", run, "--todo", "the ears");
		expect(pass().text).toContain("nobody has reviewed pass 1 of g001");
		review("g001", "seat-0");
		expect(nci("pass", run).text).toContain("nothing to name means it is done");
		expect(pass().code).toBe(0);
		expect(nci("close", run).text).toContain("no review of pass 2 from seat-0");
		expect(pass().text).toContain("has used its 2 passes");
		review("g001", "seat-0", 2);
		expect(nci("close", run).text).toContain("g001 closed");
		edit("g001", (section) => {
			expect(section("passes")).toMatchObject([
				{ n: 1, reviewed: expect.any(String) },
				{ n: 2, todo: "the ears", reviewed: expect.any(String) },
			]);
		});
	});

	it("checks what a form says against the files, the page and the report", () => {
		nci("init", run, "--goal", "x");
		nci("open", run, "--seat", "a");
		fill("g001", ["seat-0"]);
		const report = join(run, "report.md");
		const good = readFileSync(report, "utf8");
		writeFileSync(
			report,
			good.replace("### A flat cheek (g001", "![x](gone.jpg)\n### A flat cheek (g0011"),
		);
		edit("g001", (section) => {
			(section("tools_made") as Row[]).push({
				id: "tm-1",
				path: "tools/no.py",
				what: "x",
				run: "x",
			});
			Object.assign((section("instruction_changes") as Row[])[0] ?? {}, { action: "add" });
		});
		const refused = nci("close", run).text;
		expect(refused).toContain("tool tm-1 is missing: tools/no.py");
		expect(refused).toContain("picture that is missing: gone.jpg");
		expect(refused).toContain("report.md has no entry from g001");
		expect(refused).toContain("instructions.md hasn't changed");

		writeFileSync(report, good);
		writeFileSync(join(run, "tools/no.py"), "# count-use");
		writeFileSync(join(run, "instructions.md"), "sink the foot");
		expect(nci("close", run).text).toContain("g001 closed");
	});

	it("finishes a run only when it is closed, committed and written up, and can go on afterwards", () => {
		nci("init", run, "--goal", "x");
		nci("open", run, "--seat", "maker-g001");
		const early = nci("finish", run, "--why", "budget").text;
		expect(early).toContain("the budget isn't used up");
		expect(early).toContain("g001 is still open");
		expect(early).toContain('report.md says nothing under "The short version"');
		expect(early).toContain("give --look");
		expect(early).toContain("not committed yet");

		fill("g001", ["seat-0"]);
		expect(nci("close", run).text).toContain("g001 closed");
		const report = join(run, "report.md");
		writeFileSync(report, readFileSync(report, "utf8").replace(/^## .*$/gm, "$&\nNone."));
		const finish = () =>
			nci("finish", run, "--why", "done", "--look", "holds", "--judge", "the jaw");
		expect(finish().text).toContain("not committed yet");
		git("add", "face");
		git("-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qm", "run");
		const done = finish();
		expect(done.code).toBe(0);
		expect(done.text).toContain("close these seats: maker-g001");
		expect(nci("status", run).text).toContain("finished (done); still to judge: the jaw");
		openNext("b");
		expect(nci("status", run).text).not.toContain("finished (done)");
	});

	it("makes a page from the forms and telemetry.json, and never shows a missing number as zero", () => {
		nci("init", run, "--goal", "a <b>jaw</b>");
		nci("open", run, "--seat", "maker-g001");
		fill("g001", []);
		edit("g001", (section) => {
			(section("tools_made") as Row[]).push({
				id: "tm-1",
				path: "tools/look.py",
				what: "x",
				run: "x",
			});
		});
		writeFileSync(join(run, "tools/look.py"), "# count-use");
		expect(nci("ready", run).code).toBe(0);
		review("g001", "seat-0");
		expect(nci("close", run).text).toContain("g001 closed");
		const page = () => readFileSync(join(run, "index.html"), "utf8");
		expect(page()).toContain("a &lt;b&gt;jaw&lt;/b&gt;");
		expect(page()).toContain("generations/g001/front.png");
		expect(page()).toContain("No tool runs have been measured yet");
		expect(page()).toContain("unknown");

		openNext("maker-g002");
		edit("g002", (section) => {
			(section("inherited") as Row[]).push({
				id: "in-9",
				from: "g001",
				what: "tools/look.py",
				result: "unused",
				note: "",
			});
		});
		const window = {
			tool_calls: 1234,
			by_kind: { shell: 1200, picture: 34 },
			failed: 0,
			context_at_end: 245739,
			tokens: { uncached_input: 9000, cache_write: 216611, cache_read: 5920000, output: 37000 },
			run_tools: { look: 3 },
		};
		const measured = {
			g001: { own: window, passes: [{ form_pass: 1, ...window }] },
			g002: { own: { ...window, failed: null } },
		};
		writeFileSync(join(run, "telemetry.json"), JSON.stringify({ generations: measured }));
		expect(nci("page", run).text).toContain("index.html");
		for (const shown of ["1,234", "246k", "226k", "5.9M", "37k", "shell&nbsp;1,200", "1 of 1"])
			expect(page()).toContain(shown);
		expect(page()).toContain("g002 says look.py went unused, but it ran (3).");
		const row =
			page()
				.split("\n")
				.find((line) => line.includes('href="#g002"')) ?? "";
		expect(row).toContain('<td>1,234</td><td><span class="unknown">unknown</span></td>');

		writeFileSync(join(run, "telemetry.json"), "{");
		review("g002", "seat-0");
		const passed = nci("pass", run, "--todo", "the ears");
		expect(passed.code).toBe(0);
		expect(passed.text).toContain("index.html was not made");
	});

	it("keeps the nci a run started with until it is moved, between generations", () => {
		nci("init", run, "--goal", "x");
		const own = join(run, "skill/references/make.md");
		const opened = nci("open", run, "--seat", "maker-g001");
		expect(opened.text).toContain("/face/skill/references/make.md");
		expect(nci("status", run).text).not.toContain("different version");

		writeFileSync(own, "an older page");
		expect(nci("status", run).text).toContain("different version");
		expect(nci("update", run).text).toContain("g001 is open");
		fill("g001", ["seat-0"]);
		expect(nci("close", run).text).toContain("g001 closed");
		expect(readFileSync(own, "utf8")).toBe("an older page");

		// The run has a check of its own, and the older form lacked a line the newer one has.
		const form = join(repo, ".dd/schemas/nci-face/generation/template.json");
		const start = join(run, "skill/schemas/nci/generation/template.json");
		const original = readFileSync(start, "utf8");
		const older = original.replace("everything in human_said and", "what the human said and");
		expect(older).not.toBe(original);
		writeFileSync(start, older);
		const last = older.lastIndexOf('"claim": "');
		const mine = `${older.slice(0, last)}"claim": "Every film is on the page. ${older.slice(last + 10)}`;
		writeFileSync(form, older.replace("what the human said and", "all of it and"));
		expect(nci("update", run).text).toContain("both changed");
		expect(readFileSync(own, "utf8")).toBe("an older page");
		writeFileSync(form, mine);
		expect(nci("update", run).text).toContain("now has the installed nci");
		expect(readFileSync(form, "utf8")).toContain("Every film is on the page.");
		expect(readFileSync(form, "utf8")).toContain("everything in human_said and");
		expect(readFileSync(own, "utf8")).toContain("# Make");
		expect(nci("update", run).text).toContain("already has the installed nci");
	});

	it("gives each run its own form, and moves a run from before that", () => {
		nci("init", run, "--goal", "x");
		nci("init", "walk", "--goal", "x");
		const form = (name: string) => join(repo, `.dd/schemas/nci-${name}/generation/template.json`);
		writeFileSync(
			form("walk"),
			readFileSync(form("walk"), "utf8").replace("Nothing in locked", "No"),
		);
		expect(readFileSync(form("face"), "utf8")).toContain("Nothing in locked");

		const file = join(run, "run.dd.json");
		writeFileSync(file, readFileSync(file, "utf8").replace("nci-face/run", "nci/run"));
		cpSync(join(repo, ".dd/schemas/nci-face"), join(repo, ".dd/schemas/nci"), { recursive: true });
		rmSync(join(repo, ".dd/schemas/nci-face"), { recursive: true });
		rmSync(join(run, "skill"), { recursive: true });
		rmSync(join(run, "report.md"));
		expect(nci("status", run).text).toContain("face: 0 of 10");
		expect(nci("update", run).text).toContain("now has the installed nci");
		runGeneration("g001", ["seat-0"]);
		expect(readFileSync(join(run, "generations/g001/generation.dd.json"), "utf8")).toContain(
			"nci-face/generation",
		);
	});

	it("asks for the number one slowdown before the next generation, and gives a repeated one to a tool", () => {
		nci("init", run, "--goal", "x", "--generations", "3");
		runGeneration("g001", ["seat-0"]);
		const silent = nci("open", run, "--seat", "b").text;
		expect(silent).toContain("what slowed g001 most?");
		expect(silent).toContain("--leave");
		expect(openNext("maker-g002", "Filming").code).toBe(0);
		fill("g002", ["g001", "seat-0"]);
		expect(nci("close", run).text).toContain("number one slowdown: name it");

		expect(openNext("c", "filming ").text).toContain("number one last time too");
		const tool = (...more: string[]) =>
			nci(
				"open",
				run,
				"--seat",
				"maker-g003",
				"--slowest",
				"filming",
				"--costs",
				"6 commands",
				"--tool",
				"one command",
				...more,
			);
		expect(tool().text).toContain("--beat");
		expect(tool("--beat", "1 command").text).toContain("references/tool.md");

		fill("g003", ["g001", "g002", "seat-0"]);
		edit("g003", (section) => {
			Object.assign(section("work") as Row, { against_best: "unchanged", done: "yes" });
			Object.assign(section("tool") as Row, { met: "yes" });
		});
		const refused = nci("close", run).text;
		expect(refused).toContain("tool/after is not filled in");
		expect(refused).toContain("tools_made lists no tool");
		edit("g003", (section) => {
			Object.assign(section("tool") as Row, { after: "1 command, 90 s" });
			(section("tools_made") as Row[]).push({
				id: "tm-1",
				path: "tools/film",
				what: "x",
				run: "x",
			});
		});
		writeFileSync(join(run, "tools/film"), "#!/bin/sh\n");
		expect(nci("show", run).text).toContain("tool tm-1 doesn't count its use");
		writeFileSync(join(run, "tools/film"), '#!/bin/sh\n"$(dirname "$0")/count-use" film\n');
		expect(nci("show", run).text).not.toContain("missing before it can close");
		expect(nci("close", run).text).toContain("2 of 3 generations, and 1 on tools used");

		expect(tool("--beat", "0").text).toContain("g003 made a tool already");
		expect(openNext("maker-g004", "filming").code).toBe(0);
		const { text } = nci("status", run);
		expect(text).toContain("a tool, number met");
		expect(text).toContain("2 closed, 2 better, 0 left as it was");
	});

	it("names who ran each generation, quotes verdicts whole, and looks back after five", () => {
		nci("init", run, "--goal", "x", "--seat", "pm", "--previous", "0");
		const file = join(run, "run.dd.json");
		writeFileSync(file, readFileSync(file, "utf8").replace('"pa": ""', '"pa": "helper"'));
		for (const number of [1, 2, 3, 4, 5]) {
			expect(openNext(`maker-${number}`).code).toBe(0);
			fill(`g00${number}`, []);
			review(`g00${number}`, "seat-0");
			edit(`g00${number}`, (section) => {
				Object.assign((section("reviews") as Row[])[0] ?? {}, {
					seat: "pm",
					work: "the jaw, at last",
				});
			});
			expect(nci("brief", run).text).toContain("seat-0: accept\nthe jaw, at last");
			expect(nci("close", run).text).toContain("closed");
		}
		edit("g005", (section) =>
			expect(section("meta")).toMatchObject({ seat_0: "pm", pa: "helper" }),
		);
		expect(openNext("maker-6").text).toContain("--on-track");
	});

	it("counts a tool's own word on its use, whatever it is written in, for the seat that ran it", () => {
		nci("init", run, "--goal", "x");
		nci("open", run, "--seat", "maker-g001");
		const use = (seat: string) =>
			spawnSync(join(run, "tools/count-use"), ["film"], {
				env: { ...process.env, PIJ_SESSION_ID: seat },
			});
		writeFileSync(join(run, "tools/film.sh"), "count-use");
		use("maker-g001");
		use("maker-g001");
		use("a reviewer");
		edit("g001", (section) => {
			(section("inherited") as Row[]).push({
				id: "in-9",
				from: "seat-0",
				what: "tools/film.sh",
				result: "unused",
				note: "",
			});
		});
		expect(nci("page", run).code).toBe(0);
		const page = readFileSync(join(run, "index.html"), "utf8");
		expect(page).toContain('<td class="ran">2</td>');
		expect(page).toContain("g001 says film.sh went unused, but it ran (2).");
	});

	it("measures through Unisphere: cuts calls and requests into passes, and keeps commands out of git", () => {
		nci("init", run, "--goal", "x", "--seat", "pm");
		nci("open", run, "--seat", "maker-g001");
		writeFileSync(join(run, "tools/look.py"), "# count-use");
		const start = Date.parse("2027-01-01T00:00:00Z");
		const at = (minutes: number) => new Date(start + minutes * 60_000).toISOString();
		edit("g001", (section) => {
			Object.assign(section("meta") as Row, { started: at(0) });
			(section("passes") as Row[]).splice(
				0,
				1,
				{ id: "ps-1", n: 1, started: at(0), reviewed: at(10) },
				{ id: "ps-2", n: 2, started: at(10), reviewed: at(20) },
			);
		});
		const log = join(repo, "session-1.jsonl");
		writeFileSync(log, "{}");
		const answer = (name: string, value: unknown) =>
			writeFileSync(join(repo, name), JSON.stringify(value));
		answer("sessions.json", {
			data: { history: [{ sessions: [{ harness: "claude", session: "s", transcript: log }] }] },
		});
		const call = (from: number, to: number, status: string, command: string) => ({
			fields: { started_at: at(from), ended_at: at(to), tool_family: "shell", status, command },
		});
		answer("calls.json", {
			ok: true,
			data: {
				schema_version: 1,
				rows: [
					call(
						1,
						3,
						"succeeded",
						"cd /secret && python3 $R/tools/look.py a; python3 $R/tools/look.py b",
					),
					call(2, 4, "failed", "git commit -m 'python3 tools/look.py is private'"),
					call(9, 12, "succeeded", "cat tools/look.py"),
				],
			},
		});
		const request = (minutes: number, cache_read: number, model = "opus") => ({
			source: "claude-code/root/session-1.jsonl",
			at: start + minutes * 60_000,
			model,
			input: 10,
			cache_read,
			cache_write: 5,
			output: 2,
		});
		answer("requests.json", [request(1, 100), request(6, 300), request(11, 500, "sonnet")]);
		stub("pij", `cat ${join(repo, "sessions.json")}`);
		stub("duckdb", `cat ${join(repo, "requests.json")}`);
		const unisphere = (version: string) =>
			stub(
				"unisphere",
				`case $1 in --version) echo '{"data":{"version":"${version}"}}';; prep) mkdir -p "$3"; echo '{}';; *) cat ${join(repo, "calls.json")};; esac`,
			);

		unisphere("0.1.9");
		expect(nci("measure", run).text).toContain("unisphere is 0.1.9; this needs 0.2.0");
		expect(existsSync(join(run, "telemetry.json"))).toBe(false);

		unisphere("0.10.0");
		expect(nci("measure", run).text).toContain("index.html");
		const numbers = JSON.parse(readFileSync(join(run, "telemetry.json"), "utf8"));
		const { own, passes } = numbers.generations.g001;
		expect(own).toMatchObject({
			tool_calls: 3,
			failed: 1,
			context_after_5m: 115,
			context_at_end: 515,
		});
		// Two calls side by side for three minutes, and one that runs on into the next pass.
		expect(passes[0]).toMatchObject({
			tool_calls: 3,
			tool_busy_s: 240,
			requests: 2,
			context_at_end: 315,
			tokens: { uncached_input: 20, cache_read: 400, cache_write: 10, output: 4 },
			run_tools: { look: 2 },
		});
		expect(passes[1]).toMatchObject({ tool_calls: 0, requests: 1, context_at_end: 515 });
		expect(Object.keys(own.by_model)).toEqual(["opus", "sonnet"]);
		expect(numbers.seat_0.g001).toMatchObject({ seat: "pm", tool_calls: 3 });
		expect(own.commands).toMatchObject({ "look.py": { calls: 1 }, "git commit": { calls: 1 } });

		// The command that chains look.py twice is one command, and its time is not split.
		expect(nci("show", run).text).toMatch(/these overlap\): .*1 with look\.py 2m/);
		const kept = ["telemetry.json", "index.html"].map((file) =>
			readFileSync(join(run, file), "utf8"),
		);
		for (const text of kept) expect(text).not.toMatch(/secret|private/);
		expect(readFileSync(join(run, "generations/g001/commands.jsonl"), "utf8")).toContain("/secret");
		expect(git("status", "--porcelain", "-uall")).not.toContain("commands.jsonl");

		// Two logs, one of them unreadable: an unknown count, not half of one.
		const second = join(repo, "session-2.jsonl");
		writeFileSync(second, "{}");
		const session = (id: string, transcript: string) => ({
			harness: "claude",
			session: id,
			transcript,
		});
		for (const order of [
			[log, second],
			[second, log],
		]) {
			answer("sessions.json", {
				data: { history: [{ sessions: order.map((path, index) => session(`${index}`, path)) }] },
			});
			stub(
				"unisphere",
				`case "$*" in --version*) echo '{"data":{"version":"0.2.0"}}';; prep*) mkdir -p "$3"; echo '{}';; *session-2*) echo '{"ok":false}';; *) cat ${join(repo, "calls.json")};; esac`,
			);
			expect(nci("measure", run).text).toContain("its tool calls could not be read");
			const again = JSON.parse(readFileSync(join(run, "telemetry.json"), "utf8"));
			expect(again.generations.g001.own).not.toHaveProperty("tool_calls");
			expect(again.generations.g001.own.context_at_end).toBe(515);
		}
		writeFileSync(join(run, "telemetry.json"), kept[0] ?? "");

		// A log that is gone later takes nothing away.
		stub("pij", "exit 1");
		expect(nci("measure", run).text).toContain("g001: no session log was found");
		expect(readFileSync(join(run, "telemetry.json"), "utf8")).toBe(kept[0]);
	});

	it("times a command, keeps its exit code and records the failure", () => {
		nci("init", run, "--goal", "like the picture");
		nci("open", run, "--seat", "a");
		const timed = nci("time", run, "--kind", "build", "--what", "game", "--", "sh", "-c", "exit 3");
		expect(timed.code).toBe(3);
		expect(timed.text).toContain("game (failed: exit 3)");
	});

	it("hands a slow command to pij whole, which then records it and says how it ended", () => {
		nci("init", run, "--goal", "x");
		nci("open", run, "--seat", "a");
		const job = join(repo, "job");
		stub("pij", `[ "$1" = bg ] || exit 1; for last; do :; done; printf '%s' "$last" >${job}`);
		const args = ["time", run, "--kind", "build", "--what", "the robot's film", "--wake", "--"];
		const handed = nci(...args, "sh", "-c", `echo "it's $1"; exit 3`, "sh", "a  $HOME");
		expect(handed.text).toContain("end your turn");
		expect(nci("status", run).text).not.toContain("build");

		const done = spawnSync("/bin/sh", ["-c", readFileSync(job, "utf8")], {
			cwd: repo,
			encoding: "utf8",
			env: { PATH: "/usr/bin:/bin" },
		});
		expect(done.status).toBe(3);
		expect(done.stdout).toContain("it's a  $HOME\n");
		expect(done.stdout).toContain("the robot's film (failed: exit 3)");
		expect(nci("status", run).text).toContain("build");

		stub("pij", "echo no such seat >&2; exit 4");
		const refused = nci(...args, "true");
		expect(refused.code).toBe(1);
		expect(refused.text).toContain("run it without --wake: no such seat");
	});

	describe("several runs in one repository", () => {
		const scope = (name: string, rows: Array<[string, string]>) => {
			const file = join(repo, "nci", name, "run.dd.json");
			const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
			const card = doc.sections.find((entry) => entry.name === "scope");
			if (card) card.value = rows.map(([kind, what], index) => ({ id: `sc-${index}`, kind, what }));
			writeFileSync(file, JSON.stringify(doc));
		};
		const start = (name: string, rows: Array<[string, string]>) => {
			nci("init", name, "--goal", "x");
			scope(name, rows);
			return nci("open", name, "--seat", `maker-of-${name}`);
		};

		it("lets a run alone in its repository start without a card", () => {
			expect(start("east", []).code).toBe(0);
		});

		it("needs cards from both once a second run starts", () => {
			start("east", []);
			const second = start("west", []);
			expect(second.code).toBe(1);
			expect(second.text).toContain('needs a "changes" row');
			expect(second.text).toContain('needs a "decides" row');
			expect(second.text).toContain('east has no "changes"');
			expect(existsSync(join(repo, "nci/west/generations/g001"))).toBe(false);
		});

		it.each([
			["river road 0-450", "River road 400 - 800 m", true],
			["river road 0-450", "river road 450-800", false],
			["river road 0-450", "river road", true],
			["river road 800-450", "river road 500-600", true],
			["river road 0-450", "hill road 0-450", false],
			["Robot", "robot/hair", true],
			["Robot/hair", "Robot/hands", false],
			["Robot", "Robotics", false],
			["game/Scripts/*.py", "./game/Scripts/trees/", true],
			["*", "anything", true],
		])("%s against %s: overlap %s", (one, other, overlaps) => {
			start("east", [["changes", one]]);
			const second = start("west", [
				["changes", other],
				["decides", "the prime"],
			]);
			expect(second.code).toBe(overlaps ? 1 : 0);
			expect(second.text.includes("the prime decides")).toBe(overlaps);
		});

		it("says when one run looks at what the other changes", () => {
			start("east", [
				["changes", "river road 0-400"],
				["reads", "river road 400-900"],
			]);
			const second = start("west", [
				["changes", "river road 450-900"],
				["reads", "river road 300-450"],
				["decides", "the prime"],
			]);
			expect(second.code).toBe(0);
			expect(second.text).toContain('NOTE: east looks at "river road 400-900"');
			expect(second.text).toContain('NOTE: east changes "river road 0-400"');
		});

		it("lets others in while a run is on hold, and starts it again only on the human's words", () => {
			start("east", [
				["changes", "river road"],
				["decides", "the prime"],
			]);
			expect(nci("pause", "east", "--why", "later").text).toContain("g001 is open");
			const file = join(repo, "nci/east/generations/g001/generation.dd.json");
			const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
			const meta = doc.sections.find((entry) => entry.name === "meta")?.value as Row;
			Object.assign(meta, { closed: new Date().toISOString(), minutes: 1 });
			writeFileSync(file, JSON.stringify(doc));
			expect(nci("pause", "east", "--why", "waits for the owner").code).toBe(0);
			expect(nci("status", "east").text).toContain("waits for the owner");

			expect(start("west", [["changes", "river road"]]).code).toBe(0);
			const next = [
				"open",
				"east",
				"--seat",
				"b",
				"--slowest",
				"x",
				"--costs",
				"1m",
				"--leave",
				"x",
			];
			expect(nci(...next).text).toContain("on hold (waits for the owner)");
			expect(nci(...next, "--said", "go on").text).toContain("both change it");

			rmSync(join(repo, "nci/west"), { recursive: true });
			expect(nci(...next, "--said", "go on with the river").code).toBe(0);
			const run = readFileSync(join(repo, "nci/east/run.dd.json"), "utf8");
			expect(run).toContain("go on with the river");
			expect(run).not.toContain("waits for the owner");
		});
	});

	it("gives an older run the lists it never had when it moves, and leaves the others alone", () => {
		nci("init", run, "--goal", "x");
		const file = join(run, "run.dd.json");
		const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
		doc.sections = doc.sections.filter(({ name }) => !["scope", "wishes"].includes(name));
		writeFileSync(file, JSON.stringify(doc));
		writeFileSync(join(run, "skill/SKILL.md"), "an older nci");
		git("add", "-A");
		git("-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "older");
		const before = doc.sections.map(({ name }) => name);

		expect(nci("update", run).code).toBe(0);
		const { sections } = JSON.parse(readFileSync(file, "utf8")) as Doc;
		expect(sections.map(({ name }) => name)).toEqual([...before, "scope", "wishes"]);
		expect(sections.find(({ name }) => name === "wishes")?.value).toEqual([]);
		expect(sections.find(({ name }) => name === "human_said")?.value).toHaveLength(1);
	});

	it("gives the whole commit message where a repository wants commits to name their job", () => {
		nci("init", run, "--goal", "x");
		const prefix = (value: string) => {
			const file = join(run, "run.dd.json");
			const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
			const meta = doc.sections.find(({ name }) => name === "meta")?.value as Row;
			meta.commit_prefix = value;
			writeFileSync(file, JSON.stringify(doc));
		};
		prefix("042 s03: ");
		expect(nci("open", run, "--seat", "maker-g001").text).toContain('"042 s03: face g001"');
		fill("g001", ["seat-0"]);
		expect(nci("close", run).text).toContain(
			'commit the run folder as "042 s03: face g001 closed"',
		);
		expect(nci("pause", run, "--why", "x").text).toContain('run.dd.md as "042 s03: face on hold".');
		prefix("");
		expect(nci("pause", run, "--why", "x").text).toContain("Commit run.dd.json and run.dd.md.");
	});

	it.each([
		["a hook in git's own folder", ".git/hooks", 0o755, "", true],
		["a hook in the folder of core.hooksPath", "tools/hooks", 0o755, "", true],
		["a run that has its words", "tools/hooks", 0o755, "042 s03:", false],
		["a hook git would not run", ".git/hooks", 0o644, "", false],
	])("warns before the first commit, and only then: %s", (_, folder, mode, words, warns) => {
		mkdirSync(join(repo, folder), { recursive: true });
		writeFileSync(join(repo, folder, "commit-msg"), "#!/bin/sh\nexit 0\n");
		chmodSync(join(repo, folder, "commit-msg"), mode);
		// This machine's own setting must not decide the test.
		git("config", "core.hooksPath", folder);
		nci("init", run, "--goal", "x");
		const file = join(run, "run.dd.json");
		const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
		const meta = doc.sections.find(({ name }) => name === "meta")?.value as Row;
		meta.commit_prefix = words;
		writeFileSync(file, JSON.stringify(doc));
		const opened = nci("open", run, "--seat", "a");
		expect(opened.code).toBe(0);
		expect(opened.text.includes("checks commit messages")).toBe(warns);
	});

	describe("a generation that waits for something outside", () => {
		const next = ["--slowest", "x", "--costs", "1m", "--leave", "x"];
		const ago = (minutes: number) => new Date(Date.now() - minutes * 60_000).toISOString();
		const meta = (generation: string) => {
			const file = join(run, "generations", generation, "generation.dd.json");
			const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
			return doc.sections.find(({ name }) => name === "meta")?.value as Row;
		};
		const as = (seat: string, ...args: string[]) => {
			const previous = process.env.PIJ_SESSION_ID;
			process.env.PIJ_SESSION_ID = seat;
			try {
				return nci(...args);
			} finally {
				if (previous === undefined) delete process.env.PIJ_SESSION_ID;
				else process.env.PIJ_SESSION_ID = previous;
			}
		};
		beforeEach(() => {
			nci("init", run, "--goal", "x", "--generations", "4");
			nci("open", run, "--seat", "maker-g001");
		});

		it("lets the next one open and close, then goes on and closes itself", () => {
			expect(nci("open", run, "--seat", "maker-g002", ...next).text).toContain("nci wait");
			expect(nci("wait", run).code).toBe(1);
			expect(nci("wait", run, "--why", "its turn in the game").code).toBe(0);
			expect(nci("status", run).text).toContain("(its turn in the game)");
			expect(nci("finish", run, "--why", "done").text).toContain("g001 is still open");
			expect(nci("open", run, "--seat", "maker-g002", ...next).code).toBe(0);

			// A command without --gen means the one at work, or the caller's own.
			expect(nci("lap", run, "--kind", "make", "--what", "second").code).toBe(0);
			const own = as("maker-g001", "lap", run, "--kind", "make", "--what", "first");
			expect(own.text).toContain("g001 waits (its turn in the game)");
			fill("g002", ["g001", "seat-0"]);
			const second = nci("close", run);
			expect(second.text).toContain("g002 closed");
			// g001 is still to be reviewed by nobody new, but g002's seat stays.
			expect(second.text).not.toContain("no longer needed");

			edit("g001", (section) => {
				Object.assign(section("meta") as Row, { started: ago(100), waiting_since: ago(90) });
			});
			expect(nci("resume", run).text).toMatch(/g001 goes on after 90/);
			fill("g001", ["seat-0"]);
			const first = nci("close", run);
			expect(first.text).toMatch(
				/g001 closed after 100[.\d]* minutes \(90[.\d]* of them waiting\)/,
			);
			expect(first.text).toContain("next: g003");
			// Standing in line isn't a slow build.
			expect(first.text).not.toContain("WARNING");
			expect(meta("g001")).not.toHaveProperty("waiting");
		});

		it("counts time it had waited before anybody said so as waiting, never more than there was", () => {
			edit("g001", (section) => {
				Object.assign(section("meta") as Row, { started: ago(100) });
				(section("steps") as Row[]).push({
					...{ id: "st-1", pass: 1, what: "made", kind: "make" },
					...{ minutes: 10, at: ago(90) },
				});
			});
			expect(nci("wait", run, "--why", "the game").text).toContain("--already 90");
			expect(nci("wait", run, "--why", "the game", "--already", "95").code).toBe(1);
			expect(nci("wait", run, "--why", "the game", "--already", "90").code).toBe(0);
			expect(nci("resume", run).text).toMatch(/after 90/);
			expect(meta("g001").waited_minutes).toBeCloseTo(90, 0);
		});

		it("asks which one is meant when two are at work, and keeps each step in its own", () => {
			nci("wait", run, "--why", "the game");
			nci("open", run, "--seat", "maker-g002", ...next);
			nci("resume", run);
			const lap = ["lap", run, "--kind", "make", "--what", "x"];
			expect(nci(...lap).text).toContain("g001, g002 are open; say which with --gen");
			expect(nci(...lap, "--gen", "g009").code).toBe(1);
			expect(nci(...lap, "--gen", "g001").code).toBe(0);
			expect(as("maker-g002", ...lap).code).toBe(0);
			const timed = [
				"time",
				run,
				"--kind",
				"build",
				"--what",
				"slow",
				"--gen",
				"g001",
				"--",
				"true",
			];
			expect(nci(...timed).code).toBe(0);
			const steps = (generation: string) => {
				const file = join(run, "generations", generation, "generation.dd.json");
				const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
				return (doc.sections.find(({ name }) => name === "steps")?.value as Row[]).length;
			};
			expect([steps("g001"), steps("g002")]).toEqual([3, 1]);
		});

		it("goes on with the right number after generations that are only in notes", () => {
			nci("wait", run, "--why", "the game");
			const open = ["open", run, "--seat", "z", ...next];
			expect(nci(...open, "--number", "1").text).toContain("2 or more");
			expect(nci(...open, "--number", "5").text).toContain("budget is used up (4 of 4");
			const fourth = nci(...open, "--number", "4");
			expect(fourth.text).toContain("g004 open");
			expect(fourth.text).toContain("budget before this one: 3 of 4");
			expect(nci("status", run).text).toContain("4 of 4 generations");
		});
	});

	describe("parts, acceptance and refusal", () => {
		const next = ["--slowest", "x", "--costs", "1m", "--leave", "x"];
		const sections = () => {
			const doc = JSON.parse(readFileSync(join(run, "run.dd.json"), "utf8")) as Doc;
			return (name: string) => doc.sections.find((entry) => entry.name === name)?.value as Row[];
		};

		it("runs parts side by side, each with its own turn among the makers", () => {
			nci("init", run, "--goal", "x", "--maker", "claude:a", "--maker", "codex:b");
			const open = (part: string) =>
				nci("open", run, "--seat", part === "hands" ? "maker-g002" : "z", "--part", part, ...next)
					.text;
			expect(nci("open", run, "--seat", "maker-g001", "--part", "leap").text).toContain(
				"(claude a)",
			);
			expect(open("leap")).toContain("g001 is still open");
			expect(nci("open", run, "--seat", "z", ...next).text).toContain("Both need --part");
			expect(open("hands")).toContain("g002 open for maker-g002 (claude a)");
			// Nobody stands ready and the part is new, so the last of the whole run looks at it.
			fill("g002", ["g001", "seat-0"]);
			const closed = nci("close", run, "--gen", "g002");
			expect(closed.text).toContain("next in hands: g003 on codex b");
			// Asked only once something has closed since the last opening, and then not for the same answer twice.
			expect(nci("open", run, "--seat", "z", "--part", "hands").text).toContain("what slowed g002");
			expect(open("hands")).toContain("(codex b)");
			expect(nci("open", run, "--seat", "z", "--part", "feet").text).toContain("g004 open");
			expect(nci("status", run).text).toContain(
				"part leap: 1 generations; accepted: nothing yet; next on codex b",
			);
			expect(nci("show", run, "--gen", "g003").text).toContain("number one slowdown before it: x");
		});

		it("asks the makers of the same part to review, and the standing ones where a part is new", () => {
			nci("init", run, "--goal", "x");
			const file = join(run, "run.dd.json");
			const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
			const seats = doc.sections.find(({ name }) => name === "special_seats");
			if (seats)
				seats.value = [{ id: "watcher", job: "sees all", lives: "run", reviews: "yes", seat: "w" }];
			writeFileSync(file, JSON.stringify(doc));
			const open = (part: string, number: string) => {
				const opened = nci("open", run, "--seat", `s${number}`, "--part", part, "--number", number);
				edit(`g00${number}`, (section) => {
					// Closed before the next one starts, so nobody is asked about slowdowns here.
					const at = "2027-01-01T00:00:00Z";
					Object.assign(section("meta") as Row, { closed: at, minutes: 1 });
				});
				return opened.text;
			};
			expect(open("leap", "1")).toContain("reviewers: watcher, seat-0");
			expect(open("hands", "2")).toContain("reviewers: watcher, seat-0");
			expect(open("leap", "3")).toContain("reviewers: g001, watcher, seat-0");
			expect(open("leap", "4")).toContain("reviewers: g001, g003, watcher, seat-0");
		});

		it("locks what the human accepted, with their words, and notices when it changes", () => {
			nci("init", run, "--goal", "x");
			nci("open", run, "--seat", "maker-g001", "--part", "leap");
			fill("g001", ["seat-0"]);
			const film = join(run, "generations/g001/leap.txt");
			writeFileSync(film, "one");
			const accept = ["accept", run, "--gen", "g001", "--what", "the leap", "--file", film];
			expect(nci(...accept).text).toContain("--said");
			expect(nci(...accept, "--said", "looks great").text).toContain("the best of leap: g001");
			expect(nci(...accept, "--said", "looks great").code).toBe(0);
			const now = sections();
			expect(now("locked")).toHaveLength(1);
			expect(now("locked")[0]).toMatchObject({
				file: "generations/g001/leap.txt",
				said: "looks great",
			});
			expect(now("human_said").map(({ words }) => words)).toEqual(["x", "looks great"]);
			expect(now("parts")[0]).toMatchObject({ name: "leap", generation: "g001" });

			writeFileSync(film, "two");
			expect(nci("close", run).text).toContain("has changed since the human accepted it");
			expect(nci(...accept, "--said", "this one too").code).toBe(0);
			expect(nci("close", run).text).toContain("g001 closed");
		});

		it("closes a refused generation with seat 0's word alone, and keeps what failed", () => {
			nci("init", run, "--goal", "x");
			runGeneration("g001", ["seat-0"]);
			nci("open", run, "--seat", "maker-g002", ...next);
			fill("g002", []);
			expect(nci("close", run, "--refused", "stiff").text).toContain("from seat-0");
			review("g002", "seat-0", 1, "changes");
			const closed = nci("close", run, "--refused", "the old one moves better");
			expect(closed.text).toContain("g002 closed as refused");
			expect(sections()("tried").at(-1)).toMatchObject({
				refused_because: "the old one moves better",
				generation: "g002",
			});
			expect(nci("status", run).text).toMatch(/g002 .* refused/);
		});
	});

	it("moves a run with a generation at work only when somebody says why that is safe", () => {
		nci("init", run, "--goal", "x");
		writeFileSync(join(run, "skill/SKILL.md"), "an older nci");
		git("add", "-A");
		git("-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "older");
		nci("open", run, "--seat", "a");
		expect(nci("update", run).text).toContain("--why");
		expect(nci("update", run, "--why", "it only waits").code).toBe(0);
	});

	it("doesn't count the time on hold against a budget in minutes", () => {
		nci("init", run, "--goal", "x", "--minutes", "60");
		nci("open", run, "--seat", "a");
		const ago = (minutes: number) => new Date(Date.now() - minutes * 60_000).toISOString();
		edit("g001", (section) => {
			Object.assign(section("meta") as Row, { started: ago(200), closed: ago(180), minutes: 20 });
		});
		const next = ["open", run, "--seat", "b", "--slowest", "x", "--costs", "1m", "--leave", "x"];
		expect(nci(...next, "--said", "go on").text).toContain("budget is used up");

		nci("pause", run, "--why", "the human looks first");
		const file = join(run, "run.dd.json");
		const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
		const hold = doc.sections.find((entry) => entry.name === "paused")?.value as Row;
		hold.at = ago(170);
		writeFileSync(file, JSON.stringify(doc));
		// Saying why again must not start the hold anew.
		nci("pause", run, "--why", "the human still looks");
		expect(nci("status", run).text).toMatch(/: 30(\.\d+)? of 60 minutes/);
		expect(nci(...next, "--said", "go on").code).toBe(0);
		expect(nci("status", run).text).toMatch(/: 30(\.\d+)? of 60 minutes/);
	});

	it("keeps wishes for shared tools in sight until they are answered and judged", () => {
		nci("init", run, "--goal", "x");
		nci("open", run, "--seat", "a");
		const wish = (row: Row) => {
			const file = join(run, "run.dd.json");
			const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
			const list = doc.sections.find((entry) => entry.name === "wishes");
			const base = { id: "lg-1", tool: "film", needed: "look at a thing", cost: "6 minutes" };
			if (list) list.value = [{ ...base, kind: "wish", hit_by: "g007", ...row }];
			writeFileSync(file, JSON.stringify(doc));
			return nci("status", run).text;
		};
		expect(wish({})).toContain("when a second generation hits it");
		expect(wish({ hit_by: "g007, g007" })).toContain("when a second generation hits it");
		expect(wish({ hit_by: "g007, g009" })).toContain("SEND IT: to the prime");
		expect(wish({ kind: "fault" })).toContain("SEND IT: to the tool's owner");
		expect(wish({ kind: "promote" })).toContain("SEND IT: to the prime");
		const sent = new Date(Date.now() - 3 * 86_400_000).toISOString();
		expect(wish({ sent, to: "the prime" })).toContain(
			"no answer yet from the prime, sent 3 days ago",
		);
		expect(wish({ sent, answer: "done: --look" })).toContain(
			"answered: done: --look; did it help?",
		);
		expect(wish({ sent, answer: "done", helped: "yes" })).not.toContain("wishes for shared tools");
	});

	it("says which wishes are open at a close, and never refuses because of them", () => {
		nci("init", run, "--goal", "x");
		nci("open", run, "--seat", "maker-g001");
		fill("g001", ["seat-0"]);
		const file = join(run, "run.dd.json");
		const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
		const list = doc.sections.find((entry) => entry.name === "wishes");
		const row = {
			id: "lg-1",
			kind: "fault",
			tool: "film",
			needed: "x",
			cost: "1m",
			hit_by: "g001",
		};
		if (list) list.value = [row];
		writeFileSync(file, JSON.stringify(doc));
		const closed = nci("close", run);
		expect(closed.code).toBe(0);
		expect(closed.text).toContain("SEND IT");
	});

	it("reads how long seats waited for a baton and held it, a page at a time", () => {
		nci("init", run, "--goal", "x", "--seat", "pm");
		nci("open", run, "--seat", "maker");
		const start = Date.parse("2027-01-01T00:00:00Z");
		edit("g001", (section) => {
			Object.assign(section("meta") as Row, {
				started: new Date(start).toISOString(),
				closed: new Date(start + 600_000).toISOString(),
				minutes: 10,
			});
		});
		const file = join(run, "run.dd.json");
		const doc = JSON.parse(readFileSync(file, "utf8")) as Doc;
		const card = doc.sections.find((entry) => entry.name === "scope");
		if (card) card.value = [{ id: "sc-1", kind: "batons", what: "game-level" }];
		writeFileSync(file, JSON.stringify(doc));

		const log = join(repo, "s.jsonl");
		writeFileSync(log, "{}");
		const event = (kind: string, seconds: number, record: Row) => ({
			at: start + seconds * 1000,
			kind: `baton.${kind}`,
			payload: JSON.stringify({ record: { baton: "game-level", ...record } }),
		});
		const sessions = [{ harness: "claude", session: "s", transcript: log }];
		const page = (events: unknown[], more: boolean, cursor: number) =>
			JSON.stringify({ data: { events, cursor, ...(more ? { more } : {}) } });
		const first = [
			event("requested", -60, { id: "before" }),
			event("requested", 60, { id: "a" }),
			{ at: 1, kind: "seat.put", payload: "" },
		];
		const second = [
			event("returned", 300, { request_id: "a", acquired_at: start + 180_000 }),
			event("requested", 400, { id: "b" }),
		];
		writeFileSync(
			join(repo, "sessions.json"),
			JSON.stringify({ data: { history: [{ sessions }] } }),
		);
		writeFileSync(join(repo, "page-0"), page(first, true, 7));
		writeFileSync(join(repo, "page-7"), page(second, false, 9));
		writeFileSync(join(repo, "none"), page([], false, 9));
		stub(
			"pij",
			`case "$1 $4" in "spine maker") cat ${repo}/page-$6;; spine*) cat ${repo}/none;; *) cat ${repo}/sessions.json;; esac`,
		);
		stub("duckdb", "echo '[]'");
		stub(
			"unisphere",
			`case $1 in --version) echo '{"data":{"version":"0.2.0"}}';; prep) mkdir -p "$3"; echo '{}';; *) echo '{"ok":true,"data":{"schema_version":1,"rows":[]}}';; esac`,
		);
		nci("measure", run);
		const { turns } = JSON.parse(readFileSync(join(run, "telemetry.json"), "utf8"));
		expect(turns.g001).toHaveLength(2);
		expect(turns.g001[0]).toMatchObject({ baton: "game-level", waited_s: 120, held_s: 120 });
		expect(turns.g001[1]).not.toHaveProperty("held_s");
		const html = readFileSync(join(run, "index.html"), "utf8");
		expect(html).toContain("<td>2</td><td>2.0m</td><td>2.0m</td><td>1</td>");
		expect(html).toContain("for 20% of");
	});

	it("prices each kind of token, and leaves the cost unknown where a price isn't", () => {
		nci("init", run, "--goal", "x");
		const million = { uncached_input: 1e6, cache_read: 1e6, cache_write: 1e6, output: 1e6 };
		const models: Row[] = [
			{ "claude-opus-5-6": { ...million, cache_write_1h: 1e6, largest_prompt: 3e5 } },
			{ "gpt-6.3-astra": { ...million, cache_write: 0, cache_write_1h: 0, largest_prompt: 1e5 } },
			{ "gpt-6.3-astra": { ...million, cache_write: 0, cache_write_1h: 0, largest_prompt: 3e5 } },
			{ "another-model": million },
		];
		const costs = models.map((by_model) => {
			if (!existsSync(join(run, "generations/g001"))) nci("open", run, "--seat", "a");
			const generations = { g001: { own: { by_model }, passes: [] } };
			writeFileSync(join(run, "telemetry.json"), JSON.stringify({ generations }));
			nci("page", run);
			return /<td>(\$[\d.]+|<span[^>]*>unknown<\/span>)<\/td><\/tr>/.exec(
				readFileSync(join(run, "index.html"), "utf8"),
			)?.[1];
		});
		expect(costs[0]).toBe("$32.20");
		expect(costs[1]).toBe("$48.40");
		// Over its limit a request costs more, by a price we don't have.
		expect(costs[2]).toContain("unknown");
		expect(costs[3]).toContain("unknown");
	});

	it("closes good work left as it was, without pushing for more, and counts it apart", () => {
		nci("init", run, "--goal", "x");
		nci("open", run, "--seat", "maker-g001");
		fill("g001", ["seat-0"]);
		edit("g001", (section) => {
			Object.assign(section("work") as Row, {
				against_best: "unchanged",
				done: "pending",
				commit: "none: nothing changed",
			});
			(section("steps") as Row[]).push({
				id: "st-2",
				pass: 1,
				what: "film",
				kind: "build",
				minutes: 9,
				at: new Date().toISOString(),
			});
		});
		expect(nci("close", run).text).toContain("work/done is not filled in");
		edit("g001", (section) => {
			(section("work") as Row).done = "yes";
		});
		const closed = nci("close", run).text;
		expect(closed).toContain("g001 closed");
		expect(closed).not.toContain("WARNING");
		const { text } = nci("status", run);
		expect(text).toContain("unchanged, called done");
		expect(text).toContain("0 better, 1 left as it was, 1 called done");
	});

	it("takes turns between makers and stops at the budget", () => {
		nci(
			"init",
			run,
			"--goal",
			"x",
			"--generations",
			"2",
			"--maker",
			"claude:opus:1",
			"--maker",
			"codex:astra:1",
		);
		expect(nci("open", run, "--seat", "maker-g001").text).toContain("(claude opus)");
		fill("g001", ["seat-0"]);
		expect(nci("close", run).text).toContain("next: g002 on codex astra");
		runGeneration("g002", ["g001", "seat-0"]);
		expect(nci("open", run, "--seat", "c").text).toContain("the budget is used up");
		expect(nci("status", run).text).toContain("focus chosen by previous: 2 closed, 2 better");
	});
});

describe("the skill's pages", () => {
	// Words, not lines: very long lines get past a line count. Every job loads the front page.
	const SKILL = resolve(import.meta.dirname, "..");
	const LIMITS: Record<string, number> = { "SKILL.md": 500 };
	const pages = [
		"SKILL.md",
		...readdirSync(join(SKILL, "references")).map((name) => `references/${name}`),
	];

	it.each(pages)("%s stays short, and its links work", (name) => {
		const text = readFileSync(join(SKILL, name), "utf8");
		expect(text.split(/\s+/).filter(Boolean).length).toBeLessThanOrEqual(LIMITS[name] ?? 750);
		for (const [, link] of text.matchAll(/\]\(([^)#:]+\.md)\)/g)) {
			expect(existsSync(resolve(SKILL, name, "..", link)), `${name} links to ${link}`).toBe(true);
		}
	});

	it("lists every page on the front page", () => {
		const front = readFileSync(join(SKILL, "SKILL.md"), "utf8");
		for (const name of pages.slice(1)) expect(front).toContain(`](${name})`);
	});
});
