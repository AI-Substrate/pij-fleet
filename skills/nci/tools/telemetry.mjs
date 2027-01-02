// The telemetry page of a run: one static file, made from the forms and telemetry.json.
// Numbers come from Unisphere by way of telemetry.json (see measure.mjs). Nothing here reads a session log.
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";

const UNKNOWN = '<span class="unknown">unknown</span>';
const section = (doc, name) => doc.sections.find((entry) => entry.name === name)?.value;
const known = (value) => value !== undefined && value !== null && value !== "";

/** Text made safe to put in the page. */
const html = (text) =>
	String(text).replace(
		/[&<>"']/g,
		(char) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[char],
	);
/** Missing isn't zero: whatever nobody measured says so. */
const show = (value, format = html) => (known(value) ? format(value) : UNKNOWN);

const whole = (value) => Math.round(value).toLocaleString("en-GB");
const thousands = (value) =>
	value >= 1_000_000 ? `${(value / 1_000_000).toFixed(1)}M` : `${Math.round(value / 1000)}k`;
const minutes = (seconds) => `${(seconds / 60).toFixed(1)}m`;
const clock = (iso) =>
	`<time datetime="${html(iso)}">${new Date(iso).toLocaleTimeString("en-GB", { hour: "2-digit", minute: "2-digit" })}</time>`;
const seconds = (from, to) =>
	known(from) && known(to) ? (Date.parse(to) - Date.parse(from)) / 1000 : undefined;
const url = (path) => html(path.split("/").map(encodeURIComponent).join("/"));

const counts = (byName) =>
	Object.entries(byName)
		.sort(([, a], [, b]) => b - a)
		.map(([name, count]) => `${html(name)}&nbsp;${whole(count)}`)
		.join(", ") || "none";

/** All the prompt text a window sent for the first time: uncached input and cache writes. */
const newTokens = (tokens) => tokens.uncached_input + tokens.cache_write;

const PRICES = JSON.parse(readFileSync(new URL("prices.json", import.meta.url), "utf8"));

/** What a window would have cost at list price. Undefined when a model's price, or a count, isn't known. */
function costOf(window) {
	if (!window?.by_model) return undefined;
	let dollars = 0;
	for (const [model, tokens] of Object.entries(window.by_model)) {
		const price = PRICES.models[model];
		const hour = tokens.cache_write > 0 ? tokens.cache_write_1h : 0;
		if (!price || !known(hour) || (hour > 0 && !known(price.cache_write_1h))) return undefined;
		if (tokens.largest_prompt >= (price.dearer_from ?? Number.POSITIVE_INFINITY)) return undefined;
		dollars +=
			(tokens.uncached_input * price.input +
				(tokens.cache_write - hour) * price.cache_write_5m +
				hour * (price.cache_write_1h ?? 0) +
				tokens.cache_read * price.cache_read +
				tokens.output * price.output) /
			1e6;
	}
	return dollars;
}
const money = (dollars) => `$${dollars.toFixed(2)}`;

/** The passes of a generation: the form says when, telemetry says what happened in them. */
function passesOf(doc, measured) {
	const form = section(doc, "passes") ?? [];
	const length = Math.max(form.length, measured?.passes?.length ?? 0);
	return Array.from({ length }, (_, index) => {
		const numbers = measured?.passes?.[index];
		const times = form.find((entry) => entry.n === (numbers?.form_pass ?? index + 1));
		return {
			n: index + 1,
			started: times?.started ?? numbers?.start,
			made: times?.made,
			reviewed: times?.reviewed ?? numbers?.end,
			todo: times?.todo,
			numbers,
		};
	});
}

function windowCells(numbers) {
	const get = (key, format) => show(numbers?.[key], format);
	const tokens = numbers?.tokens;
	return [
		get("tool_calls", whole),
		get("by_kind", counts),
		get("failed", whole),
		get("tool_busy_s", minutes),
		get("context_at_end", thousands),
		show(tokens && newTokens(tokens), thousands),
		show(tokens?.cache_read, thousands),
		show(tokens?.output, thousands),
		show(costOf(numbers), money),
		get("run_tools", counts),
	]
		.map((cell, index) => `<td${index === 1 || index === 9 ? ' class="words"' : ""}>${cell}</td>`)
		.join("");
}

const toolName = (path) => basename(path).replace(/\.\w+$/, "");

/**
 * How often each generation ran each tool, in its own work. A tool that counts its own use is exact;
 * for the others it is what telemetry saw in the commands. Undefined: nobody knows.
 */
function toolRuns(dir, generations, measured) {
	const path = join(dir, "tools/used.tsv");
	const lines = existsSync(path) ? readFileSync(path, "utf8").split("\n").filter(Boolean) : [];
	const uses = lines.map((line) => {
		const [at, seat, tool] = line.split("\t");
		return { at: Date.parse(at), seat, tool: toolName(tool ?? "") };
	});
	const counted = new Set(uses.map(({ tool }) => tool));
	const runs = new Map(
		generations.map(({ name, doc }) => {
			const { seat, started, closed } = section(doc, "meta");
			// The log has whole seconds, so a use in the first second would seem to come before the start.
			const from = Math.floor(Date.parse(started) / 1000) * 1000;
			const to = closed ? Date.parse(closed) : Number.POSITIVE_INFINITY;
			const own = uses.filter((use) => use.seat === seat && use.at >= from && use.at <= to);
			const seen = measured[name]?.own?.run_tools;
			return [
				name,
				(tool) =>
					counted.has(tool)
						? Math.max(own.filter((use) => use.tool === tool).length, seen?.[tool] ?? 0)
						: seen && (seen[tool] ?? 0),
			];
		}),
	);
	const names = new Set(counted);
	for (const { name } of generations)
		for (const tool of Object.keys(measured[name]?.own?.run_tools ?? {})) names.add(tool);
	return { names: [...names], of: (name, tool) => runs.get(name)(tool) };
}

/** The files of the run's own tools: what is in its folder, and what the forms list there. */
function toolFiles(dir, generations) {
	const folder = join(dir, "tools");
	const there = existsSync(folder) ? readdirSync(folder) : [];
	const listed = generations
		.flatMap(({ doc }) => section(doc, "tools_made") ?? [])
		.filter(({ path }) => /(^|\/)tools\/[^/]+$/.test(path ?? ""))
		.map(({ path }) => basename(path));
	return [...new Set([...there, ...listed])].filter(
		(file) => !["count-use", "small", "used.tsv", "__pycache__"].includes(file),
	);
}

/** Tools the form says went unused that ran, and tools it says helped that never ran. */
function disagreements(dir, generations, runs) {
	const files = toolFiles(dir, generations);
	return generations.flatMap(({ name, doc }) =>
		(section(doc, "inherited") ?? []).flatMap((row) => {
			const words = row.what.split(/[\s,;()`]+/).map((word) => word.replace(/[.:]+$/, ""));
			return files
				.filter((file) => words.some((word) => word.endsWith(`tools/${file}`)))
				.flatMap((file) => {
					const ran = runs.of(name, toolName(file));
					if (row.result === "unused" && ran > 0)
						return [`${name} says ${file} went unused, but it ran (${ran}).`];
					if (row.result === "helped" && ran === 0)
						return [`${name} says ${file} helped, but no run of it was seen. It may have read it.`];
					return [];
				});
		}),
	);
}

function toolTable(generations, runs) {
	const names = generations.map(({ name }) => name);
	const madeBy = new Map();
	for (const { name, doc } of generations) {
		for (const tool of section(doc, "tools_made") ?? []) {
			const key = toolName(tool.path);
			if (!madeBy.has(key)) madeBy.set(key, name);
		}
	}
	// A later seat lists a tool it only changed; if somebody ran it earlier, that seat didn't make it.
	for (const [tool, maker] of madeBy) {
		const first = names.findIndex((name) => runs.of(name, tool) > 0);
		if (first >= 0 && first < names.indexOf(maker)) madeBy.delete(tool);
	}
	if (runs.names.length === 0) return "<p>No tool runs have been measured yet.</p>";
	const later = (tool) => {
		const from = madeBy.has(tool) ? names.indexOf(madeBy.get(tool)) + 1 : 0;
		const after = names.slice(from).filter((name) => runs.of(name, tool) !== undefined);
		return [after.filter((name) => runs.of(name, tool) > 0).length, after.length];
	};
	const rows = runs.names.sort((a, b) => later(b)[0] - later(a)[0] || a.localeCompare(b));
	return `<div class="scroll"><table class="grid">
<thead><tr><th scope="col">Tool</th><th scope="col">Made by</th><th scope="col">Later generations that ran it</th>${names.map((name) => `<th scope="col">${name}</th>`).join("")}</tr></thead>
<tbody>${rows
		.map((tool) => {
			const [ran, could] = later(tool);
			return `<tr><th scope="row">${html(tool)}</th><td>${madeBy.get(tool) ?? "there at the start"}</td><td>${ran} of ${could}</td>${names
				.map((name) => {
					const ran = runs.of(name, tool);
					return `<td${ran ? ' class="ran"' : ""}>${show(ran, (value) => value || "")}</td>`;
				})
				.join("")}</tr>`;
		})
		.join("\n")}</tbody></table></div>`;
}

function files(dir, name, doc) {
	const rows = (section(doc, "artefacts") ?? []).filter((row) => known(row.path));
	const there = rows.filter((row) => existsSync(join(dir, "generations", name, row.path)));
	const link = (row) => url(`generations/${name}/${row.path}`);
	const isPicture = (row) => /\.(png|jpe?g|webp|gif)$/i.test(row.path);
	const pictures = there.filter(isPicture);
	const others = there.filter((row) => !isPicture(row));
	return [
		pictures.length > 0
			? `<ul class="pictures">${pictures.map((row) => `<li><a href="${link(row)}"><img loading="lazy" src="${link(row)}" alt="${html(row.what)}"></a></li>`).join("")}</ul>`
			: "",
		others.length > 0
			? `<ul class="files">${others.map((row) => `<li><a href="${link(row)}">${html(row.path)}</a> ${html(row.what)}</li>`).join("")}</ul>`
			: "",
		there.length < rows.length
			? `<p>${rows.length - there.length} listed files aren't on this machine.</p>`
			: "",
	].join("\n");
}

const STAFF = [
	["seat_0", "Seat 0"],
	["pa", "PA"],
];

/** What running the chain cost, from one generation's opening to the next: seat 0 and its PA side by side. */
function staffTable(generations, staff) {
	const roles = STAFF.filter(([role]) => Object.keys(staff[role] ?? {}).length > 0);
	if (roles.length === 0) return `<p>${UNKNOWN}</p>`;
	const heads = [
		"Context from",
		"to",
		"Calls",
		"New tokens",
		"Re-read",
		"Written",
		"Cost",
		"Models",
	];
	const cells = (row) => {
		const tokens = row?.tokens;
		return [
			show(row?.context_at_start, thousands),
			show(row?.context_at_end, thousands),
			show(row?.tool_calls, whole),
			show(tokens && newTokens(tokens), thousands),
			show(tokens?.cache_read, thousands),
			show(tokens?.output, thousands),
			show(costOf(row), money),
			show(row && Object.keys(row.by_model).join(", ")),
		]
			.map((cell) => `<td>${cell}</td>`)
			.join("");
	};
	return `<div class="scroll"><table><thead><tr><th></th>${roles.map(([, title]) => `<th scope="colgroup" colspan="${heads.length}">${title}</th>`).join("")}</tr>
<tr><th scope="col">While</th>${roles.map(() => heads.map((head) => `<th scope="col">${head}</th>`).join("")).join("")}</tr></thead><tbody>
${generations.map(({ name }) => `<tr><th scope="row">${name}</th>${roles.map(([role]) => cells(staff[role][name])).join("")}</tr>`).join("\n")}
</tbody></table></div>`;
}

/** How long each generation's seats waited for a shared thing and held it; what share of the time it was in use. */
function turnTable(generations, turns) {
	const asked = generations.flatMap(({ name }) =>
		(turns[name] ?? []).map((turn) => ({ name, ...turn })),
	);
	if (asked.length === 0) return "";
	const ends = generations.map(({ doc }) => {
		const { started, closed } = section(doc, "meta");
		return [Date.parse(started), closed ? Date.parse(closed) : Date.now()];
	});
	const wall = ends.reduce((total, [from, to]) => total + (to - from) / 1000, 0);
	const sum = (rows, key) => rows.reduce((total, row) => total + (row[key] ?? 0), 0);
	const batons = [...new Set(asked.map(({ baton }) => baton))];
	const row = (name, baton) => {
		const own = asked.filter((turn) => turn.name === name && turn.baton === baton);
		if (own.length === 0) return "";
		const open = own.filter(({ held_s }) => !known(held_s)).length;
		const times = own.length > open;
		return `<tr><th scope="row">${name}</th><td>${html(baton)}</td><td>${own.length}</td><td>${show(times ? sum(own, "waited_s") : undefined, minutes)}</td><td>${show(times ? sum(own, "held_s") : undefined, minutes)}</td><td>${open || ""}</td></tr>`;
	};
	return `<h2>Turns with what runs share</h2>
<div class="scroll"><table><thead><tr>${["", "Baton", "Turns", "Waited", "Held", "Not returned"].map((head) => `<th scope="col">${head}</th>`).join("")}</tr></thead><tbody>
${generations.flatMap(({ name }) => batons.map((baton) => row(name, baton))).join("\n")}
</tbody></table></div>
${batons
	.map(
		(baton) =>
			`<p>This run held <b>${html(baton)}</b> for ${Math.round(
				(sum(
					asked.filter((turn) => turn.baton === baton),
					"held_s",
				) /
					wall) *
					100,
			)}% of its generations' time. As the shares of all runs near 100%, they wait for each other more and more.</p>`,
	)
	.join("")}
<p>The times come from pij's baton records. A turn nobody returned has no time and isn't in the sums.</p>`;
}

const WINDOW_HEADS = [
	"Calls",
	"Kinds",
	"Failed",
	"Commands running",
	"Context at end",
	"New tokens",
	"Re-read",
	"Written",
	"Cost",
	"Run's tools used",
];

function details(dir, { name, doc }, measured) {
	const numbers = measured[name];
	const work = section(doc, "work") ?? {};
	const experience = section(doc, "experience") ?? {};
	const slowest = section(doc, "slowest");
	const tool = section(doc, "tool");
	const heads = ["", "Started", "Ready", "Reviewed", "Time", ...WINDOW_HEADS];
	const row = (label, started, made, reviewed, wall, window) =>
		`<tr><th scope="row">${label}</th><td>${show(started, clock)}</td><td>${made}</td><td>${show(reviewed, clock)}</td><td>${show(wall, minutes)}</td>${windowCells(window)}</tr>`;
	const passes = passesOf(doc, numbers);
	const review = numbers?.review_after_close;
	return `<details id="${name}"><summary><span class="name">${name}</span> ${show(work.focus)}</summary>
${known(work.did) ? `<p>${html(work.did)}</p>` : ""}
<div class="scroll"><table><thead><tr>${heads.map((head) => `<th scope="col">${head}</th>`).join("")}</tr></thead><tbody>
${passes.map((pass) => row(`Pass ${pass.n}`, pass.started, show(pass.made, clock), pass.reviewed, seconds(pass.started, pass.reviewed), pass.numbers)).join("\n")}
${review ? row("Reviewing others afterwards", review.start, "", review.end, review.wall_s, review) : ""}
</tbody></table></div>
${passes
	.filter((pass) => known(pass.todo))
	.map((pass) => `<p><b>Pass ${pass.n} was for:</b> ${html(pass.todo)}</p>`)
	.join("")}
${slowest ? `<p><b>Number one slowdown before it:</b> ${html(slowest.what)}, ${html(slowest.costs)}. ${html(slowest.answer)}</p>` : ""}
${tool ? `<p><b>The tool:</b> ${html(tool.now)} before, ${html(tool.beat)} wanted, ${show(tool.after)} after.</p>` : ""}
${
	numbers?.own?.commands
		? `<p><b>Minutes in commands with each program</b> (one command can hold several, so these overlap): ${Object.entries(
				numbers.own.commands,
			)
				.sort(([, a], [, b]) => b.busy_s - a.busy_s)
				.slice(0, 6)
				.map(
					([command, { calls, busy_s }]) =>
						`${calls} with ${html(command)}&nbsp;${minutes(busy_s)}`,
				)
				.join(", ")}</p>`
		: ""
}
${known(experience.slowed) ? `<p><b>Slowed by:</b> ${html(experience.slowed)}</p>` : ""}
${known(experience.gift) ? `<p><b>Left for the next:</b> ${html(experience.gift)}</p>` : ""}
${files(dir, name, doc)}
</details>`;
}

const STYLE = `
:root{color-scheme:light dark;--bg:oklch(1 0 0);--ink:oklch(.24 0 0);--soft:oklch(.45 0 0);--line:oklch(.88 0 0);--panel:oklch(.97 0 0);--accent:oklch(.52 .13 35);--tint:oklch(.93 .035 35)}
@media(prefers-color-scheme:dark){:root{--bg:oklch(.2 0 0);--ink:oklch(.93 0 0);--soft:oklch(.74 0 0);--line:oklch(.36 0 0);--panel:oklch(.25 0 0);--accent:oklch(.74 .12 45);--tint:oklch(.36 .06 40)}}
*{box-sizing:border-box}
body{margin:0 auto;max-width:96rem;padding:2rem 1.5rem 5rem;background:var(--bg);color:var(--ink);font:1rem/1.5 system-ui,sans-serif}
h1{font-size:1.6rem;line-height:1.2;margin:0 0 .5rem}h2{font-size:1.2rem;margin:2.75rem 0 .75rem}
p{max-width:72ch;margin:.5rem 0;text-wrap:pretty}a{color:var(--accent)}
.scroll{overflow-x:auto}
table{border-collapse:collapse;font-size:.875rem;font-variant-numeric:tabular-nums}
th,td{padding:.4rem .55rem;text-align:left;vertical-align:top;border-bottom:1px solid var(--line);white-space:nowrap}
thead th{color:var(--soft);font-weight:600;vertical-align:bottom;white-space:normal;min-width:3.5rem}
td.words{white-space:normal;min-width:11rem}td.focus{white-space:normal;min-width:16rem}
.grid td{text-align:center}.grid td:nth-child(2),.grid td:nth-child(3){text-align:left}.grid .ran{background:var(--tint);font-weight:600}
.grid thead th{min-width:3rem}
.unknown{color:var(--soft);font-style:italic}
.bar{display:flex;align-items:center;gap:.5rem;min-width:7rem}.bar i{display:block;height:.6rem;background:var(--accent);border-radius:2px}
details{border-bottom:1px solid var(--line)}details[open]{padding-bottom:1.25rem}
summary{cursor:pointer;padding:.65rem .25rem}summary:hover{background:var(--panel)}
summary:focus-visible,a:focus-visible{outline:2px solid var(--accent);outline-offset:2px}
.name{font-weight:600;margin-right:.5rem}
.pictures{display:flex;flex-wrap:wrap;gap:.6rem;list-style:none;padding:0}.pictures img{height:9rem;max-width:100%;border-radius:4px;display:block;background:var(--panel)}
.files{padding-left:1.2rem;max-width:90ch}
@media(max-width:40rem){body{padding:1.25rem 1rem 3rem}.pictures img{height:6rem}}
`;
/** A link to a generation opens it. */
const SCRIPT = `
const open=()=>{const at=document.getElementById(location.hash.slice(1));if(at&&at.tagName==="DETAILS"){at.open=true;at.scrollIntoView()}};
addEventListener("hashchange",open);open();
`;

/** Writes index.html for a run, from its forms and, where there is one, its telemetry.json. */
export function writePage(dir, { doc, meta, generations }) {
	const path = join(dir, "telemetry.json");
	const {
		generations: measured = {},
		turns = {},
		...staff
	} = existsSync(path) ? JSON.parse(readFileSync(path, "utf8")) : {};
	const largest = Math.max(
		1,
		...generations.map(({ name }) => measured[name]?.own?.context_at_end ?? 0),
	);
	const closed = generations.filter((generation) => known(section(generation.doc, "meta").closed));
	const done = closed.filter((generation) => section(generation.doc, "work")?.done === "yes");
	const tools = closed.filter((generation) => section(generation.doc, "tool"));
	const total = closed.reduce(
		(sum, generation) => sum + section(generation.doc, "meta").minutes,
		0,
	);
	const finish = section(doc, "finish");
	const handsOn = ({ doc: form }) =>
		(section(form, "steps") ?? [])
			.filter((step) => ["make", "look", "fix"].includes(step.kind))
			.reduce((sum, step) => sum + step.minutes, 0);

	const rows = generations.map((generation) => {
		const { name } = generation;
		const form = section(generation.doc, "meta");
		const work = section(generation.doc, "work") ?? {};
		const own = measured[name]?.own;
		const context = (value) =>
			`<div class="bar"><i style="width:${((value / largest) * 4).toFixed(2)}rem"></i>${thousands(value)}</div>`;
		return `<tr><th scope="row"><a href="#${name}">${name}</a></th><td>${html(form.model || form.harness)}</td><td class="focus">${known(form.part) ? `<b>${html(form.part)}:</b> ` : ""}${section(generation.doc, "tool") ? "<b>A tool.</b> " : ""}${show(work.focus)}</td><td>${known(form.closed) ? `${form.refused ? "refused" : show(work.against_best)}${work.done === "yes" ? ", done" : ""}` : known(form.waiting) ? `waits: ${html(form.waiting)}` : "open"}</td><td>${show(form.started, clock)}${known(form.closed) ? ` to ${clock(form.closed)}` : ""}</td><td>${known(form.closed) ? minutes(form.minutes * 60) : ""}</td><td>${minutes(handsOn(generation) * 60)}</td><td>${form.passes}</td><td>${show(own?.tool_calls, whole)}</td><td>${show(own?.failed, whole)}</td><td>${show(own?.context_after_5m, thousands)}</td><td>${show(own?.context_at_end, context)}</td><td>${show(costOf(own), money)}</td></tr>`;
	});
	const heads = [
		"",
		"Made by",
		"Focus",
		"Against the best",
		"When",
		"Time",
		"Hands-on (form)",
		"Passes",
		"Calls",
		"Failed",
		"Context at 5 min",
		"Context at close",
		"Cost",
	];
	const runs = toolRuns(dir, generations, measured);
	const wrong = disagreements(dir, generations, runs);
	const title = `${meta.name}: telemetry`;
	writeFileSync(
		join(dir, "index.html"),
		`<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>${html(title)}</title><style>${STYLE}</style></head><body>
<h1>${html(meta.name)}</h1>
<p>${html(meta.goal)}</p>
<p>${closed.length} generations closed, ${tools.length > 0 ? `${tools.length} of them on tools, ` : ""}${done.length} called done, ${(total / 60).toFixed(1)} hours in them.${finish ? ` The run is finished (${html(finish.why)}).` : ""} ${existsSync(join(dir, "report.md")) ? '<a href="report.md">What the run found</a>' : ""}</p>
${finish ? `<p><b>Still to judge:</b> ${html(finish.judge)}</p>` : ""}
<h2>Generations</h2>
<div class="scroll"><table><thead><tr>${heads.map((head) => `<th scope="col">${head}</th>`).join("")}</tr></thead><tbody>
${rows.join("\n")}
</tbody></table></div>
<p>Calls and context cover a generation's own work, from start to close. Its later work as a reviewer is listed apart, further down.</p>
<p><b>Cost</b> is an estimate: ${html(PRICES.from)}, of ${html(PRICES.date)}. It isn't what a subscription costs; it is there to compare. Claude counts the same text as about 1.4 times as many tokens, so compare makers by cost, not by context.</p>
<h2>Are the run's tools used again?</h2>
${toolTable(generations, runs)}
<p>Tools that count their own use are exact. For others it is what was seen in the commands: one started from inside another script isn't seen, so these can be too low.</p>
${wrong.length > 0 ? `<h2>Where a form and the record disagree</h2><ul>${wrong.map((line) => `<li>${html(line)}</li>`).join("")}</ul>` : ""}
<h2>Running it: seat 0 and its PA</h2>
${staffTable(generations, staff)}
${turnTable(generations, turns)}
<h2>Each generation</h2>
${generations.map((generation) => details(dir, generation, measured)).join("\n")}
<script>${SCRIPT}</script>
</body></html>
`,
	);
	return join(dir, "index.html");
}
