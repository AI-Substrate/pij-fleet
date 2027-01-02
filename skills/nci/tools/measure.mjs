// Fills a run's telemetry.json through Unisphere: what each seat called, and what each request cost.
// This never reads a session log itself. It finds the files, hands them to Unisphere, and cuts the answer into passes.
import { spawnSync } from "node:child_process";
import {
	appendFileSync,
	constants,
	copyFileSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	rmSync,
	writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { basename, join } from "node:path";
import { turnsOf } from "./turns.mjs";

/** Older ones count Codex tokens twice and miss its failures. */
const OLDEST = [0, 2, 0];
const ADAPTERS = { claude: "claude-code", codex: "codex" };
const KINDS = {
	shell: "shell",
	"image-view": "picture",
	"file-read": "read",
	"file-write": "write",
	wait: "sleep",
};
const REQUESTS =
	"select source, ts_ms as at, model, input, coalesce(cache_read,0) as cache_read, coalesce(cw_1h,0)+coalesce(cw_5m,0) as cache_write, coalesce(cw_1h,0) as cache_write_1h, output from calls_v where ts_ms is not null order by ts_ms";
const COMMANDS_FILE = "commands.jsonl";

const section = (doc, name) => doc.sections.find((entry) => entry.name === name)?.value;
const sum = (rows, key) => rows.reduce((total, row) => total + (row[key] ?? 0), 0);
const iso = (at) => new Date(at).toISOString();

/** Whether Unisphere can tell nci what a seat on this harness did. */
export const canMeasure = (harness) => harness in ADAPTERS;

class Unmeasured extends Error {}

function run(bin, args, cwd) {
	const result = spawnSync(bin, args, {
		cwd,
		encoding: "utf8",
		maxBuffer: 1 << 30,
		timeout: 60_000,
	});
	if (result.error) throw new Unmeasured(`${bin} could not run: ${result.error.message}`);
	return result;
}

function json(bin, args, cwd) {
	const { stdout, stderr } = run(bin, args, cwd);
	try {
		return JSON.parse(stdout);
	} catch {
		throw new Unmeasured(`${bin} gave no answer: ${stderr.trim().slice(0, 200)}`);
	}
}

function checkVersion() {
	const version = json("unisphere", ["--version", "--json"]).data?.version ?? "";
	const parts = version.split(".").map(Number);
	const differs = OLDEST.findIndex((part, index) => parts[index] !== part);
	if (differs >= 0 && !(parts[differs] > OLDEST[differs]))
		throw new Unmeasured(`unisphere is ${version || "too old"}; this needs ${OLDEST.join(".")}`);
}

/** Codex keeps its logs by day, and pij doesn't know the file. */
function codexLog(session) {
	const root = join(process.env.CODEX_HOME ?? join(homedir(), ".codex"), "sessions");
	if (!existsSync(root)) return undefined;
	const found = readdirSync(root, { recursive: true }).find((file) =>
		file.endsWith(`${session}.jsonl`),
	);
	return found && join(root, found);
}

/** Every log a seat has written, with the harness that wrote it. */
function logsOf(seat) {
	const { stdout, status } = run("pij", ["sessions", "--history", "--seat", seat, "--json"]);
	if (status !== 0) return [];
	const sessions = JSON.parse(stdout).data?.history?.[0]?.sessions ?? [];
	const logs = new Map();
	for (const { harness, session, transcript } of sessions) {
		if (!ADAPTERS[harness] || logs.has(session)) continue;
		const path = transcript ?? (harness === "codex" ? codexLog(session) : undefined);
		if (path && existsSync(path)) logs.set(session, { adapter: ADAPTERS[harness], path, seat });
	}
	return [...logs.values()];
}

/** The model requests of all these logs, by log file name. Each request comes once. */
function requestsOf(logs) {
	const work = mkdtempSync(join(tmpdir(), "nci-unisphere-"));
	try {
		const roots = new Set();
		for (const { adapter, path } of logs) {
			// prep finds logs only where the harness would have put them.
			const root = join(work, "logs", adapter);
			const folder = join(root, adapter === "codex" ? "2000/01/01" : "run");
			mkdirSync(folder, { recursive: true });
			copyFileSync(path, join(folder, basename(path)), constants.COPYFILE_FICLONE);
			roots.add(`${adapter}=${root}`);
		}
		const target = join(work, "out");
		json("unisphere", [
			"prep",
			"--target",
			target,
			"--no-default-roots",
			...[...roots].flatMap((root) => ["--root", root]),
			"--json",
		]);
		const query = (sql) => json("duckdb", ["-json", "-init", "views.sql", "-c", sql], target);
		const byLog = new Map();
		for (const row of query(REQUESTS)) {
			const name = basename(row.source);
			byLog.set(name, [...(byLog.get(name) ?? []), row]);
		}
		return byLog;
	} finally {
		rmSync(work, { recursive: true, force: true });
	}
}

function callsOf({ adapter, path }) {
	const answer = json("unisphere", [
		"tools",
		"list",
		"--source",
		path,
		"--source-adapter",
		adapter,
		"--columns",
		"started_at,ended_at,tool_name,tool_family,status,command",
		"--include-content",
		"--max-source-bytes",
		"1073741824",
		"--limit",
		"100000",
		"--json",
	]);
	if (!answer.ok || answer.data?.schema_version !== 1) return undefined;
	return answer.data.rows.map(({ fields }) => ({
		start: Date.parse(fields.started_at),
		end: fields.ended_at ? Date.parse(fields.ended_at) : undefined,
		kind: KINDS[fields.tool_family] ?? "other",
		failed: fields.status === "failed",
		status: fields.status ?? "unknown",
		command: fields.command,
	}));
}

/** The seconds, up to `limit`, in which at least one of these calls was running: calls can run side by side. */
function busy(calls, limit) {
	let total = 0;
	let until = Number.NEGATIVE_INFINITY;
	for (const call of calls.toSorted((a, b) => a.start - b.start)) {
		const { start } = call;
		const end = Math.min(call.end ?? start, limit);
		if (end <= until) continue;
		total += end - Math.max(start, until);
		until = end;
	}
	return Math.round(total / 100) / 10;
}

/** Shell words that say nothing about what the work spends its time on. */
const PLUMBING = new Set(
	"cd echo printf for do done if then else fi while set export cat head tail grep rg sed cut sort uniq wc tr ls find mkdir cp mv rm ln touch test true sleep date awk jq xargs tee kill wait bash sh python python3 node".split(
		" ",
	),
);

/**
 * A command without the text it carries: quoted sentences and the bodies of files only mention programs.
 * The body of a shell script stays, because agents write one and run it in the same breath.
 */
const withoutText = (command) =>
	command
		.replace(
			/^(.*)<<-?[ \t]*(['"]?)(\w+)\2(.*)\n([\s\S]*?)\n[ \t]*\3[ \t]*$/gm,
			(_, before, _quote, tag, after, body) =>
				/sh$/i.test(tag) || /\.sh\b|\b(ba|z)?sh\s*$/.test(before)
					? `${before}${after}\n${withoutText(body)}`
					: `${before}${after}`,
		)
		.replace(/(\b(?:ba|z)?sh -l?c\s+)?('[^']*'|"(?:\\.|[^"\\])*")/g, (quoted, shell) =>
			shell ? ` ; ${quoted.slice(shell.length + 1, -1)} ; ` : /\s/.test(quoted) ? "''" : quoted,
		);

/** The programs a command starts, by name only: no paths, options or text, which can be private. */
export function programs(command) {
	const names = withoutText(command)
		.replace(/\d*>&\d*|&>/g, " ")
		.split(/\|\||&&|[;|&\n()]/)
		.flatMap((part) => {
			const words = part.trim().split(/\s+/);
			while (
				/^\w+=/.test(words[0] ?? "") ||
				["do", "then", "else", "time", "nice"].includes(words[0])
			)
				words.shift();
			const script = /^(.*\/)?(python3?|node|bash|sh)$/.test(words[0] ?? "") && words[1];
			const name = basename((script || words[0] || "").replace(/["']/g, ""));
			if (!/^\w[\w.+-]*$/.test(name) || PLUMBING.has(name)) return [];
			const verb = /^(\.\/.*|git|just|ddocs|pij)$/.test(words[0]) ? words[1] : "";
			const help = words.includes("--help") ? " --help" : "";
			return [`${name}${/^[a-z][a-z-]{1,15}$/.test(verb ?? "") ? ` ${verb}` : ""}${help}`];
		});
	return [...new Set(names)];
}

/** The run's own tools a command runs, once for each time; reading or editing one doesn't count. */
const toolsRun = (command, tools) =>
	tools.flatMap(({ name, runs }) => [...withoutText(command).matchAll(runs)].map(() => name));

const tally = (rows, names) => {
	const counts = {};
	for (const row of rows) for (const name of names(row)) counts[name] = (counts[name] ?? 0) + 1;
	return counts;
};

const tokensOf = (requests) => ({
	uncached_input: sum(requests, "input"),
	cache_read: sum(requests, "cache_read"),
	cache_write: sum(requests, "cache_write"),
	cache_write_1h: sum(requests, "cache_write_1h"),
	output: sum(requests, "output"),
});

const promptOf = (request) => request.input + request.cache_read + request.cache_write;

const contextAt = (requests, at) => {
	const last = requests.findLast((request) => request.at < at);
	return last && promptOf(last);
};

/** What a seat did from `start` up to `end`. A call belongs to the window it starts in. */
function measureWindow({ calls, requests }, start, end, tools) {
	const asked = requests.filter(({ at }) => at >= start && at < end);
	const models = [...new Set(asked.map(({ model }) => model ?? "unknown"))];
	const numbers = {
		start: iso(start),
		end: iso(end),
		wall_s: Math.round((end - start) / 100) / 10,
		requests: asked.length,
		context_at_end: contextAt(requests, end),
		tokens: tokensOf(asked),
		by_model: Object.fromEntries(
			models.map((model) => {
				const own = asked.filter((row) => (row.model ?? "unknown") === model);
				// Some models charge more for every request over a certain size.
				return [model, { ...tokensOf(own), largest_prompt: Math.max(...own.map(promptOf)) }];
			}),
		),
	};
	if (!calls) return numbers;
	const made = calls.filter((call) => call.start >= start && call.start < end);
	const shell = made.filter(({ command }) => command);
	const longest = Object.entries(tally(shell, ({ command }) => programs(command)))
		.map(([name, count]) => {
			const ran = shell.filter(({ command }) => programs(command).includes(name));
			return [name, { calls: count, busy_s: busy(ran, end) }];
		})
		.sort(([, a], [, b]) => b.busy_s - a.busy_s)
		.slice(0, 12);
	return {
		...numbers,
		tool_calls: made.length,
		by_kind: tally(made, ({ kind }) => [kind]),
		failed: made.filter(({ failed }) => failed).length,
		tool_busy_s: busy(made, end),
		run_tools: tally(shell, ({ command }) => toolsRun(command, tools)),
		commands: Object.fromEntries(longest),
	};
}

/** Where each pass began and ended. Older forms only have their steps to say so. */
function passWindows(doc, end) {
	const meta = section(doc, "meta");
	const noted = section(doc, "passes") ?? [];
	if (noted.length > 0)
		return noted.map(({ n, started, reviewed }) => [
			n,
			Date.parse(started),
			reviewed ? Date.parse(reviewed) : end,
		]);
	const ends = [];
	for (const { pass, at } of section(doc, "steps") ?? []) {
		// A step can't belong to a pass that never began: g005 numbered its second one 3.
		const index = Math.min(pass, ends.length + 1) - 1;
		ends[index] = Math.max(ends[index] ?? 0, Date.parse(at));
	}
	return ends.map((to, index) => [index + 1, ends[index - 1] ?? Date.parse(meta.started), to]);
}

/** The run's own tools, by file name. */
function toolsOf(dir) {
	const folder = join(dir, "tools");
	return (existsSync(folder) ? readdirSync(folder, { withFileTypes: true }) : [])
		.filter((entry) => entry.isFile() && !["count-use", "small", "used.tsv"].includes(entry.name))
		.map(({ name: file }) => ({
			name: file.replace(/\.\w+$/, ""),
			// Agents write $R/tools/edge.py as often as the whole path, so only its end is matched.
			runs: new RegExp(
				`(?<=^|[\\s;&|(/])(?:python3?|node|bash|sh|\\$\\w+|uv run(?: \\S+)*?)\\s+["']?(?:[^\\s;&|"']*/)?${file.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}(?![\\w.])`,
				"gm",
			),
		}));
}

function measureMaker(generation, log, tools, now) {
	const { started, closed } = section(generation.doc, "meta");
	const start = Date.parse(started);
	const end = closed ? Date.parse(closed) : now;
	const window = (from, to) => measureWindow(log, from, to, tools);
	const last = Math.max(
		log.requests.at(-1)?.at ?? 0,
		...(log.calls ?? []).map((call) => call.end ?? call.start),
	);
	return {
		own: {
			...window(start, end),
			...(end - start >= 300_000
				? { context_after_5m: contextAt(log.requests, start + 300_000) }
				: {}),
		},
		passes: passWindows(generation.doc, end).map(([n, from, to]) => ({
			form_pass: n,
			...window(from, to),
		})),
		review_after_close: closed && last > end ? window(end, last + 1) : null,
	};
}

/** Seat 0 and its PA work between generations too, so theirs run from one opening to the next. */
function measureStaff(generations, logs, tools, role, fallback, now) {
	const measured = {};
	for (const [index, { name, doc }] of generations.entries()) {
		const meta = section(doc, "meta");
		const seat = meta[role] ?? fallback;
		const log = logs.get(seat);
		const next = generations[index + 1];
		if (!log) continue;
		const start = Date.parse(meta.started);
		const end = next ? Date.parse(section(next.doc, "meta").started) : now;
		measured[name] = {
			seat,
			context_at_start: contextAt(log.requests, start),
			...measureWindow(log, start, end, tools),
		};
	}
	return measured;
}

/** The turns with a shared thing, such as the game, under the generation in which a seat of the run asked for them. */
function measureTurns(generations, meta) {
	const starts = generations.map(({ doc }) => Date.parse(section(doc, "meta").started));
	const turns = {};
	const unread = [];
	const seats = generations.flatMap(({ doc }) => {
		const own = section(doc, "meta");
		return [own.seat, own.seat_0 ?? meta.seat_0, own.pa ?? meta.pa];
	});
	for (const seat of new Set(seats.filter(Boolean))) {
		const found = turnsOf(seat);
		if (!found) unread.push(`${seat}: its turns could not be read from pij`);
		for (const { asked, ...turn } of found ?? []) {
			const index = starts.findLastIndex((start) => start <= asked);
			if (index < 0) continue;
			const { name } = generations[index];
			turns[name] = [...(turns[name] ?? []), { ...turn, asked: iso(asked) }];
		}
	}
	return { turns, unread };
}

/** The commands themselves can hold private things: for seat 0 to look at, never for git. */
function keepCommands(dir, generation, log) {
	const { started, closed } = section(generation.doc, "meta");
	const from = Date.parse(started);
	const to = closed ? Date.parse(closed) : Number.POSITIVE_INFINITY;
	const rows = (log.calls ?? [])
		.filter((call) => call.command && call.start >= from && call.start < to)
		.map(({ start, end, status, command }) =>
			JSON.stringify({ at: iso(start), seconds: end && (end - start) / 1000, status, command }),
		);
	writeFileSync(join(dir, "generations", generation.name, COMMANDS_FILE), `${rows.join("\n")}\n`);
}

function ignoreCommands(dir) {
	const path = join(dir, ".gitignore");
	const lines = existsSync(path) ? readFileSync(path, "utf8") : "";
	if (!lines.split("\n").includes(COMMANDS_FILE))
		appendFileSync(
			path,
			`${lines && !lines.endsWith("\n") ? "\n" : ""}# The full commands, which can be private.\n${COMMANDS_FILE}\n`,
		);
}

/**
 * Measures the last `recent` generations, or all, with seat 0 and its PA, and updates telemetry.json.
 * What was measured before stays when a log is gone. Returns what couldn't be measured, and why.
 */
export function measure(dir, { doc, meta, generations }, recent = generations.length) {
	const now = Date.now();
	const chosen = generations.slice(-recent);
	const staff = ["seat_0", "pa"];
	const seats = new Set(
		generations.flatMap(({ doc }) => staff.map((role) => section(doc, "meta")[role] ?? meta[role])),
	);
	for (const { doc } of chosen) seats.add(section(doc, "meta").seat);
	try {
		const files = [...seats].filter(Boolean).flatMap(logsOf);
		const missing = chosen
			.filter(({ doc }) => !files.some(({ seat }) => seat === section(doc, "meta").seat))
			.map(({ name }) => `${name}: no session log was found`);
		if (files.length === 0) return missing;
		checkVersion();
		const requests = requestsOf(files);
		const logs = new Map();
		for (const file of files) {
			const before = logs.get(file.seat);
			const calls = callsOf(file);
			if (!calls) missing.push(`${file.seat}: its tool calls could not be read`);
			logs.set(file.seat, {
				// One log that can't be read leaves the whole count unknown, not too low.
				calls:
					calls && (!before || before.calls) ? [...(before?.calls ?? []), ...calls] : undefined,
				requests: [...(before?.requests ?? []), ...(requests.get(basename(file.path)) ?? [])].sort(
					(a, b) => a.at - b.at,
				),
			});
		}
		const path = join(dir, "telemetry.json");
		const old = existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : {};
		const tools = toolsOf(dir);
		const made = {};
		ignoreCommands(dir);
		for (const generation of chosen) {
			const log = logs.get(section(generation.doc, "meta").seat);
			if (!log) continue;
			made[generation.name] = measureMaker(generation, log, tools, now);
			if (log.calls) keepCommands(dir, generation, log);
		}
		const roles = Object.fromEntries(
			staff.map((role) => [
				role,
				{
					...old[role],
					...measureStaff(generations, logs, tools, role, meta[role], now),
				},
			]),
		);
		// Only a run that takes turns is worth asking pij about.
		const shares = (section(doc, "scope") ?? []).some(({ kind }) => kind === "batons");
		const { turns, unread } = shares
			? measureTurns(generations, meta)
			: { turns: old.turns, unread: [] };
		missing.push(...unread);
		const numbers = { generations: { ...old.generations, ...made }, ...roles, turns };
		writeFileSync(path, `${JSON.stringify(numbers, null, 1)}\n`);
		return missing;
	} catch (error) {
		if (!(error instanceof Unmeasured)) throw error;
		return [error.message];
	}
}
