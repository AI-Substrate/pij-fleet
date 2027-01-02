#!/usr/bin/env node
// Opens and closes the generations of a nano-context-iteration run. See ../SKILL.md.
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
	cpSync,
	existsSync,
	mkdirSync,
	readdirSync,
	readFileSync,
	realpathSync,
	rmSync,
	statSync,
	writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, isAbsolute, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { canMeasure, measure } from "./measure.mjs";
import { besideOthers, scopeLines } from "./scope.mjs";
import { writePage } from "./telemetry.mjs";

const SKILL = resolve(dirname(realpathSync(fileURLToPath(import.meta.url))), "..");
const USAGE = `nci: run a creative task as a chain of small-context generations

  nci init <run> --goal "<the human's words>" [--generations N | --minutes N] [--previous N] [--passes N] [--seat <seat 0>]
           [--maker <harness>[:<model>[:<rounds>[:<effort>]]]]...
  nci open <run> --seat <seat>     start the next generation (--number N, if earlier ones are only in notes); from the second on, also:
           --slowest "<the number one slowdown>" --costs "<minutes and commands>"
           and --leave "<why not fix it now>", or --tool "<what a tool must do>" --beat "<the number to beat>"
           --part <name> when the run makes several things at once: one at a time within a part, parts side by side
           every fifth also: --on-track "<are we still making the right thing?>"
  nci brief <run>                  the same, with every verdict in the reviewer's own words
  nci show <run>                   the last generation in one look: what changed, reviews, what is missing, what it cost
  nci lap <run> --kind <kind> --what "<text>"           record the time since the last mark
  nci time <run> --kind <kind> --what "<text>" -- <cmd>  run a command and record how long it took
           with --wake pij runs it: end your turn, and a message with the result wakes you
  nci ready <run>                  the maker says this pass is ready to review
  nci pass <run> --todo "<what, by name, is still worth doing>"  another reviewed pass in the same generation
  nci wait <run> --why "<text>"    it waits for something outside, such as its turn in the game: the next one may open meanwhile
                                   (--already <minutes>, when it has waited for a while)
  nci resume <run>                 it goes on; the time it waited is recorded
  nci close <run>                  close it, or list everything still missing
                                   (--refused "<why>": it failed and the earlier one stays; that is a result too)
  nci accept <run> --gen g012 --what "<what it is>" --file <path> --said "<the human's words>"
                                   the human accepted it: locked with its hash, and the best so far
  nci finish <run> --why done|budget|stopped --look "<what the last look at the whole showed>" --judge "<what the human still has to judge>"
                                   end the run, or list everything still missing
  nci pause <run> --why "<text>"   put it on hold between generations; nci open starts it again with --said "<the human's words>"
  nci status <run>                 budget, who is next, timings by generation and model
  nci update <run>                 move the run to the installed nci; until then it keeps the version it started with
                                   (with a generation open: --why "<what makes it safe now>")
  nci measure <run>                measure every generation again through Unisphere, then make the page
  nci page <run>                   make index.html again: every generation, its numbers, tools, pictures and films

  More than one open? nci takes your own, or the one that isn't waiting; --gen g005 names it.
  <run> is a name, kept in nci/<name>/ at the top of the repository, or a path to a run anywhere else.
  kinds: make look fix (hands-on) | build test tooling review wait other`;

class Refusal extends Error {}
const refuse = (message) => {
	throw new Refusal(message);
};

/** The page whoever acts next should read, so nobody has to choose. */
const page = (name) => join(SKILL, "references", `${name}.md`);

/** The files of a skill folder that a run keeps, without the tests. */
const skillFiles = (folder) =>
	readdirSync(folder, { recursive: true, withFileTypes: true })
		.filter((entry) => entry.isFile() && !entry.name.includes(".test."))
		.map((entry) => relative(folder, join(entry.parentPath, entry.name)))
		.sort();

/** Whether two skill folders hold the same version. */
const sameSkill = (one, other) =>
	skillFiles(one).join() === skillFiles(other).join() &&
	skillFiles(one).every((file) =>
		readFileSync(join(one, file)).equals(readFileSync(join(other, file))),
	);

/** The nci this machine has installed: this one, unless this is a run's own copy. */
function installedSkill(dir) {
	if (SKILL !== ownSkill(dir)) return SKILL;
	return [".agents", ".claude"]
		.map((home) => join(homedir(), home, "skills/nci"))
		.filter((folder) => existsSync(join(folder, "tools/nci.mjs")))
		.map((folder) => realpathSync(folder))[0];
}

/** Where a run keeps its own pages, helper and templates, so that a newer nci never changes it halfway. */
const ownSkill = (dir) => join(existsSync(dir) ? realpathSync(dir) : dir, "skill");

/** The form a run uses. ddocs finds it by name, so every run has a package of its own. */
const formFolder = (dir, run) => join(gitRoot(dir), ".dd/schemas", run.doc.dd.schema.split("/")[0]);

/** Gives a run its own copy of `skill`, and of the form. */
function pin(dir, skill, doc) {
	const own = ownSkill(dir);
	rmSync(own, { recursive: true, force: true });
	for (const file of skillFiles(skill)) cpSync(join(skill, file), join(own, file));
	doc.dd.schema = `nci-${section(doc, "meta").name}/run`;
	mkdirSync(join(dir, "tools"), { recursive: true });
	for (const helper of ["count-use", "small"])
		cpSync(join(skill, "templates", helper), join(dir, "tools", helper));
	const forms = formFolder(dir, { doc });
	rmSync(forms, { recursive: true, force: true });
	cpSync(join(skill, "schemas/nci"), forms, { recursive: true });
	return forms;
}

/** A bare name is a run in the repository's nci folder; anything with a slash is a path. */
function runDir(target) {
	const here = resolve(target);
	if (/[/\\]/.test(target) || target === "." || existsSync(join(here, "run.dd.json"))) return here;
	return join(gitRoot(process.cwd()), "nci", target);
}

/** Pictures and films stay on the machine: git would keep every version of them for ever. */
const KEPT_OUT_OF_GIT = [
	"png",
	"jpg",
	"jpeg",
	"webp",
	"gif",
	"tif",
	"tiff",
	"exr",
	"mp4",
	"mov",
	"webm",
	"mkv",
];

const readJson = (path) => JSON.parse(readFileSync(path, "utf8"));
const section = (doc, name) => doc.sections.find((entry) => entry.name === name)?.value;
const genId = (number) => `g${String(number).padStart(3, "0")}`;
const isBlank = (value) =>
	value === undefined ||
	value === null ||
	value === "pending" ||
	(typeof value === "string" && value.trim() === "") ||
	(Array.isArray(value) && value.length === 0);

function command(bin, args, cwd) {
	const result = spawnSync(bin, args, { cwd, encoding: "utf8" });
	if (result.error) refuse(`${bin} could not run: ${result.error.message}`);
	return { ok: result.status === 0, out: result.stdout.trim(), err: result.stderr.trim() };
}

/** ddocs resolves schemas from its working directory, so it always runs at the repository root. */
function ddocs(verb, path) {
	const { ok, out, err } = command("ddocs", [verb, path, "--json"], gitRoot(dirname(path)));
	if (ok) return undefined;
	try {
		const { error } = JSON.parse(out);
		const issues = (error.details?.issues ?? []).map((issue) =>
			`${issue.location ?? ""} ${issue.message}`.trim(),
		);
		return issues.length > 0 ? issues.join("; ") : error.message;
	} catch {
		return out || err;
	}
}

function writeDoc(path, doc) {
	writeFileSync(path, `${JSON.stringify(doc, null, 2)}\n`);
	const failed = ddocs("build", path);
	if (failed) refuse(`ddocs build failed for ${path}: ${failed}`);
}

function gitRoot(dir) {
	const found = command("git", ["rev-parse", "--show-toplevel"], dir);
	return found.ok ? found.out : refuse(`${dir} is not in a git repository`);
}

function loadRun(dir) {
	const path = join(dir, "run.dd.json");
	if (!existsSync(path)) refuse(`no run at ${dir}; start one with: nci init ${dir} --goal "..."`);
	const doc = readJson(path);
	const folder = join(dir, "generations");
	const generations = readdirSync(folder)
		.filter((name) => /^g\d{3,}$/.test(name))
		.sort((a, b) => Number(a.slice(1)) - Number(b.slice(1)))
		.map((name) => {
			const file = join(folder, name, "generation.dd.json");
			return { name, file, doc: readJson(file) };
		});
	return { path, doc, meta: section(doc, "meta"), generations };
}

const metaOf = (generation) => section(generation.doc, "meta");
const round = (minutes) => Math.round(minutes * 100) / 100;
const minutesSince = (iso) => round((Date.now() - Date.parse(iso)) / 60_000);

const HANDS_ON = ["make", "look", "fix"];
const WAITING = ["build", "test", "wait"];
/** Waiting this many times the hands-on work makes a fresh seat per pass poor value. */
const WAIT_RATIO = 3;
/** Minutes, and share of the generation, that may go unrecorded at close. */
const UNRECORDED = { minutes: 2, share: 0.2 };

const isOpen = (generation) => isBlank(metaOf(generation).closed);
const isWaiting = (generation) => isOpen(generation) && !isBlank(metaOf(generation).waiting);

const partOf = (generation) => metaOf(generation).part;
/** How many generations a part has had: makers take turns within it. Without parts, the numbers themselves count. */
const turnsTaken = (run, part) =>
	part
		? run.generations.filter((generation) => partOf(generation) === part).length
		: nextNumber(run) - 1;

/** The number the next generation gets. Names can skip, when a run kept some of its generations in notes. */
const nextNumber = (run) => Number(run.generations.at(-1)?.name.slice(1) ?? 0) + 1;

/** The open generation a command means: the one named, the only one, the caller's own, or the only one at work. */
function openGeneration(run, { gen } = {}) {
	const open = run.generations.filter(isOpen);
	if (gen)
		return open.find(({ name }) => name === gen) ?? refuse(`${gen} is not an open generation`);
	if (open.length === 0) refuse("no generation is open");
	if (open.length === 1) return open[0];
	const own = open.filter((generation) => metaOf(generation).seat === process.env.PIJ_SESSION_ID);
	if (own.length === 1) return own[0];
	const atWork = open.filter((generation) => !isWaiting(generation));
	if (atWork.length === 1) return atWork[0];
	return refuse(`${open.map(({ name }) => name).join(", ")} are open; say which with --gen`);
}

/** The same, for everything that goes on with it. */
function workingGeneration(run, options) {
	const generation = openGeneration(run, options);
	if (isWaiting(generation))
		refuse(
			`${generation.name} waits (${metaOf(generation).waiting}); first: nci resume <run> --gen ${generation.name}`,
		);
	return generation;
}

function timing(generation) {
	const steps = section(generation.doc, "steps") ?? [];
	const sum = (kinds) =>
		round(
			steps
				.filter((step) => !kinds || kinds.includes(step.kind))
				.reduce((total, step) => total + step.minutes, 0),
		);
	return { handsOn: sum(HANDS_ON), waiting: sum(WAITING), recorded: sum() };
}

/** The warning seat 0 acts on: too little work for the building and waiting around it. */
function worthWarning(run, generation) {
	const { handsOn, waiting: all } = timing(generation);
	// A slow build is the run's to mend; standing in line for something outside isn't.
	const waiting = round(all - (metaOf(generation).waited_minutes ?? 0));
	if (isTool(generation) || waiting < 1 || waiting < handsOn * WAIT_RATIO) return undefined;
	const { against_best: result, done } = section(generation.doc, "work") ?? {};
	// Looking and changing nothing is all wait and no work, and that is fine.
	if (result === "unchanged") return undefined;
	const { passes } = metaOf(generation);
	const more = run.meta.max_passes - passes;
	return `WARNING: ${handsOn}m hands-on against ${waiting}m building, testing and waiting. Make the build faster, give a generation more to do${more > 0 && done !== "yes" ? `, or stay in it: nci pass (${more} more allowed)` : ""}.`;
}

function record(dir, options, minutes) {
	const { doc, file } = openGeneration(loadRun(dir), options);
	const steps = section(doc, "steps");
	steps.push({
		id: `st-${String(steps.length + 1).padStart(4, "0")}`,
		pass: section(doc, "meta").passes,
		what: options.what,
		kind: options.kind,
		minutes,
		at: new Date().toISOString(),
	});
	writeDoc(file, doc);
	return `recorded ${options.kind} ${minutes}m: ${options.what}`;
}

function checkStep(dir, options) {
	const run = loadRun(dir);
	const generation = workingGeneration(run, options);
	const kinds = readJson(join(formFolder(dir, run), "generation/schema.json")).enums.step.values;
	if (!kinds.includes(options.kind)) refuse(`--kind must be one of: ${kinds.join(", ")}`);
	if (isBlank(options.what)) refuse('give --what "<what this time went on>"');
	return generation;
}

function lap(dir, options) {
	const generation = checkStep(dir, options);
	const mark = section(generation.doc, "steps").at(-1)?.at ?? metaOf(generation).started;
	return record(dir, { ...options, gen: generation.name }, minutesSince(mark));
}

function time(dir, options, words) {
	if (words.length === 0) refuse("give the command after --");
	// Another one may be open by the time a slow command ends.
	const gen = checkStep(dir, options).name;
	if (options.wake) return handToPij(dir, { ...options, gen }, words);
	const started = new Date().toISOString();
	const result = spawnSync(words[0], words.slice(1), { stdio: "inherit" });
	if (result.error) refuse(`${words[0]} could not run: ${result.error.message}`);
	process.exitCode = result.status ?? 1;
	const outcome =
		result.status === 0 ? "" : ` (failed: ${result.signal ?? `exit ${result.status}`})`;
	return record(dir, { ...options, gen, what: `${options.what}${outcome}` }, minutesSince(started));
}

/** A command that hangs must still wake its seat in the end. */
const WAKE_LIMIT = "60m";
const quoted = (word) => `'${word.replaceAll("'", "'\\''")}'`;

/**
 * Lets pij run a slow command. A seat that waits asks again and again how it goes, and each time its whole
 * context is read; one that has ended its turn costs nothing until pij wakes it.
 */
function handToPij(dir, options, words) {
	const again = [
		"time",
		dir,
		"--kind",
		options.kind,
		"--what",
		options.what,
		"--gen",
		options.gen,
		"--",
		...words,
	];
	// pij runs it with the daemon's surroundings, where the seat's programs may not be found.
	const line = [
		"env",
		`PATH=${process.env.PATH}`,
		process.execPath,
		...process.execArgv,
		join(SKILL, "tools/nci.mjs"),
		...again,
	];
	const { ok, out, err } = command("pij", [
		...["bg", "create", "--title", options.what, "--timeout", WAKE_LIMIT],
		...["--cwd", process.cwd(), "--command", line.map(quoted).join(" ")],
	]);
	if (!ok) refuse(`pij could not run it, so run it without --wake: ${err || out}`);
	return `running: ${options.what}\nNow end your turn, or do other work. Don't check on it: a message with the result wakes you.`;
}

/** Time nobody recorded, if it is too much to let go. */
function unrecordedTime(generation) {
	const { started, waiting_since: waits } = metaOf(generation);
	const total = round(minutesSince(started) - (waits ? minutesSince(waits) : 0));
	const unrecorded = round(total - timing(generation).recorded);
	return unrecorded > UNRECORDED.minutes && unrecorded > total * UNRECORDED.share
		? `${unrecorded} of ${total} minutes are not in steps; record them with nci lap`
		: undefined;
}

/** What is wrong with the run's report: a picture that isn't there, or no entry from `generation`. */
function reportProblems(dir, generation) {
	const path = join(dir, "report.md");
	if (!existsSync(path)) return [`no report.md; copy ${join(SKILL, "templates/report.md")} there`];
	const text = withoutComments(readFileSync(path, "utf8"));
	const problems = [...text.matchAll(/!\[[^\]]*\]\(([^)\s]+)\)/g)]
		.map(([, link]) => link)
		.filter((link) => !/^https?:/.test(link) && !existsSync(resolve(dir, link)))
		.map((link) => `report.md shows a picture that is missing: ${link}`);
	if (generation && !new RegExp(`^###.*\\b${generation}\\b`, "m").test(text)) {
		problems.push(
			`report.md has no entry from ${generation}, though it did better; the maker adds what was weak and what fixed it`,
		);
	}
	return problems;
}

const withoutComments = (markdown) => markdown.replace(/<!--[\s\S]*?-->/g, "");

/** The parts of the report nobody has written yet. */
const emptyParts = (markdown) =>
	withoutComments(markdown)
		.split(/^## /m)
		.slice(1)
		.map((part) => part.split("\n"))
		.filter(([, ...lines]) => lines.join("").trim() === "")
		.map(([title]) => title.trim());

const refuseWith = (what, problems) => {
	if (problems.length > 0)
		refuse(`${what}:\n${problems.map((problem) => `  - ${problem}`).join("\n")}`);
};

/** Notes when a pass was reviewed and the next began. Forms from before this section existed are left alone. */
function markPass(doc, { start, todo }) {
	const passes = section(doc, "passes");
	if (!passes) return;
	const now = new Date().toISOString();
	const last = passes.at(-1);
	if (last && !last.reviewed) last.reviewed = now;
	if (start)
		passes.push({ id: `ps-${String(start).padStart(4, "0")}`, n: start, started: now, todo });
}

/** After this many generations seat 0 looks at the goal and the whole again. */
const LOOK_BACK = 5;

/** The harness's own id for the seat's session, by which its log is found later. */
function noteSession(doc) {
	const meta = section(doc, "meta");
	if (!("session" in meta) || !isBlank(meta.session)) return;
	const { stdout, status } = spawnSync(
		"pij",
		["sessions", "--history", "--seat", meta.seat, "--json"],
		{ encoding: "utf8", timeout: 5000 },
	);
	if (status !== 0) return;
	try {
		meta.session = JSON.parse(stdout).data.history[0]?.sessions[0]?.session ?? "";
	} catch {
		// Not knowing it must never stop a generation; the page then says unknown.
	}
}

/** Measures and makes the page again. Both are there to help, so a fault is said and never stops the run. */
function refreshPage(dir, recent) {
	const run = loadRun(dir);
	for (const [what, work] of [
		[
			"not everything was measured",
			() => {
				const missing = measure(dir, run, recent);
				if (missing.length > 0) throw new Error(missing.join("; "));
			},
		],
		["index.html was not made", () => writePage(dir, run)],
	]) {
		try {
			work();
		} catch (error) {
			console.error(`nci: ${what}: ${error.message}`);
		}
	}
}

function ready(dir, options) {
	const { doc, file, name } = workingGeneration(loadRun(dir), options);
	const late = unrecordedTime({ doc });
	if (late) refuse(late);
	const current = section(doc, "passes")?.at(-1);
	if (current) current.made = new Date().toISOString();
	noteSession(doc);
	writeDoc(file, doc);
	return `${name}, pass ${section(doc, "meta").passes} is ready; tell seat 0`;
}

function pass(dir, options) {
	const run = loadRun(dir);
	const generation = workingGeneration(run, options);
	const meta = metaOf(generation);
	if (meta.passes >= run.meta.max_passes) {
		refuse(
			`${generation.name} has used its ${run.meta.max_passes} passes; close it, or raise meta/max_passes`,
		);
	}
	// Seat 0 and the maker may both run this after one review; only the first may count.
	const reviewed = (section(generation.doc, "reviews") ?? []).some(
		(review) => review.pass === meta.passes,
	);
	if (!reviewed) {
		refuse(
			`nobody has reviewed pass ${meta.passes} of ${generation.name} yet; if it was just opened, carry on with it`,
		);
	}
	const late = unrecordedTime(generation);
	refuseWith(`pass ${meta.passes} of ${generation.name} isn't closed out`, [
		...(isBlank(options.todo)
			? [
					'give --todo "<what, by name, is still worth doing>"; nothing to name means it is done: nci close',
				]
			: []),
		...(late ? [late] : []),
	]);
	meta.passes += 1;
	markPass(generation.doc, { start: meta.passes, todo: options.todo });
	noteSession(generation.doc);
	writeDoc(generation.file, generation.doc);
	refreshPage(dir, run.generations.length - run.generations.indexOf(generation));
	return `${generation.name} is on pass ${meta.passes} of ${run.meta.max_passes}; its reviewers review this pass too: ${page("review")}`;
}

function makerFor(run, index) {
	const turns = (section(run.doc, "makers") ?? []).flatMap((maker) =>
		Array(Math.max(1, maker.rounds)).fill(maker),
	);
	return turns.length === 0 ? refuse("run.dd.json has no makers") : turns[index % turns.length];
}

/** A generation that made a tool while the work waited. */
const isTool = (generation) => section(generation.doc, "tool") !== undefined;

/** What the last generation lost most time to, and what is done about it. Refuses until seat 0 has said. */
function slowestAnswer(last, options, run) {
	const closed = run.generations.filter((entry) => !isOpen(entry));
	const newest =
		closed.toSorted((a, b) => (metaOf(a).closed < metaOf(b).closed ? 1 : -1))[0] ?? last;
	const answered = run.generations.findLast((entry) => section(entry.doc, "slowest"));
	const given = (name) => !isBlank(options[name]);
	const wanted = [
		...(given("slowest") ? [] : ['--slowest "<the number one slowdown, in a word or two>"']),
		...(given("costs") ? [] : ['--costs "<minutes and repeated commands>"']),
		...(given("tool") === given("leave")
			? ['either --tool "<what a tool must do>" --beat "<the number>", or --leave "<why not now>"']
			: []),
		...(given("tool") && !given("beat") ? ['--beat "<the number the tool must beat>"'] : []),
	];
	refuseWith(
		`what slowed ${newest.name} most? See nci show and ${page("slowest")}`,
		wanted.map((want) => `give ${want}`),
	);
	if (options.tool && isTool(last) && !given("said"))
		refuse(
			`${last.name} made a tool already; the work comes next, unless the human says so: --said "<their words>"`,
		);
	const same = (text) => text?.trim().toLowerCase();
	if (
		options.leave &&
		answered &&
		!isTool(answered) &&
		!given("said") &&
		same(section(answered.doc, "slowest").what) === same(options.slowest)
	) {
		refuse(
			`"${options.slowest}" was number one last time too, and nobody fixed it: give --tool and --beat, or the human's words with --said`,
		);
	}
	return {
		what: options.slowest,
		costs: options.costs,
		answer: options.tool ? `a tool: ${options.tool}` : options.leave,
		...(given("said") ? { said: options.said } : {}),
	};
}

function budgetSpent(run, made = nextNumber(run) - 1) {
	const { budget_kind: kind, budget } = run.meta;
	if (kind === "generations") {
		const tools = run.generations.filter(isTool).length;
		const used = made - tools;
		return {
			spent: used >= budget,
			text: `${used} of ${budget} generations${tools > 0 ? `, and ${tools} on tools` : ""}`,
		};
	}
	const first = run.generations[0];
	const paused = section(run.doc, "paused");
	// Time on hold is nobody's work.
	const held = (run.meta.held_minutes ?? 0) + (paused ? minutesSince(paused.at) : 0);
	const used = first ? Math.max(0, round(minutesSince(metaOf(first).started) - held)) : 0;
	return { spent: used >= budget, text: `${used} of ${budget} minutes` };
}

/** Who must review generation `index`: the last N makers, each reviewing special seat, and seat 0. */
/**
 * Who reviews the generation at `index`: the last ones before it, the standing reviewers and seat 0. In a part
 * it is the last ones of that part, who know it. A part that has none yet takes the last of the whole run, but
 * only when nobody stands ready who sees everything.
 */
function expectedReviewers(
	run,
	index,
	part = run.generations[index] && partOf(run.generations[index]),
) {
	const standing = (section(run.doc, "special_seats") ?? [])
		.filter((seat) => seat.reviews === "yes")
		.map((seat) => seat.id);
	const before = run.generations.slice(0, index);
	const own = part ? before.filter((generation) => partOf(generation) === part) : before;
	const pool = own.length > 0 || standing.length > 0 ? own : before;
	const from = Math.max(0, pool.length - run.meta.previous_seat_reviewers);
	return [...pool.slice(from).map((generation) => generation.name), ...standing, "seat-0"];
}

function init(dir, options) {
	if (existsSync(join(dir, "run.dd.json"))) refuse(`${dir} already holds a run`);
	if (isBlank(options.goal)) refuse('init needs --goal "<the human\'s words>"');
	if (options.generations && options.minutes) refuse("give --generations or --minutes, not both");
	const count = (value, flag, least) => {
		const number = Number(value);
		return Number.isInteger(number) && number >= least
			? number
			: refuse(`${flag} needs a whole number of at least ${least}, got "${value}"`);
	};
	const doc = readJson(join(SKILL, "templates/run.json"));
	const meta = section(doc, "meta");
	meta.name = basename(dir);
	meta.goal = options.goal;
	meta.seat_0 = options.seat ?? "";
	if (options.minutes) {
		meta.budget_kind = "minutes";
		meta.budget = count(options.minutes, "--minutes", 1);
	} else if (options.generations) {
		meta.budget = count(options.generations, "--generations", 1);
	}
	if (options.previous) meta.previous_seat_reviewers = count(options.previous, "--previous", 0);
	section(doc, "human_said").push({
		id: "hs-0001",
		when: new Date().toISOString(),
		words: options.goal,
		about: "the goal",
	});
	if (options.passes) meta.max_passes = count(options.passes, "--passes", 1);
	(options.maker ?? ["omp"]).forEach((spec, index) => {
		const [harness, model = "", rounds = "1", effort = ""] = spec.split(":");
		section(doc, "makers").push({
			id: `mk-${String(index + 1).padStart(4, "0")}`,
			harness,
			model,
			effort,
			rounds: count(rounds, "--maker rounds", 1),
		});
	});

	mkdirSync(dir, { recursive: true });
	const root = gitRoot(dir);
	if (!command("git", ["check-ref-format", `refs/tags/nci/${meta.name}/g001`], root).ok) {
		refuse(
			`"${meta.name}" can't be used in a git tag; name the run folder with letters, numbers and dashes`,
		);
	}
	if (command("git", ["tag", "--list", `nci/${meta.name}/*`], root).out !== "") {
		refuse(
			`this repository already has tags for a run named "${meta.name}"; give the run folder another name`,
		);
	}
	const schemas = pin(dir, SKILL, doc);
	mkdirSync(join(dir, "generations"), { recursive: true });
	mkdirSync(join(dir, "history"), { recursive: true });
	writeFileSync(
		join(dir, ".gitignore"),
		`# Pictures and films stay on this machine.\n${KEPT_OUT_OF_GIT.map((type) => `*.${type}\n`).join("")}`,
	);
	cpSync(join(SKILL, "templates/instructions.md"), join(dir, "instructions.md"));
	cpSync(join(SKILL, "templates/report.md"), join(dir, "report.md"));
	writeDoc(join(dir, "run.dd.json"), doc);
	const unmeasured = section(doc, "makers")
		.map(({ harness }) => harness)
		.filter((harness) => !canMeasure(harness));
	const warning =
		unmeasured.length > 0
			? `\nWARNING: nci can't measure seats on ${[...new Set(unmeasured)].join(", ")}; their calls, context and tokens will be unknown`
			: "";
	return `run ready: ${dir}\nits form: ${schemas}\nits own nci: ${ownSkill(dir)}\nnext: fill run.dd.json and write instructions.md (${page("start")}), then open g001 (${page("run")})${warning}`;
}

function open(dir, options) {
	if (isBlank(options.seat)) refuse("open needs --seat <seat>");
	const run = loadRun(dir);
	const last = run.generations.at(-1);
	const atWork = run.generations.filter((entry) => isOpen(entry) && !isWaiting(entry));
	const { part } = options;
	const inTheWay = atWork.find((entry) => !part || !partOf(entry) || partOf(entry) === part);
	if (inTheWay)
		refuse(
			`${inTheWay.name} is still open; close it first. Is it only waiting for something outside? nci wait. Is this another part of the work? Both need --part`,
		);
	const number = Number(options.number ?? nextNumber(run));
	if (!Number.isInteger(number) || number < nextNumber(run))
		refuse(`--number must be a whole number, ${nextNumber(run)} or more`);
	const budget = budgetSpent(run, number - 1);
	// A tool for work that is over helps nobody, so a spent budget stops a tool generation too.
	if (budget.spent)
		refuse(`the budget is used up (${budget.text}); raise meta/budget in run.dd.json to go on`);
	const paused = section(run.doc, "paused");
	if (paused && isBlank(options.said))
		refuse(
			`${run.meta.name} is on hold (${paused.why}); to go on give --said "<the human's words>"`,
		);
	const { problems, notes } = besideOthers(dir, gitRoot(dir), run.doc);
	if (isBlank(run.meta.commit_prefix) && checksMessages(gitRoot(dir)))
		notes.push(
			"this repository checks commit messages (a commit-msg hook), and the run has no meta/commit_prefix. If commits must name their job, set it now, before the seat commits",
		);
	refuseWith(`${run.meta.name} can't run beside the others yet (${page("beside")})`, problems);

	// With parts or a wait, several open in a row; the question is worth asking only once something has closed.
	const news = run.generations.some(
		(entry) => !isOpen(entry) && metaOf(entry).closed > metaOf(last).started,
	);
	const slowest = news || options.tool ? last && slowestAnswer(last, options, run) : undefined;
	if (!last && options.tool)
		refuse("the first generation does the work; nothing has been slow yet");

	const index = run.generations.length;
	const before = number - 1;
	const looksBack = before > 0 && before % LOOK_BACK === 0;
	if (looksBack && isBlank(options["on-track"]))
		refuse(
			`${before} generations are made: seat 0 rereads the goal and the human's words, looks at the whole, and gives --on-track "<are we still making the right thing?>"`,
		);
	const name = genId(number);
	const maker = makerFor(run, part ? turnsTaken(run, part) : before);
	const doc = readJson(join(formFolder(dir, run), "generation/template.json"));
	doc.dd.schema = run.doc.dd.schema.replace(/run$/, "generation");
	Object.assign(section(doc, "meta"), {
		run: run.meta.name,
		generation: name,
		seat: options.seat,
		...(part ? { part } : {}),
		harness: maker.harness,
		model: maker.model ?? "",
		// Both can change during a run, so each generation says who they were.
		...(isBlank(run.meta.seat_0) ? {} : { seat_0: run.meta.seat_0 }),
		...(isBlank(run.meta.pa) ? {} : { pa: run.meta.pa }),
		...(looksBack ? { on_track: options["on-track"] } : {}),
		started: new Date().toISOString(),
	});
	markPass(doc, { start: 1 });
	if (slowest) doc.sections.push({ name: "slowest", value: slowest });
	if (options.tool) {
		const { tool: must, costs: now, beat } = options;
		doc.sections.push({ name: "tool", value: { must, now, beat, after: "", met: "pending" } });
		Object.assign(section(doc, "work"), {
			focus: must,
			focus_from: "seat-0",
			against_best: "unchanged",
		});
	}
	if (section(run.doc, "finish")) {
		// The human asked for another round of a finished run.
		run.doc.sections = run.doc.sections.filter((entry) => entry.name !== "finish");
		writeDoc(run.path, run.doc);
	}
	if (paused) {
		run.meta.held_minutes = round((run.meta.held_minutes ?? 0) + minutesSince(paused.at));
		run.doc.sections = run.doc.sections.filter((entry) => entry.name !== "paused");
		const said = section(run.doc, "human_said");
		said.push({
			id: `hs-${String(said.length + 1).padStart(4, "0")}`,
			when: new Date().toISOString(),
			words: options.said,
			about: "going on after the hold",
		});
		writeDoc(run.path, run.doc);
	}
	const folder = join(dir, "generations", name);
	mkdirSync(folder);
	cpSync(join(dir, "instructions.md"), join(dir, "history", `instructions-${name}.md`));
	writeDoc(join(folder, "generation.dd.json"), doc);
	return `${name} open for ${options.seat} (${[maker.harness, maker.model].filter(Boolean).join(" ")})\nfolder: ${folder}\nreviewers: ${expectedReviewers(run, index, part).join(", ")}\nbudget before this one: ${budget.text}${isBlank(run.meta.commit_prefix) ? "" : `\ntell the seat: every commit begins with "${run.meta.commit_prefix.trim()} ${run.meta.name} ${name}"`}\nthe seat reads: ${page("make")}${options.tool ? ` and ${page("tool")}` : ""}\nits reviewers read: ${page("review")}${options.tool ? ` and ${page("tool")}` : ""}${notes.map((note) => `\nNOTE: ${note}`).join("")}`;
}

function pause(dir, options) {
	if (isBlank(options.why)) refuse('give --why "<why it waits, and for whom>"');
	const run = loadRun(dir);
	const atWork = run.generations.find((entry) => isOpen(entry) && !isWaiting(entry));
	if (atWork) refuse(`${atWork.name} is open; close it first`);
	const paused = section(run.doc, "paused");
	if (paused) paused.why = options.why;
	else
		run.doc.sections.push({
			name: "paused",
			value: { why: options.why, at: new Date().toISOString() },
		});
	writeDoc(run.path, run.doc);
	return `${run.meta.name} is on hold; other runs may now change what it changed. Commit run.dd.json and run.dd.md${commitAs(run, "on hold")}.`;
}

/** Lets the run go on while a generation stands in line for something it can't hurry. */
function wait(dir, options) {
	if (isBlank(options.why)) refuse('give --why "<what it waits for>"');
	const run = loadRun(dir);
	const generation = workingGeneration(run, options);
	const mark = section(generation.doc, "steps").at(-1)?.at ?? metaOf(generation).started;
	const already = Number(options.already ?? 0);
	if (!(already >= 0 && already <= minutesSince(mark)))
		refuse(`--already is at most ${minutesSince(mark)} minutes: the last step ended then`);
	Object.assign(metaOf(generation), {
		waiting: options.why,
		waiting_since: new Date(Date.now() - already * 60_000).toISOString(),
	});
	const late = unrecordedTime(generation);
	if (late)
		refuse(`${late}; or has it waited since then? --already ${Math.floor(minutesSince(mark))}`);
	writeDoc(generation.file, generation.doc);
	return `${generation.name} waits: ${options.why}\nIts seat stays open. The next generation may open now, on something that doesn't need this one's result.\nwhen it can go on: nci resume <run> --gen ${generation.name}`;
}

function resume(dir, options) {
	const run = loadRun(dir);
	const waiting = run.generations.filter(isWaiting);
	const generation = options.gen
		? waiting.find(({ name }) => name === options.gen)
		: waiting.length === 1
			? waiting[0]
			: undefined;
	if (!generation)
		refuse(
			waiting.length === 0
				? "no generation waits"
				: `say which with --gen: ${waiting.map(({ name }) => name).join(", ")}`,
		);
	const meta = metaOf(generation);
	const { waiting: why, waiting_since: since } = meta;
	const minutes = minutesSince(since);
	delete meta.waiting;
	delete meta.waiting_since;
	meta.waited_minutes = round((meta.waited_minutes ?? 0) + minutes);
	writeDoc(generation.file, generation.doc);
	record(dir, { gen: generation.name, kind: "wait", what: `waited: ${why}` }, minutes);
	return `${generation.name} goes on after ${minutes} minutes; tell ${meta.seat}`;
}

/** Everything the schema marks required that is still empty or pending. */
function blanks(doc, schema) {
	const missing = [];
	for (const [name, { required, shape }] of Object.entries(schema.sections)) {
		const value = section(doc, name);
		if (isBlank(value)) {
			if (required) missing.push(`${name} is empty`);
			continue;
		}
		const rows = shape.type === "array" ? value : [value];
		const fields = (shape.type === "array" ? shape.items : shape).required ?? [];
		for (const row of rows) {
			for (const field of fields) {
				if (isBlank(row[field])) {
					missing.push(
						`${[name, shape.type === "array" ? row.id : undefined, field].filter(Boolean).join("/")} is not filled in`,
					);
				}
			}
		}
	}
	return missing;
}

/** How a commit of this run begins, in a repository that wants every commit to name its job. */
const commitAs = (run, what) =>
	isBlank(run.meta.commit_prefix)
		? ""
		: ` as "${run.meta.commit_prefix.trim()} ${run.meta.name} ${what}"`;

/** Git runs a commit-msg hook only when it may be executed; core.hooksPath is already in the path git gives. */
function checksMessages(root) {
	const hook = resolve(
		root,
		command("git", ["rev-parse", "--git-path", "hooks/commit-msg"], root).out,
	);
	return existsSync(hook) && (statSync(hook).mode & 0o111) !== 0;
}

/** The commit a generation names, or undefined when it says git can't hold the work. */
const commitOf = (generation) => {
	const commit = section(generation.doc, "work")?.commit ?? "";
	return /^none\b/i.test(commit) ? undefined : commit;
};

/** Everything that still keeps a generation from closing. */
function closeProblems(dir, run, generation, refused = false) {
	const index = run.generations.indexOf(generation);
	const meta = metaOf(generation);
	const root = gitRoot(dir);
	const schema = readJson(join(formFolder(dir, run), "generation/schema.json"));
	const problems = blanks(generation.doc, schema);

	const invalid = ddocs("validate", generation.file);
	if (invalid) problems.push(`ddocs validate fails: ${invalid}`);

	const settled = schema.enums.check.gate_terminal;
	for (const check of section(generation.doc, "checks") ?? []) {
		if (!settled.includes(check.state))
			problems.push(`check ${check.id} is ${check.state}: ${check.claim}`);
	}

	const reviews = section(generation.doc, "reviews") ?? [];
	const seatFor = (reviewer) => {
		if (reviewer === "seat-0") return run.meta.seat_0;
		const made = run.generations.find((entry) => entry.name === reviewer);
		if (made) return metaOf(made).seat;
		return (section(run.doc, "special_seats") ?? []).find((seat) => seat.id === reviewer)?.seat;
	};
	for (const reviewer of expectedReviewers(run, index)) {
		// The latest row wins: a reviewer who asked for changes adds a second one.
		const review = reviews
			.filter((entry) => entry.as === reviewer && entry.pass === meta.passes)
			.at(-1);
		// What is refused needs seat 0's word, not everybody's.
		if (refused && reviewer !== "seat-0") continue;
		if (!review) {
			problems.push(`no review of pass ${meta.passes} from ${reviewer}`);
			continue;
		}
		if (review.verdict === "gone" && reviewer !== "seat-0") continue;
		const seat = seatFor(reviewer);
		if (review.seat === meta.seat) {
			problems.push(`${reviewer}'s review is by the seat that did the work`);
		} else if (!isBlank(seat) && review.seat !== seat) {
			problems.push(`${reviewer} is ${seat}, but that review is by ${review.seat}`);
		} else if (review.verdict !== "accept" && !refused) {
			problems.push(`${reviewer} has not accepted (${review.verdict})`);
		}
	}

	for (const artefact of section(generation.doc, "artefacts") ?? []) {
		if (!isBlank(artefact.path) && !existsSync(resolve(dirname(generation.file), artefact.path))) {
			problems.push(`artefact ${artefact.id} is missing: ${artefact.path}`);
		}
	}

	for (const tool of section(generation.doc, "tools_made") ?? []) {
		const places = [root, dir, dirname(generation.file)];
		if (!isBlank(tool.path) && !places.some((place) => existsSync(resolve(place, tool.path))))
			problems.push(`tool ${tool.id} is missing: ${tool.path}`);
		// Only the run's own tools count their use, and only since a run has count-use.
		const own = places
			.map((place) => resolve(place, tool.path ?? ""))
			.find((path) => dirname(path) === resolve(dir, "tools") && existsSync(path));
		if (
			own &&
			existsSync(join(dir, "tools/count-use")) &&
			!readFileSync(own, "utf8").includes("count-use")
		) {
			problems.push(
				`tool ${tool.id} doesn't count its use: it first runs ${join(dir, "tools/count-use")} ${basename(own).replace(/\.\w+$/, "")}`,
			);
		}
	}
	if (
		section(generation.doc, "tool")?.met === "yes" &&
		isBlank(section(generation.doc, "tools_made"))
	)
		problems.push("tool/met is yes, but tools_made lists no tool");

	const late = unrecordedTime(generation);
	if (late) problems.push(late);
	problems.push(...changedLocks(dir, run));

	const better = !refused && section(generation.doc, "work")?.against_best === "better";
	problems.push(...reportProblems(dir, better ? generation.name : undefined));

	const instructions = readFileSync(join(dir, "instructions.md"), "utf8");
	const opened = join(dir, "history", `instructions-${generation.name}.md`);
	const applied = (section(generation.doc, "instruction_changes") ?? []).some(
		(change) => change.outcome === "applied" && change.action !== "none",
	);
	if (applied && existsSync(opened) && readFileSync(opened, "utf8") === instructions) {
		problems.push(
			"an instruction change is marked applied, but instructions.md hasn't changed since this generation opened",
		);
	}
	const words = instructions.split(/\s+/).filter(Boolean).length;
	if (words > run.meta.instructions_max_words) {
		problems.push(
			`instructions.md is ${words} words, over ${run.meta.instructions_max_words}; retire what is no longer needed`,
		);
	}

	const commit = commitOf(generation);
	if (
		!isBlank(commit) &&
		!command(
			"git",
			["rev-parse", "--verify", "--quiet", "--end-of-options", `${commit}^{commit}`],
			root,
		).ok
	) {
		problems.push(
			`work/commit "${commit}" is not a commit here (use "none: <why>" when git can't hold the work)`,
		);
	}
	return problems;
}

/** Where a generation's minutes went, biggest first: by the steps in its form, and by the commands it ran. */
function costs(dir, generation) {
	const steps = section(generation.doc, "steps") ?? [];
	const byKind = new Map();
	for (const step of steps) byKind.set(step.kind, (byKind.get(step.kind) ?? 0) + step.minutes);
	const list = (entries) =>
		entries
			.sort(([, a], [, b]) => b - a)
			.slice(0, 3)
			.map(([what, minutes]) => `${what} ${round(minutes)}m`)
			.join(", ") || "nothing recorded";
	const telemetry = join(dir, "telemetry.json");
	const numbers = existsSync(telemetry)
		? readJson(telemetry).generations[generation.name]?.own
		: undefined;
	const commands = Object.entries(numbers?.commands ?? {})
		.sort(([, a], [, b]) => b.busy_s - a.busy_s)
		.slice(0, 5)
		.map(([name, { calls, busy_s }]) => `${calls} with ${name} ${round(busy_s / 60)}m`);
	return [
		`cost most, by kind: ${list([...byKind])}`,
		`longest steps: ${list(steps.map((step) => [step.what.slice(0, 80), step.minutes]))}`,
		...(commands.length > 0
			? [
					`minutes in commands with each program (one command can hold several, so these overlap): ${commands.join(", ")}`,
				]
			: []),
	];
}

/** What seat 0 decides from: the state of the pass, and every verdict word for word. */
/** The generation to look at: an open one if there is, else the last. */
const shownGeneration = (run, options) =>
	options.gen
		? run.generations.find(({ name }) => name === options.gen)
		: run.generations.some(isOpen)
			? openGeneration(run)
			: run.generations.at(-1);

function brief(dir, options) {
	const generation = shownGeneration(loadRun(dir), options);
	const said = (section(generation?.doc ?? { sections: [] }, "reviews") ?? [])
		.filter((review) => review.pass === metaOf(generation).passes)
		.map((review) => `\n${review.as}: ${review.verdict}\n${review.work}`);
	return [show(dir, options), ...said].join("\n");
}

function show(dir, options) {
	const run = loadRun(dir);
	const generation = shownGeneration(run, options);
	if (!generation)
		refuse(options.gen ? `there is no ${options.gen}` : "no generation was ever opened");
	const meta = metaOf(generation);
	const work = section(generation.doc, "work") ?? {};
	const root = gitRoot(dir);
	const until = isBlank(meta.closed) ? [] : [`--until=${meta.closed}`];
	const log = command(
		"git",
		["log", "--format=%h %s", `--since=${meta.started}`, ...until],
		root,
	).out;
	const commits = log ? log.split("\n") : [];
	const reviews = (section(generation.doc, "reviews") ?? []).filter(
		(review) => review.pass === meta.passes,
	);
	const problems = isBlank(meta.closed) ? closeProblems(dir, run, generation) : [];
	const slowest = section(generation.doc, "slowest");
	return [
		`${generation.name}  ${isBlank(meta.closed) ? `open ${minutesSince(meta.started)}m` : `${meta.minutes}m`}  pass ${meta.passes}  ${meta.seat}${isTool(generation) ? "  makes a tool" : ""}`,
		`focus: ${work.focus || "not written"}`,
		`against the best: ${work.against_best ?? "pending"}; done: ${work.done ?? "pending"}`,
		...costs(dir, generation),
		...(slowest ? [`number one slowdown before it: ${slowest.what} (${slowest.costs})`] : []),
		`reviews of pass ${meta.passes}: ${reviews.map((review) => `${review.as} ${review.verdict}`).join(", ") || "none"}`,
		`commits in the repository since it opened: ${commits.length}${commits
			.slice(0, 5)
			.map((line) => `\n  ${line.slice(0, 100)}`)
			.join("")}`,
		...(problems.length > 0
			? [`missing before it can close:\n${problems.map((problem) => `  - ${problem}`).join("\n")}`]
			: []),
	].join("\n");
}

/** Adds a row to a list of the run, and makes the list if an older run has none. */
function addRow(doc, name, prefix, row) {
	if (!section(doc, name)) doc.sections.push({ name, value: [] });
	const rows = section(doc, name);
	const taken = new Set(rows.map(({ id }) => id));
	let number = rows.length + 1;
	const idFor = (value) => `${prefix}-${String(value).padStart(4, "0")}`;
	while (taken.has(idFor(number))) number += 1;
	rows.push({ id: idFor(number), ...row });
}

const hashOf = (path) => `sha256:${createHash("sha256").update(readFileSync(path)).digest("hex")}`;

/** Locked files that are no longer what the human accepted. One that isn't on this machine says nothing. */
const changedLocks = (dir, run) =>
	(section(run.doc, "locked") ?? [])
		.filter(({ file, hash }) => file && /^sha256:[0-9a-f]{64}$/.test(hash ?? ""))
		.filter(({ file }) => existsSync(resolve(dir, file)))
		.filter(({ file, hash }) => hashOf(resolve(dir, file)) !== hash)
		.map(({ id, what }) => `locked ${id} has changed since the human accepted it: ${what}`);

/** The human accepted something: their words, the exact file, and the best from here on. */
function accept(dir, options) {
	const run = loadRun(dir);
	const missing = ["gen", "what", "file", "said"].filter((name) => isBlank(options[name]));
	refuseWith(
		"an acceptance needs",
		missing.map((name) => `--${name}`),
	);
	const generation = run.generations.find(({ name }) => name === options.gen);
	if (!generation) refuse(`there is no ${options.gen}`);
	const path = [resolve(options.file), resolve(dir, options.file)].find(existsSync);
	if (!path) refuse(`no such file: ${options.file}`);
	const inside = relative(realpathSync(dir), realpathSync(path));
	const file = inside.startsWith("..") || isAbsolute(inside) ? path : inside;
	const hash = hashOf(path);
	const now = new Date().toISOString();
	const words = section(run.doc, "human_said") ?? [];
	if (!words.some((row) => row.words === options.said))
		addRow(run.doc, "human_said", "hs", { when: now, words: options.said, about: options.what });
	const lock = { what: options.what, file, hash, said: options.said };
	// Accepted again after a change: the new state counts, not the old one beside it.
	const earlier = (section(run.doc, "locked") ?? []).find((row) => row.file === file);
	if (earlier) Object.assign(earlier, lock);
	else addRow(run.doc, "locked", "lk", lock);
	const part = partOf(generation);
	const best = { generation: generation.name, artefact: file, why: options.said };
	if (part) {
		const known = (section(run.doc, "parts") ?? []).find(({ name }) => name === part);
		if (known) Object.assign(known, best);
		else addRow(run.doc, "parts", "pt", { name: part, ...best });
	} else {
		Object.assign(section(run.doc, "best"), best);
	}
	writeDoc(run.path, run.doc);
	return `accepted and locked: ${options.what}, ${file}\nthe best ${part ? `of ${part}` : "so far"}: ${generation.name}. It is left alone now, until somebody sees a fault in it the way it is really used.\ntell every open seat what the human said`;
}

/** The generations whose seats an open one, or the next, still needs as reviewers. */
function stillReviewing(run) {
	const needing = run.generations.flatMap((entry, index) => (isOpen(entry) ? [index] : []));
	const parts = new Set(run.generations.map(partOf));
	return new Set([
		...needing.flatMap((index) => expectedReviewers(run, index)),
		...[...parts].flatMap((part) => expectedReviewers(run, run.generations.length, part)),
	]);
}

function close(dir, options) {
	const run = loadRun(dir);
	const generation = workingGeneration(run, options);
	const refused = !isBlank(options.refused);
	if (refused) {
		const work = section(generation.doc, "work");
		if (isBlank(work.against_best)) work.against_best = "worse";
		if (isBlank(work.done)) work.done = "no";
	}
	refuseWith(`${generation.name} cannot close yet`, closeProblems(dir, run, generation, refused));
	const neededBefore = stillReviewing(run);
	const meta = metaOf(generation);
	const root = gitRoot(dir);
	const commit = commitOf(generation);
	const inGit = commit !== undefined;

	const tag = `nci/${run.meta.name}/${generation.name}`;
	if (inGit) {
		const tagged = command("git", ["tag", tag, commit], root);
		const same = () =>
			command("git", ["rev-parse", `${tag}^{commit}`], root).out ===
			command("git", ["rev-parse", `${commit}^{commit}`], root).out;
		if (!tagged.ok && !same()) refuse(`could not tag ${commit} as ${tag}: ${tagged.err}`);
	}
	if (refused) {
		meta.refused = options.refused;
		const seen = (section(generation.doc, "artefacts") ?? []).at(-1)?.path;
		addRow(run.doc, "tried", "tr", {
			what: section(generation.doc, "work").focus,
			looked_like: seen ? join("generations", generation.name, seen) : "",
			refused_because: options.refused,
			generation: generation.name,
		});
		writeDoc(run.path, run.doc);
	}
	markPass(generation.doc, {});
	noteSession(generation.doc);
	meta.closed = new Date().toISOString();
	meta.minutes = minutesSince(meta.started);
	writeDoc(generation.file, generation.doc);
	// Its reviewers worked too since they were last measured.
	const age = run.generations.length - run.generations.indexOf(generation);
	refreshPage(dir, age + run.meta.previous_seat_reviewers);
	const neededNow = stillReviewing(run);
	const retired = run.generations.filter(
		(entry) => neededBefore.has(entry.name) && !neededNow.has(entry.name),
	);
	const budget = budgetSpent(run);
	return [
		worthWarning(run, generation),
		wishText(run),
		`${generation.name} closed${refused ? " as refused, and noted in tried; the earlier one stays," : ""} after ${meta.minutes} minutes${meta.waited_minutes ? ` (${meta.waited_minutes} of them waiting)` : ""}${inGit ? `, tagged ${tag}` : ", not in git"}; now commit the run folder${commitAs(run, `${generation.name} closed`)}`,
		retired.length > 0
			? `no longer needed for review: ${retired.map((entry) => `${metaOf(entry).seat} (${entry.name})`).join(", ")}`
			: undefined,
		budget.spent
			? `budget used up (${budget.text}): look at the whole once more, then finish the run: ${page("close")}`
			: `is it done, or is something still weak? ${page("close")}\n${costs(dir, generation).join("\n")}\nnumber one slowdown: name it, and have a new seat fix it now, or say why not: ${page("slowest")}\nnext${partOf(generation) ? ` in ${partOf(generation)}` : ""}: ${genId(nextNumber(run))} on ${makerText(run, turnsTaken(run, partOf(generation)))} (${budget.text} used)`,
	]
		.filter(Boolean)
		.join("\n");
}

function finish(dir, options) {
	const run = loadRun(dir);
	const problems = [];
	const reasons = ["done", "budget", "stopped"];
	if (!reasons.includes(options.why)) problems.push(`give --why, one of: ${reasons.join(", ")}`);
	const budget = budgetSpent(run);
	if (options.why === "budget" && !budget.spent)
		problems.push(`the budget isn't used up (${budget.text})`);
	if (isBlank(options.look))
		problems.push('give --look "<what the last look at the whole showed, and what is still weak>"');
	if (isBlank(options.judge)) problems.push('give --judge "<what the human still has to judge>"');

	if (run.generations.length === 0) problems.push("no generation was ever opened");
	for (const { name } of run.generations.filter(isOpen))
		problems.push(`${name} is still open; close it first`);

	problems.push(...reportProblems(dir));
	const report = join(dir, "report.md");
	if (existsSync(report)) {
		for (const part of emptyParts(readFileSync(report, "utf8")))
			problems.push(`report.md says nothing under "${part}"; write "None" if that is the answer`);
	}
	const loose = command("git", ["status", "--porcelain", "--", "."], dir).out;
	if (loose)
		problems.push(`not committed yet in the run folder:\n${loose.replace(/^/gm, "      ")}`);
	refuseWith(`${run.meta.name} cannot finish yet`, problems);

	const finished = {
		why: options.why,
		look: options.look,
		judge: options.judge,
		at: new Date().toISOString(),
	};
	const before = section(run.doc, "finish");
	if (before) Object.assign(before, finished);
	else run.doc.sections.push({ name: "finish", value: finished });
	writeDoc(run.path, run.doc);
	refreshPage(dir);
	const seats = [
		...run.generations
			.slice(-Math.max(1, run.meta.previous_seat_reviewers))
			.map((generation) => metaOf(generation).seat),
		...(section(run.doc, "special_seats") ?? [])
			.map((seat) => seat.seat)
			.filter((seat) => !isBlank(seat)),
	];
	const wishes = wishText(run);
	return `${run.meta.name} finished (${options.why}) after ${budget.text}\nclose these seats: ${seats.join(", ")}\nnow commit run.dd.json, run.dd.md and index.html${commitAs(run, "finished")}, then send the human ${report} and what they still have to judge${wishes ? `\nsend the prime what is still open, so that it outlives this run; ${wishes}` : ""}`;
}

/**
 * The form is the run's to change, and such a change goes along: what the run changed since it got its form,
 * put into the newer one. Only when both changed the same lines does somebody have to look.
 */
function mergedForms(own, skill, forms) {
	return ["generation/schema.json", "generation/template.json", "run/schema.json"].flatMap(
		(file) => {
			const path = join(forms, file);
			const start = join(own, "schemas/nci", file);
			if (readFileSync(path).equals(readFileSync(start))) return [];
			const { ok, out } = command(
				"git",
				["merge-file", "-p", path, start, join(skill, "schemas/nci", file)],
				forms,
			);
			try {
				if (ok) return [{ path, text: `${JSON.stringify(JSON.parse(out), null, "\t")}\n` }];
			} catch {
				// Merged line by line it can stop being JSON; then it is a clash too.
			}
			return [
				{
					clash: `this run and the new nci both changed ${path} in the same place; make the two agree first`,
				},
			];
		},
	);
}

function update(dir, options) {
	const run = loadRun(dir);
	const atWork = run.generations.find((entry) => isOpen(entry) && !isWaiting(entry));
	if (atWork && isBlank(options.why))
		refuse(
			`${atWork.name} is open; move the run between generations, or say with --why what makes it safe now`,
		);
	const skill = installedSkill(dir);
	const own = ownSkill(dir);
	if (!skill) refuse("no nci is installed on this machine");
	const merged = existsSync(own) ? mergedForms(own, skill, formFolder(dir, run)) : [];
	if (existsSync(own)) {
		if (sameSkill(own, skill)) return `${run.meta.name} already has the installed nci`;
		const loose = command("git", ["diff", "--name-only", "HEAD", "--", own], dir).out;
		refuseWith("moving would lose changes", [
			...merged.filter(({ clash }) => clash).map(({ clash }) => clash),
			...(loose ? [`not committed: ${loose.replaceAll("\n", ", ")}`] : []),
		]);
	}
	pin(dir, skill, run.doc);
	for (const { path, text } of merged) writeFileSync(path, text);
	// ddocs can't add a row to a list the document never had, so a newer form's lists start here, empty.
	for (const { name, value } of readJson(join(skill, "templates/run.json")).sections)
		if (Array.isArray(value) && !section(run.doc, name)) run.doc.sections.push({ name, value });
	if (!existsSync(join(dir, "report.md")))
		cpSync(join(skill, "templates/report.md"), join(dir, "report.md"));
	writeDoc(run.path, run.doc);
	return `${run.meta.name} now has the installed nci; commit its folder and ${formFolder(dir, run)}${commitAs(run, "moved to the installed nci")}, and tell every open seat to read its page again`;
}

/** Hands a command to the run's own nci, if this isn't it. */
function handOver(dir) {
	const own = join(ownSkill(dir), "tools/nci.mjs");
	if (SKILL === ownSkill(dir) || !existsSync(own)) return false;
	const args = [...process.execArgv, own, ...process.argv.slice(2)];
	const result = spawnSync(process.execPath, args, { stdio: "inherit" });
	if (result.error) refuse(`the run's own nci could not run: ${result.error.message}`);
	process.exitCode = result.status ?? 1;
	return true;
}

const remakePage = (dir) => `made ${writePage(dir, loadRun(dir))}`;

function measureAll(dir) {
	const missing = measure(dir, loadRun(dir));
	return [...missing.map((what) => `not measured: ${what}`), remakePage(dir)].join("\n");
}

/** What the run asked of tools it doesn't own, and what is still to do about each. None of it ever stops a run. */
function wishLines(run) {
	return (section(run.doc, "wishes") ?? []).flatMap((wish) => {
		const hits = new Set((wish.hit_by ?? "").match(/g\d{3,}/g));
		const what = `${wish.id} ${wish.kind}, ${wish.tool}: ${wish.needed} (${wish.cost}; ${[...hits].join(", ")})`;
		if (!isBlank(wish.answer))
			return isBlank(wish.helped) ? [`${what}\n    answered: ${wish.answer}; did it help?`] : [];
		if (!isBlank(wish.sent)) {
			const days = Math.floor(minutesSince(wish.sent) / 1440);
			return [
				`${what}\n    no answer yet from ${wish.to || "its owner"}, sent ${days > 0 ? `${days} days ago` : "today"}`,
			];
		}
		return wish.kind === "wish" && hits.size < 2
			? [`${what}\n    wait: send it when a second generation hits it`]
			: [`${what}\n    SEND IT: ${wish.kind === "fault" ? "to the tool's owner" : "to the prime"}`];
	});
}

const wishText = (run) => {
	const lines = wishLines(run);
	return lines.length > 0
		? `wishes for shared tools (${page("slowest")}):\n${lines.map((line) => `  ${line}`).join("\n")}`
		: undefined;
};

function makerText(run, index) {
	const maker = makerFor(run, index);
	return [maker.harness, maker.model, maker.effort].filter(Boolean).join(" ");
}

function status(dir) {
	const run = loadRun(dir);
	const lines = [
		`${run.meta.name}: ${budgetSpent(run).text}; best so far: ${section(run.doc, "best")?.generation || "not set"}`,
	];
	const byMaker = new Map();
	const byFocus = new Map();
	const installed = installedSkill(dir);
	if (existsSync(ownSkill(dir)) && installed && !sameSkill(ownSkill(dir), installed))
		lines.push(
			"the installed nci is a different version; between generations, nci update moves this run to it",
		);
	const hold = section(run.doc, "paused");
	if (hold) lines.push(`on hold since ${hold.at}: ${hold.why}`);
	lines.push(...scopeLines(run.doc));
	const wishes = wishText(run);
	if (wishes) lines.push(wishes);
	const ended = section(run.doc, "finish");
	if (ended) lines.push(`finished (${ended.why}); still to judge: ${ended.judge}`);
	for (const generation of run.generations) {
		const meta = metaOf(generation);
		const steps = section(generation.doc, "steps") ?? [];
		const byKind = new Map();
		for (const step of steps) byKind.set(step.kind, (byKind.get(step.kind) ?? 0) + step.minutes);
		const work = section(generation.doc, "work");
		const result = meta.refused ? "refused" : (work?.against_best ?? "pending");
		const done = work?.done === "yes" ? ", called done" : "";
		const maker = [meta.harness, meta.model].filter(Boolean).join(" ");
		const split = [...byKind].map(([kind, minutes]) => `${kind} ${round(minutes)}m`).join(", ");
		lines.push(
			`${generation.name}  ${meta.closed ? `${meta.minutes}m` : isWaiting(generation) ? `waits ${minutesSince(meta.waiting_since)}m (${meta.waiting})` : "open"}  ${isTool(generation) ? `a tool, number ${{ yes: "met", no: "not met" }[section(generation.doc, "tool").met] ?? "not measured yet"}` : `${result}${done}`}  ${maker}  ${meta.seat}  ${meta.passes} pass${meta.passes === 1 ? "" : "es"}  ${split}`,
		);
		const inherited = section(generation.doc, "inherited") ?? [];
		const count = (result) => inherited.filter((entry) => entry.result === result).length;
		lines.push(
			`  inherited: ${count("helped")} helped, ${count("unused")} unused, ${count("hurt")} hurt; gift: ${section(generation.doc, "experience")?.gift || "not yet"}`,
		);
		const warning = worthWarning(run, generation);
		if (warning) lines.push(`  ${warning}`);
		if (!meta.closed || isTool(generation)) continue;
		const tally = (totals, key) => {
			const total = totals.get(key) ?? { count: 0, minutes: 0, better: 0, unchanged: 0, done: 0 };
			total.count += 1;
			total.minutes += meta.minutes;
			if (result === "better") total.better += 1;
			if (result === "unchanged") total.unchanged += 1;
			if (done) total.done += 1;
			totals.set(key, total);
		};
		tally(byMaker, maker);
		tally(byFocus, work?.focus_from ?? "pending");
	}
	// Leaving good work alone isn't a failure to improve, so it is counted apart.
	const results = ({ better, unchanged, done }) =>
		`${better} better, ${unchanged} left as it was, ${done} called done`;
	for (const [maker, total] of byMaker) {
		lines.push(
			`${maker}: ${total.count} closed, ${(total.minutes / total.count).toFixed(1)}m each, ${results(total)}`,
		);
	}
	for (const [from, total] of byFocus) {
		lines.push(`focus chosen by ${from}: ${total.count} closed, ${results(total)}`);
	}
	const parts = new Set(run.generations.map(partOf).filter(Boolean));
	for (const part of parts) {
		const best = (section(run.doc, "parts") ?? []).find(({ name }) => name === part);
		lines.push(
			`part ${part}: ${turnsTaken(run, part)} generations; accepted: ${best ? `${best.generation} (${best.artefact})` : "nothing yet"}; next on ${makerText(run, turnsTaken(run, part))}`,
		);
	}
	if (parts.size === 0) lines.push(`next generation runs on: ${makerText(run, turnsTaken(run))}`);
	return lines.join("\n");
}

try {
	// Everything after -- is the command nci time runs, and is never parsed here.
	const argv = process.argv.slice(2);
	const split = argv.indexOf("--");
	const { values, positionals } = parseArgs({
		args: split < 0 ? argv : argv.slice(0, split),
		allowPositionals: true,
		options: {
			goal: { type: "string" },
			generations: { type: "string" },
			minutes: { type: "string" },
			previous: { type: "string" },
			maker: { type: "string", multiple: true },
			passes: { type: "string" },
			kind: { type: "string" },
			what: { type: "string" },
			seat: { type: "string" },
			todo: { type: "string" },
			slowest: { type: "string" },
			costs: { type: "string" },
			leave: { type: "string" },
			tool: { type: "string" },
			beat: { type: "string" },
			said: { type: "string" },
			gen: { type: "string" },
			already: { type: "string" },
			part: { type: "string" },
			file: { type: "string" },
			refused: { type: "string" },
			number: { type: "string" },
			"on-track": { type: "string" },
			why: { type: "string" },
			look: { type: "string" },
			judge: { type: "string" },
			wake: { type: "boolean" },
			help: { type: "boolean", short: "h" },
		},
	});
	const [verb, target] = positionals;
	const run = {
		init,
		open,
		lap,
		time,
		ready,
		pass,
		wait,
		resume,
		close,
		accept,
		finish,
		pause,
		status,
		show,
		brief,
		update,
		measure: measureAll,
		page: remakePage,
	}[verb];
	if (values.help || !run || !target) {
		console.log(USAGE);
		process.exitCode = values.help ? 0 : 2;
	} else {
		const dir = runDir(target);
		if (verb === "init" || verb === "update" || !handOver(dir))
			console.log(run(dir, values, split < 0 ? [] : argv.slice(split + 1)));
	}
} catch (error) {
	if (!(error instanceof Refusal) && !String(error.code).startsWith("ERR_PARSE_ARGS")) throw error;
	console.error(`nci: ${error.message}`);
	process.exitCode = 1;
}
