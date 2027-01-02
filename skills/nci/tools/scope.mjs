// What each run may change, so that several runs in one repository never work on the same thing.
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { basename, dirname, join } from "node:path";

const section = (doc, name) => doc.sections.find((entry) => entry.name === name)?.value;
const rows = (doc, kind) =>
	(section(doc, "scope") ?? []).filter((row) => row.kind === kind).map((row) => row.what);

/** "creek path 0-450" is a stretch of something; "game/Scripts/forest/" and "Inara/hair" are whole. */
function parse(what) {
	const text = what.trim().toLowerCase();
	const [, name, from, to] =
		/^(.*\S)\s+(\d+(?:\.\d+)?)\s*[-–]\s*(\d+(?:\.\d+)?)\s*m?$/.exec(text) ?? [];
	// A pattern counts as everything in its folder: too careful is better than two runs in one place.
	const thing = (name ?? text)
		.replace(/^\.\//, "")
		.replace(/(^|\/)[^/]*[*?].*$/, "")
		.replace(/\/+$/, "");
	return name
		? { thing, from: Math.min(from, to), to: Math.max(from, to) }
		: { thing, from: Number.NEGATIVE_INFINITY, to: Number.POSITIVE_INFINITY };
}

/** Whether two entries mean some of the same thing. Stretches that only touch don't overlap. */
export function overlap(one, other) {
	const [a, b] = [parse(one), parse(other)];
	const within = (inner, outer) => outer === "" || inner === outer || inner.startsWith(`${outer}/`);
	return (within(a.thing, b.thing) || within(b.thing, a.thing)) && a.from < b.to && b.from < a.to;
}

/** The other runs in this repository that have begun and are neither finished nor paused. */
function othersAtWork(dir, root) {
	const { stdout } = spawnSync(
		"git",
		["ls-files", "-z", "-co", "--exclude-standard", "--", "*run.dd.json"],
		{ cwd: root, encoding: "utf8", maxBuffer: 1 << 28 },
	);
	return [...new Set(stdout.split("\0"))]
		.filter((file) => basename(file) === "run.dd.json")
		.map((file) => join(root, file))
		.filter((file) => existsSync(file) && realpathSync(dirname(file)) !== realpathSync(dir))
		.filter((file) => existsSync(join(dirname(file), "generations/g001")))
		.map((file) => JSON.parse(readFileSync(file, "utf8")))
		.filter((doc) => /^nci.*\/run$/.test(doc.dd?.schema ?? ""))
		.filter((doc) => !section(doc, "finish") && !section(doc, "paused"));
}

/** What keeps this run from working beside the others, and what it should know about them. */
export function besideOthers(dir, root, doc) {
	const others = othersAtWork(dir, root);
	if (others.length === 0) return { problems: [], notes: [] };
	const names = others.map((other) => section(other, "meta").name);
	const problems = ["changes", "decides"]
		.filter((kind) => rows(doc, kind).length === 0)
		.map((kind) => `${names.join(", ")} also runs here, so this run's scope needs a "${kind}" row`);
	const notes = [];
	for (const [index, other] of others.entries()) {
		const name = names[index];
		const theirs = rows(other, "changes");
		if (theirs.length === 0)
			problems.push(
				`${name} has no "changes" in its scope; its seat 0 adds them, or runs nci pause`,
			);
		for (const mine of rows(doc, "changes")) {
			for (const their of theirs.filter((their) => overlap(mine, their)))
				problems.push(
					`both change it: "${mine}" here, "${their}" in ${name}; ${rows(doc, "decides")[0] ?? "the prime"} decides`,
				);
			for (const their of rows(other, "reads").filter((their) => overlap(mine, their)))
				notes.push(`${name} looks at "${their}", which this run changes: tell its seat 0`);
		}
		for (const mine of rows(doc, "reads"))
			for (const their of theirs.filter((their) => overlap(mine, their)))
				notes.push(
					`${name} changes "${their}", which this run looks at: it can show in your views`,
				);
	}
	return { problems, notes };
}

/** The card in a few lines, or nothing for a run without one. */
export const scopeLines = (doc) =>
	["changes", "reads", "batons", "hands_over", "decides"]
		.filter((kind) => rows(doc, kind).length > 0)
		.map((kind) => `${kind.replace("_", " ")}: ${rows(doc, kind).join("; ")}`);
