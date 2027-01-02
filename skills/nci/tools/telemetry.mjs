// The telemetry page of a run: one static file, made from the forms and telemetry.json.
// Numbers come from Unisphere by way of telemetry.json. Nothing here reads a session log.
import { existsSync, readFileSync, writeFileSync } from "node:fs";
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
		get("run_tools", counts),
	]
		.map((cell, index) => `<td${index === 1 || index === 8 ? ' class="words"' : ""}>${cell}</td>`)
		.join("");
}

/** Tools the form says went unused that ran, and tools it says helped that never ran. */
export function disagreements(generations, measured) {
	return generations.flatMap(({ name, doc }) => {
		const ran = measured[name]?.own?.run_tools;
		if (!ran) return [];
		return (section(doc, "inherited") ?? []).flatMap((row) =>
			[...row.what.matchAll(/([\w-]+)\.py\b/g)].flatMap(([file, tool]) => {
				if (!row.what.includes(`tools/${file}`)) return [];
				if (row.result === "unused" && ran[tool])
					return [`${name} says ${file} went unused, but the log shows it ran (${ran[tool]}).`];
				if (row.result === "helped" && !ran[tool])
					return [`${name} says ${file} helped, but no run of it was seen. It may have read it.`];
				return [];
			}),
		);
	});
}

function toolTable(generations, measured) {
	const names = generations.map(({ name }) => name);
	const madeBy = new Map();
	for (const { name, doc } of generations) {
		for (const tool of section(doc, "tools_made") ?? []) {
			const key = basename(tool.path).replace(/\.\w+$/, "");
			if (!madeBy.has(key)) madeBy.set(key, name);
		}
	}
	const used = new Map();
	for (const name of names) {
		for (const [tool, runs] of Object.entries(measured[name]?.own?.run_tools ?? {})) {
			used.set(tool, { ...used.get(tool), [name]: runs });
		}
	}
	// A later seat lists a tool it only changed; if somebody ran it earlier, that seat didn't make it.
	for (const [tool, maker] of madeBy) {
		const first = names.findIndex((name) => used.get(tool)?.[name]);
		if (first >= 0 && first < names.indexOf(maker)) madeBy.delete(tool);
	}
	if (used.size === 0) return "<p>No tool runs have been measured yet.</p>";
	const later = (tool) => {
		const from = madeBy.has(tool) ? names.indexOf(madeBy.get(tool)) + 1 : 0;
		const after = names.slice(from).filter((name) => measured[name]?.own?.run_tools);
		return [after.filter((name) => used.get(tool)[name]).length, after.length];
	};
	const rows = [...used.keys()].sort((a, b) => later(b)[0] - later(a)[0] || a.localeCompare(b));
	return `<div class="scroll"><table class="grid">
<thead><tr><th scope="col">Tool</th><th scope="col">Made by</th><th scope="col">Later generations that ran it</th>${names.map((name) => `<th scope="col">${name}</th>`).join("")}</tr></thead>
<tbody>${rows
		.map((tool) => {
			const [ran, could] = later(tool);
			return `<tr><th scope="row">${html(tool)}</th><td>${madeBy.get(tool) ?? "there at the start"}</td><td>${ran} of ${could}</td>${names
				.map((name) => {
					const runs = used.get(tool)[name];
					const seen = measured[name]?.own?.run_tools;
					return `<td${runs ? ' class="ran"' : ""}>${seen ? (runs ?? "") : UNKNOWN}</td>`;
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

const WINDOW_HEADS = [
	"Calls",
	"Kinds",
	"Failed",
	"Commands running",
	"Context at end",
	"New tokens",
	"Re-read",
	"Written",
	"Run's tools used",
];

function details(dir, { name, doc }, measured) {
	const numbers = measured[name];
	const work = section(doc, "work") ?? {};
	const experience = section(doc, "experience") ?? {};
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
	const measured = existsSync(path) ? JSON.parse(readFileSync(path, "utf8")).generations : {};
	const largest = Math.max(
		1,
		...generations.map(({ name }) => measured[name]?.own?.context_at_end ?? 0),
	);
	const closed = generations.filter((generation) => known(section(generation.doc, "meta").closed));
	const done = closed.filter((generation) => section(generation.doc, "work")?.done === "yes");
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
		return `<tr><th scope="row"><a href="#${name}">${name}</a></th><td>${html(form.model || form.harness)}</td><td class="focus">${show(work.focus)}</td><td>${known(form.closed) ? `${show(work.against_best)}${work.done === "yes" ? ", done" : ""}` : "open"}</td><td>${show(form.started, clock)}${known(form.closed) ? ` to ${clock(form.closed)}` : ""}</td><td>${known(form.closed) ? minutes(form.minutes * 60) : ""}</td><td>${minutes(handsOn(generation) * 60)}</td><td>${form.passes}</td><td>${show(own?.tool_calls, whole)}</td><td>${show(own?.failed, whole)}</td><td>${show(own?.context_after_5m, thousands)}</td><td>${show(own?.context_at_end, context)}</td></tr>`;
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
	];
	const wrong = disagreements(generations, measured);
	const title = `${meta.name}: telemetry`;
	writeFileSync(
		join(dir, "index.html"),
		`<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>${html(title)}</title><style>${STYLE}</style></head><body>
<h1>${html(meta.name)}</h1>
<p>${html(meta.goal)}</p>
<p>${closed.length} generations closed, ${done.length} called done, ${(total / 60).toFixed(1)} hours in them.${finish ? ` The run is finished (${html(finish.why)}).` : ""} ${existsSync(join(dir, "report.md")) ? '<a href="report.md">What the run found</a>' : ""}</p>
${finish ? `<p><b>Still to judge:</b> ${html(finish.judge)}</p>` : ""}
<h2>Generations</h2>
<div class="scroll"><table><thead><tr>${heads.map((head) => `<th scope="col">${head}</th>`).join("")}</tr></thead><tbody>
${rows.join("\n")}
</tbody></table></div>
<p>Calls and context cover a generation's own work, from start to close. Its later work as a reviewer is listed apart, further down.</p>
<h2>Are the run's tools used again?</h2>
${toolTable(generations, measured)}
<p>Runs seen in the commands. A tool started from inside another script isn't seen, so these can be too low.</p>
${wrong.length > 0 ? `<h2>Where a form and the log disagree</h2><ul>${wrong.map((line) => `<li>${html(line)}</li>`).join("")}</ul>` : ""}
<h2>Each generation</h2>
${generations.map((generation) => details(dir, generation, measured)).join("\n")}
<script>${SCRIPT}</script>
</body></html>
`,
	);
	return join(dir, "index.html");
}
