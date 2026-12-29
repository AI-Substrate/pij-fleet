import { execFile } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
	chmod,
	lstat,
	mkdir,
	open,
	readdir,
	readFile,
	realpath,
	rename,
	unlink,
} from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { promisify } from "node:util";

export const INITIAL_RETRY_MS = 250;
export const MAX_RETRY_MS = 5000;
export const HOLD_ESCALATION_MS = 600000;
export const HOLD_ESCALATED_RETRY_MS = 60000;
export const NATIVE_RPC_DEADLINE_MS = 15000;
export const RECEIVER_EMPTY_READ_LIMIT = 3;
export const RECEIVER_PROBE_INTERVAL_MS = 1000;
/** A wedged daemon holds neither a typed prompt (held FYIs, plan 158) nor shutdown. */
export const HOOK_REQUEST_TIMEOUT_MS = 3000;
/** A session standing by behind a newer same-process holder retries this slowly (plan 168). */
export const STANDBY_RETRY_MS = 30000;
/**
 * After this many holder refusals in a row, a standby stops its 30 s retry (F162):
 * nothing changes for it until its own prompt or a resume of its session, which
 * retry at once and re-arm the count.
 */
export const STANDBY_REFUSAL_LIMIT = 3;
/**
 * A stopped standby re-checks only this often, so a holder that went silent with
 * no event here is still noticed. The daemon refuses a held claim before reading
 * any process, so the check launches nothing there.
 */
export const STANDBY_STOPPED_RETRY_MS = 600000;
/**
 * F230: waits between retries of an activity report that failed, until it
 * lands, a newer state supersedes it, or the list runs out. A longer outage
 * ends in a re-registration, which re-publishes the latest state.
 */
export const ACTIVITY_RETRY_MS = [1_000, 2_000, 5_000, 10_000, 30_000];
/** Plan 226: the daemon route that runs a reply's closing pij block. */
export const TURN_END_ROUTE = "/v1/turn-end";
/** A block of up to 20 commands runs in order; a wedged daemon must not hold the stop forever. */
export const TURN_END_TIMEOUT_MS = 30000;
/** F212: the daemon route a lost Copilot login is reported to. */
export const AUTH_ERROR_ROUTE = "/v1/seat/auth-error";

const SHELL_TOOL_NAMES = new Set([
	"bash",
	"shell",
	"sh",
	"terminal",
	"run_in_terminal",
	"run_in_terminal_command",
	"run_terminal_command",
	"run_command",
]);
export const BROAD_KILL_WORK_LIMIT = 64 * 1024;
export const BROAD_KILL_DEPTH_LIMIT = 32;

const SAFE_PGREP = `pgrep -u "$USER" -fl 'pattern'`;
export const SAFE_REFUSAL = `Broad process kills are not allowed in shared Pij seats. List owned processes first with ${SAFE_PGREP}, then stop only a PID you recorded when YOU started it: kill <pid>.`;

function normalizeMode(value) {
	return value === "off" || value === "log" || value === "enforce" ? value : "log";
}
export const BROAD_KILL_MODE = normalizeMode(process.env.PIJ_BROAD_KILL_MODE);

function logCategory(category) {
	console.error(`[pij-native] ${JSON.stringify({ kind: "broad-kill-guard-category", category })}`);
}

function isShellTool(toolName) {
	if (typeof toolName !== "string") return false;
	return SHELL_TOOL_NAMES.has(toolName.toLowerCase().replace(/[^a-z0-9]+/g, "_"));
}

function shellCommandArg(toolArgs) {
	if (!toolArgs || typeof toolArgs !== "object" || Array.isArray(toolArgs)) return undefined;
	for (const key of ["command", "cmd", "script"]) {
		if (typeof toolArgs[key] === "string") return toolArgs[key];
	}
	return undefined;
}

function baseName(word) {
	const last = word.lastIndexOf("/");
	return (last >= 0 ? word.slice(last + 1) : word).replace(/^["']|["']$/g, "");
}

function normalizedWord(word) {
	let value = word;
	while (
		(value.startsWith('"') && value.endsWith('"')) ||
		(value.startsWith("'") && value.endsWith("'"))
	)
		value = value.slice(1, -1);
	value = value.replace(/^[({]+/, "").replace(/[)}]+$/, "");
	return value;
}

function unwrapWrappers(words) {
	let i = 0;
	while (i < words.length) {
		const exe = baseName(normalizedWord(words[i]));
		if (exe === "sudo") {
			i++;
			while (i < words.length) {
				const value = normalizedWord(words[i]);
				if (value === "-u" || value === "-g" || value === "-h" || value === "-p") {
					i += 2;
					continue;
				}
				if (value.startsWith("-")) {
					i++;
					continue;
				}
				break;
			}
			continue;
		}
		if (exe === "env") {
			i++;
			while (i < words.length) {
				const value = normalizedWord(words[i]);
				if (/^[A-Za-z_][A-Za-z0-9_]*=.*/.test(value) || value.startsWith("-")) i++;
				else break;
			}
			continue;
		}
		if (exe === "command" || exe === "nohup" || exe === "nice") {
			i++;
			while (i < words.length && normalizedWord(words[i]).startsWith("-")) i++;
			continue;
		}
		if (exe === "do" || exe === "then") {
			i++;
			continue;
		}
		break;
	}
	return i < words.length ? words.slice(i) : [];
}

export function lexShell(text, budget) {
	const statements = [];
	let i = 0;
	let heredoc;
	while (i < text.length) {
		if (budget.work > BROAD_KILL_WORK_LIMIT || budget.depth > BROAD_KILL_DEPTH_LIMIT)
			return { statements, over: true };
		while (i < text.length && /[\s;]/.test(text[i])) i++;
		if (i >= text.length) break;

		const words = [];
		const substitutions = [];
		let word = "";
		let quote;
		let escaped = false;
		let endedBy;
		while (i < text.length) {
			if (budget.work > BROAD_KILL_WORK_LIMIT) return { statements, over: true };
			budget.work++;
			const char = text[i];
			if (escaped) {
				word += char;
				escaped = false;
				i++;
				continue;
			}
			if (char === "\\" && quote !== "'") {
				escaped = true;
				i++;
				continue;
			}
			if (char === "#" && !quote && word === "") {
				while (i < text.length && text[i] !== "\n") i++;
				endedBy = "\n";
				break;
			}
			if (char === "'" || char === '"') {
				if (quote === char) quote = undefined;
				else if (!quote) quote = char;
				word += char;
				i++;
				continue;
			}
			if (char === "$" && text[i + 1] === "(" && quote !== "'") {
				let depth = 1;
				let j = i + 2;
				while (j < text.length && depth > 0) {
					budget.work++;
					if (budget.work > BROAD_KILL_WORK_LIMIT) return { statements, over: true };
					if (text[j] === "$" && text[j + 1] === "(") depth++;
					else if (text[j] === ")") depth--;
					j++;
				}
				if (depth !== 0) return { statements, over: true };
				const payload = text.slice(i + 2, j - 1);
				substitutions.push(payload);
				word += text.slice(i, j);
				i = j;
				continue;
			}
			if (char === "`" && quote !== "'") {
				const close = text.indexOf("`", i + 1);
				if (close < 0) return { statements, over: true };
				const payload = text.slice(i + 1, close);
				substitutions.push(payload);
				word += text.slice(i, close + 1);
				i = close + 1;
				budget.work++;
				continue;
			}
			if (char === "<" && text[i + 1] === "<" && !quote) {
				let j = i + 2;
				while (j < text.length && /[ \t]/.test(text[j])) j++;
				let k = j;
				if (text[j] === "'" || text[j] === '"') {
					const quoteChar = text[j];
					k = j + 1;
					while (k < text.length && text[k] !== quoteChar) k++;
					heredoc = text.slice(j + 1, k);
					k++;
				} else {
					while (k < text.length && /[A-Za-z0-9_]/.test(text[k])) k++;
					heredoc = text.slice(j, k);
				}
				if (!heredoc) return { statements, over: true };
				i = k;
				continue;
			}
			if (!quote && char === "|") {
				endedBy = "|";
				i++;
				break;
			}
			if (!quote && (char === ";" || char === "\n" || char === "&")) {
				endedBy = char;
				i++;
				break;
			}
			if (!quote && /\s/.test(char)) {
				if (word) {
					words.push(word);
					word = "";
				}
				i++;
				continue;
			}
			if (!quote && (char === ">" || char === "<")) {
				i++;
				if (word && /^\d+$/.test(word)) word = "";
				while (i < text.length && /\d/.test(text[i])) i++;
				while (i < text.length && /[ \t]/.test(text[i])) i++;
				while (i < text.length && !/[\s;&|()\n]/.test(text[i])) {
					i++;
				}
				continue;
			}
			word += char;
			i++;
		}
		if (word) words.push(word);
		statements.push({ words, substitutions, endedBy });
		if (heredoc) {
			while (i < text.length) {
				budget.work++;
				const lineEnd = text.indexOf("\n", i);
				const end = lineEnd >= 0 ? lineEnd : text.length;
				if (text.slice(i, end).trim() === heredoc) {
					i = lineEnd >= 0 ? lineEnd + 1 : text.length;
					break;
				}
				i = lineEnd >= 0 ? lineEnd + 1 : text.length;
			}
			heredoc = undefined;
		}
	}
	return { statements, over: false };
}

function isProcessSearchPayload(payload) {
	return /(^|[^\w])(ps|pgrep)([^\w]|$)/.test(payload);
}

function classifyBroadKill(command, depth = 0, budget = { work: 0 }) {
	if (typeof command !== "string") return { category: "malformed", match: undefined };
	if (command.length > BROAD_KILL_WORK_LIMIT) return { category: "budget", match: undefined };
	if (depth > BROAD_KILL_DEPTH_LIMIT) return { category: "depth", match: undefined };
	budget.work += command.length;
	if (budget.work > BROAD_KILL_WORK_LIMIT) return { category: "budget", match: undefined };
	const lex = lexShell(command, budget);
	if (lex.over) return { category: "budget", match: undefined };

	let pipeSearch = false;
	let loopSearch = false;
	for (const statement of lex.statements) {
		const words = unwrapWrappers(statement.words);
		const rawExe = baseName(normalizedWord(statement.words[0] ?? ""));
		const exe = baseName(normalizedWord(words[0] ?? ""));
		const signal = normalizedWord(words[1] ?? "");
		const signalZero =
			exe === "kill" &&
			(signal === "-0" ||
				signal === "--signal=0" ||
				((signal === "-s" || signal === "-n" || signal === "--signal") &&
					normalizedWord(words[2] ?? "") === "0"));
		if (
			rawExe === "command" &&
			(statement.words.some((word) => normalizedWord(word) === "-v") ||
				statement.words.some((word) => normalizedWord(word) === "-V"))
		)
			continue;

		if (exe === "for" && statement.substitutions.some(isProcessSearchPayload)) loopSearch = true;
		if (exe === "done") loopSearch = false;

		for (const payload of statement.substitutions) {
			if (exe === "kill" && !signalZero && isProcessSearchPayload(payload))
				return { category: "pipe-substitution", match: SAFE_REFUSAL };
			if (depth < BROAD_KILL_DEPTH_LIMIT) {
				const nested = classifyBroadKill(payload, depth + 1, budget);
				if (nested.match) return nested;
			}
		}

		if (exe === "ps" || exe === "pgrep") pipeSearch = statement.endedBy === "|";
		else if (exe !== "xargs" && exe !== "awk" && exe !== "grep" && statement.endedBy !== "|")
			pipeSearch = false;

		if (exe === "pkill" || exe === "killall")
			return { category: "broad-name", match: SAFE_REFUSAL };

		if (exe === "xargs") {
			const args = words.slice(1).map((word) => baseName(normalizedWord(word)));
			if (args.includes("pkill") || args.includes("killall"))
				return { category: "broad-name", match: SAFE_REFUSAL };
			if (args.includes("kill") && pipeSearch)
				return { category: "pipe-substitution", match: SAFE_REFUSAL };
		}

		if (exe === "bash" || exe === "sh") {
			const index = words.findIndex((word) => normalizedWord(word) === "-c");
			if (index >= 0 && words[index + 1]) {
				const nested = classifyBroadKill(normalizedWord(words[index + 1]), depth + 1, budget);
				if (nested.match) return nested;
			}
		}

		if (exe === "kill") {
			if (signalZero) continue;
			const args = words.slice(1).map(normalizedWord);
			let afterTerminator = false;
			for (let i = 0; i < args.length; i++) {
				const arg = args[i];
				if (arg === "-1" || arg === "--1") {
					if (!afterTerminator || arg === "-1")
						return { category: "broadcast-target", match: SAFE_REFUSAL };
				}
				if (!afterTerminator && arg === "--") {
					afterTerminator = true;
					continue;
				}
				if (!afterTerminator && (arg === "-l" || arg === "-L")) continue;
				if (!afterTerminator && (arg === "-s" || arg === "--signal")) {
					i++;
					continue;
				}
				if (!afterTerminator && /^-[A-Za-z]+$/.test(arg)) continue;
				if (!afterTerminator && /^-(?:[1-9]|[1-5][0-9]|6[0-4])$/.test(arg)) continue;
				if (
					arg === "0" ||
					arg === "-1" ||
					arg === "--1" ||
					/^-\d+$/.test(arg) ||
					/^--\d+$/.test(arg)
				)
					return { category: "broadcast-target", match: SAFE_REFUSAL };
				if (loopSearch && /^\$[A-Za-z_]/.test(arg))
					return { category: "loop-search", match: SAFE_REFUSAL };
			}
		}
	}
	return { category: undefined, match: undefined };
}

export function broadKillRefusal(toolName, toolArgs, mode = BROAD_KILL_MODE) {
	try {
		if (!isShellTool(toolName)) return undefined;
		const command = shellCommandArg(toolArgs);
		if (typeof command !== "string") {
			logCategory("malformed");
			return undefined;
		}
		const result = classifyBroadKill(command);
		if (!result.match) {
			if (result.category === "budget") logCategory("budget");
			return undefined;
		}
		const actualMode = normalizeMode(mode);
		if (actualMode === "off") return undefined;
		logCategory(result.category);
		if (actualMode === "log") return undefined;
		return SAFE_REFUSAL;
	} catch {
		logCategory("exception");
		return undefined;
	}
}
/**
 * The one Copilot error with no code: its enterprise login's credential
 * authority refusing (CLI 1.0.114). Matched by prefix; the text is never sent.
 */
const CREDENTIAL_AUTHORITY_PREFIXES = [
	"GitHub credential authority error:",
	"Execution failed: GitHub credential authority error:",
];
/**
 * F212: which lost-login error a native event is, or undefined. A 401
 * `authorization` by its type and status; the credential-authority refusal,
 * which has no code, by its message prefix. Any agent: a sub-agent's 401 is the
 * process's login too.
 * @returns {"authorization" | "credential-authority" | undefined}
 */
export function copilotAuthErrorKind(event) {
	if (event?.type !== "session.error") return undefined;
	const data = event.data ?? {};
	if (data.errorType === "authorization" && data.statusCode === 401) return "authorization";
	const message = typeof data.message === "string" ? data.message : "";
	return CREDENTIAL_AUTHORITY_PREFIXES.some((prefix) => message.startsWith(prefix))
		? "credential-authority"
		: undefined;
}
/** F174: how long a refused connection is tried again (a bounce closes the port for about a second). */
const RESTART_WAIT_MS = 20000;
const RESTART_FIRST_PAUSE_MS = 250;
const RESTART_MAX_PAUSE_MS = 4000;
/**
 * The routes that wait out a restart: the model's pij_send. The registration and inbox loops retry
 * with their own backoff, and the turn-boundary hooks answer at once, as the CLI's hooks do, so a
 * stopped daemon never holds a prompt or a stop.
 */
const WAITS_OUT_RESTART = new Set(["/v1/send"]);
/** Message ids already handed over, so a replayed event never runs a block twice. */
const TURN_END_TAKEN_LIMIT = 64;
/** Opens every cold-wake refusal's meta (crates/core/src/cold_wake.rs, plan 157 phase 2). */
const COLD_WAKE_CODE = "E-RS-COLD-WAKE";
const ERROR_BODY_LIMIT = 4096;
const hash = (value) => createHash("sha256").update(value).digest("hex");
const nonempty = (value) => typeof value === "string" && value.trim().length > 0;
const positiveInteger = (value) => Number.isSafeInteger(value) && value > 0;
const sameProcess = (seat, host) =>
	seat.proc?.pid === host.pid && seat.proc?.proc_start === host.proc_start;
const samePane = (seat, host) => (seat.pane ?? undefined) === (host.pane ?? undefined);

export class NativeError extends Error {
	constructor(message, retryable = false, safeDiagnostic = message, holdKind = undefined) {
		super(message);
		this.name = "NativeError";
		this.retryable = retryable;
		// Local NativeError text is authored here; remote/OS text must supply a safe projection.
		this.safeDiagnostic = safeDiagnostic;
		if (
			retryable &&
			(holdKind === "native-session" || holdKind === "native-holder" || holdKind === "receiver-gap")
		)
			this.holdKind = holdKind;
	}
}

/**
 * Plan 168: which of one Copilot process's sessions the human is using. Copilot
 * keeps every session's extension host alive after `/new` and the `--resume`
 * picker, so the daemon ranks same-process sessions by this report: the newest
 * main-agent `user.message` event (a typed or delivered prompt) wins, a session
 * with none never outranks one with history, and a tie goes to the later-loaded
 * extension host. The load time is this host's start, so re-registering never
 * counts as a later load. `last_user_message_at: null` means "observed none";
 * a history that could not be read is sent with `history_unknown: true`, which
 * the daemon ranks lowest (never a takeover from a live holder) until this
 * session's first live prompt sets a real value. Omitting the field entirely is
 * reserved for extensions that predate plan 168.
 */
export class NativePrecedence {
	constructor({ loadedAt, deadlineMs = NATIVE_RPC_DEADLINE_MS }) {
		if (!positiveInteger(loadedAt))
			throw new NativeError("Native precedence requires the extension host load time");
		this.loadedAt = loadedAt;
		this.deadlineMs = deadlineMs;
		this.lastUserMessageAt = null;
		this.scanned = false;
		// Each newer prompt, or a resume of this session, bumps the generation. A
		// native-holder refusal records the generation its own request carried;
		// only a newer change retries at once.
		this.generation = 0;
		this.refusedGeneration = 0;
		// Holder refusals in a row (F162); a prompt, a resume or a success clears it.
		this.holderRefusals = 0;
		this.waiters = new Set();
	}
	observe(event) {
		if (event?.type !== "user.message" || event.agentId != null) return;
		const at = Date.parse(event.timestamp);
		if (!positiveInteger(at) || (this.lastUserMessageAt !== null && at <= this.lastUserMessageAt))
			return;
		this.lastUserMessageAt = at;
		this.rearm();
	}
	/**
	 * A live event of this session. A resume is a change a standby retries on (F162);
	 * history replays only prompts, through `observe`.
	 */
	observeLive(event) {
		if (event?.type === "session.resume") this.rearm();
		else this.observe(event);
	}
	/** Retry at once, and give the standby its 30 s retries again. */
	rearm() {
		this.holderRefusals = 0;
		this.generation++;
		for (const wake of [...this.waiters]) wake();
	}
	/**
	 * Newest main-agent `user.message` in persisted history; done once it succeeds.
	 * A runtime that rejects the filtered read falls back to plain history pages.
	 * Every read is bounded by the deadline and by `signal`.
	 */
	async scan(eventLog, signal) {
		if (this.scanned) return;
		if (typeof eventLog?.read !== "function")
			throw new NativeError("Native history API eventLog.read is unavailable; precedence unknown");
		try {
			await this.scanPages(eventLog, signal, true);
		} catch (error) {
			if (signal?.aborted || error?.timedOut) throw error;
			await this.scanPages(eventLog, signal, false);
		}
	}
	async scanPages(eventLog, signal, filtered) {
		let cursor;
		for (;;) {
			const page = await boundedRead(
				() =>
					eventLog.read({
						direction: "backward",
						max: 128,
						...(filtered ? { types: ["user.message"], agentScope: "primary" } : {}),
						...(cursor === undefined ? {} : { cursor }),
					}),
				signal,
				this.deadlineMs,
			);
			if (
				!Array.isArray(page?.events) ||
				typeof page.hasMore !== "boolean" ||
				page.cursorStatus !== "ok" ||
				(page.hasMore && (typeof page.cursor !== "string" || page.cursor === cursor))
			)
				throw new NativeError("Native precedence history page is malformed; retrying", true);
			for (const event of page.events) this.observe(event);
			// Pages run newest first, so the first page holding a prompt holds the newest.
			if (this.lastUserMessageAt !== null || !page.hasMore) {
				this.scanned = true;
				return;
			}
			cursor = page.cursor;
		}
	}
	/** The current report, without marking it sent. */
	snapshot() {
		// A prompt seen live is newer than all history, so it is exact even unscanned.
		if (this.lastUserMessageAt === null && !this.scanned)
			return { last_user_message_at: null, loaded_at: this.loadedAt, history_unknown: true };
		return { last_user_message_at: this.lastUserMessageAt, loaded_at: this.loadedAt };
	}
	/** A native-holder refusal of a request built at `generation` (plan 168 F5). */
	refused(generation) {
		if (Number.isSafeInteger(generation))
			this.refusedGeneration = Math.max(this.refusedGeneration, generation);
		this.holderRefusals++;
	}
	/** A registration went through: no holder stands in the way (F162). */
	accepted() {
		this.holderRefusals = 0;
	}
	/** The standby's next timed retry: 30 s, or the slow check once stopped (F162). */
	standbyRetryMs() {
		return this.holderRefusals >= STANDBY_REFUSAL_LIMIT
			? STANDBY_STOPPED_RETRY_MS
			: STANDBY_RETRY_MS;
	}
	/**
	 * Slow standby retry, cut short by this session's own next prompt, a resume of
	 * it, or stop. A change newer than every refused request retries at once,
	 * whatever other request (a heartbeat, the other loop) carried it meanwhile.
	 */
	async standby(delay, signal) {
		throwIfStopped(signal);
		if (this.generation > this.refusedGeneration) return;
		const done = new AbortController();
		const linked = AbortSignal.any([signal, done.signal]);
		let wake;
		const prompted = new Promise((resolve) => {
			wake = resolve;
			this.waiters.add(wake);
		});
		try {
			await Promise.race([delay(this.standbyRetryMs(), linked).catch(() => undefined), prompted]);
		} finally {
			this.waiters.delete(wake);
			done.abort();
		}
		throwIfStopped(signal);
	}
}

/** One history read, bounded by a deadline and by the caller's stop signal. */
function boundedRead(read, signal, deadlineMs) {
	return new Promise((resolve, reject) => {
		let settled = false;
		const finish = (error, value) => {
			if (settled) return;
			settled = true;
			clearTimeout(timer);
			signal?.removeEventListener("abort", abort);
			if (error) reject(error);
			else resolve(value);
		};
		const abort = () => finish(signal.reason);
		const timer = setTimeout(() => {
			const error = new NativeError(
				"Native precedence history read timed out; precedence unknown",
				true,
			);
			error.timedOut = true;
			finish(error);
		}, deadlineMs);
		if (signal?.aborted) return abort();
		signal?.addEventListener("abort", abort, { once: true });
		Promise.resolve()
			.then(read)
			.then(
				(page) => finish(undefined, page),
				() => finish(new NativeError("Native precedence history read failed; retrying", true)),
			);
	});
}

/** Attach the current precedence at send time; an unreadable history says so. */
function withPrecedence(body, precedence) {
	return precedence ? { ...body, native_precedence: precedence.snapshot() } : body;
}

/** Register with the current precedence; a holder refusal records what it refused. */
async function registerWithPrecedence(client, body, signal, precedence) {
	const generation = precedence?.generation;
	try {
		const seat = await client.request("/v1/register", withPrecedence(body, precedence), signal);
		precedence?.accepted();
		return seat;
	} catch (error) {
		if (error?.holdKind === "native-holder") precedence?.refused(generation);
		throw error;
	}
}

/** Normalize the Linux kernel's unlinked executable marker before identity matching. */
export function normalizeExecutable(command) {
	const suffix = " (deleted)";
	const replaced = command.endsWith(suffix);
	return { command: replaced ? command.slice(0, -suffix.length) : command, replaced };
}

/** The daemon packs C-locale, local-time ps lstart as YYYYMMDDhhmmss. */
export function parseProcessStart(row) {
	const match =
		/^(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) ([A-Z][a-z]{2})\s+(\d{1,2}) (\d{2}):(\d{2}):(\d{2}) (\d{4})$/.exec(
			row.trim(),
		);
	if (!match) throw new NativeError("Could not parse host process start");
	const month =
		["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].indexOf(
			match[1],
		) + 1;
	const [day, hour, minute, second, year] = match.slice(2).map(Number);
	if (
		!month ||
		year < 1970 ||
		day < 1 ||
		day > new Date(Date.UTC(year, month, 0)).getUTCDate() ||
		hour > 23 ||
		minute > 59 ||
		second > 59
	)
		throw new NativeError("Invalid host process start calendar fields");
	return (
		year * 10000000000 + month * 100000000 + day * 1000000 + hour * 10000 + minute * 100 + second
	);
}

const git = async (args) =>
	// A wedged git must not block extension boot.
	(await promisify(execFile)("git", args, { encoding: "utf8", timeout: 2000 })).stdout;

/**
 * The loaded extension's identity, reported at registration like OMP's
 * (`.omp/extensions/pij/adapters/extension-build.ts`): the git short SHA, `+dirty`
 * when this directory has changes, and ` tree:` with this directory's git tree
 * id; else a framed hash of its runtime modules.
 */
export async function extensionBuildIdentity(directory) {
	const extension_path = await realpath(directory);
	try {
		// The commit and this directory's git tree id in one call. The tree is
		// what the daemon compares (F113); the extension imports nothing from
		// outside this directory (crates/testkit/tests/extension_closure.rs).
		const [head = "", tree = ""] = (
			await git(["-C", extension_path, "rev-parse", "HEAD", "HEAD:./"])
		)
			.trim()
			.split("\n");
		const dirty = (
			await git(["-C", extension_path, "status", "--porcelain", "--", extension_path])
		).trim();
		return {
			extension_build: `${head.slice(0, 10)}${dirty ? "+dirty" : ""} tree:${tree.slice(0, 10)}`,
			extension_path,
		};
	} catch {
		// Standalone installs (or unavailable git metadata) identify their source bytes instead.
	}
	const names = (await readdir(extension_path))
		.filter((name) => name.endsWith(".mjs") && !name.endsWith(".test.mjs"))
		.sort();
	const digest = createHash("sha256");
	for (const name of names) {
		const bytes = await readFile(join(extension_path, name));
		// Byte-length framing prevents filenames or contents from blurring record boundaries.
		digest.update(`${Buffer.byteLength(name)}:`);
		digest.update(name);
		digest.update(`${bytes.length}:`);
		digest.update(bytes);
	}
	return { extension_build: `hash:${digest.digest("hex").slice(0, 12)}`, extension_path };
}

/**
 * The rows one registration reads about itself (F222): its requested id, its
 * native session and its process. A closed row is among them, so a closed seat
 * can tell it was closed instead of retrying against a roster that omits it.
 */
export function relatedSeatsPath({ requestedId, sessionId, pid }) {
	const query = new URLSearchParams();
	if (nonempty(requestedId)) query.set("id", requestedId.trim());
	if (nonempty(sessionId)) query.set("session", sessionId);
	if (positiveInteger(pid)) query.set("pid", String(pid));
	return `/v1/seats/related?${query}`;
}

/**
 * Split the related rows into the open rows registration has always read (the
 * roster omits closed rows) and the closed rows, which only say a requested id
 * was closed. A closed same-session row is never re-taken.
 */
export function registrationRows(related) {
	if (!Array.isArray(related)) return { seats: related, closed: [] };
	return {
		seats: related.filter((seat) => seat.tombstoned_at == null),
		closed: related.filter((seat) => seat.tombstoned_at != null),
	};
}

/**
 * Native runtime identity is authoritative; launch environment is only corroborated intent.
 * `closed` (F222) are closed rows the daemon answered for this registration;
 * only the requested id's own closed row is read from them, to stop for good.
 */
export function chooseRegistration({
	sessionId,
	host,
	folder,
	seats,
	closed = [],
	env,
	extension,
}) {
	if (
		!nonempty(sessionId) ||
		!positiveInteger(host.pid) ||
		!positiveInteger(host.proc_start) ||
		!nonempty(folder) ||
		!Array.isArray(seats)
	)
		throw new NativeError("Invalid native host identity or roster");
	const live = seats.filter(
		(seat) => seat.tombstoned_at == null && !["dead", "tombstoned"].includes(seat.state),
	);
	const requestedId = env.PIJ_SESSION_ID?.trim();
	const requestedSpawn = env.PIJ_SPAWN_ID?.trim();
	const prebind =
		requestedId && requestedSpawn && host.pane
			? seats.find(
					(seat) =>
						seat.id === requestedId &&
						seat.harness === "copilot" &&
						!seat.relay &&
						seat.tombstoned_at == null &&
						seat.proc == null &&
						(seat.session == null || seat.session === sessionId) &&
						samePane(seat, host) &&
						seat.spawn_id === requestedSpawn,
				)
			: undefined;
	const candidates = seats.filter(
		(seat) => seat !== prebind && seat.harness === "copilot" && seat.session === sessionId,
	);
	if (candidates.filter((seat) => seat.tombstoned_at == null).length > 1)
		throw new NativeError(
			"Native session has multiple candidate Pij addresses; refreshing roster",
			true,
		);
	candidates.sort(
		(a, b) =>
			Number(a.tombstoned_at != null) - Number(b.tombstoned_at != null) ||
			(b.proc?.proc_start ?? -Infinity) - (a.proc?.proc_start ?? -Infinity) ||
			(a.id < b.id ? -1 : a.id > b.id ? 1 : 0),
	);
	const exact = live.filter((seat) => sameProcess(seat, host));
	if (
		exact.length > 1 ||
		exact.some(
			(seat) => seat.harness !== "copilot" || (!samePane(seat, host) && seat !== candidates[0]),
		)
	)
		throw new NativeError("Native process identity has conflicting seats or pane");
	// F196: whether the pane's other holders block this claim is the daemon's
	// call, because only it observes their liveness (the roster carries none).
	// It refuses every live row on the pane this check did, retires a holder
	// whose process is confirmed gone, and names a take-over for an unknown one.
	// A verified spawn allocation owns its id and parent; otherwise the session owns the address.
	const prior = prebind ?? candidates[0] ?? exact[0];
	// A same-process session rollover keeps its original launch environment on extension reload.
	const correlatedSuccessor =
		prior?.native_extension_delivery === true &&
		requestedSpawn &&
		prior.spawn_id === requestedSpawn &&
		sameProcess(prior, host);
	if (requestedId && (!prior || prior.id !== requestedId) && !correlatedSuccessor) {
		// F222: no open row yet is a spawn still writing its prebind, so retry. A
		// closed row of THIS launch never reopens, so stop: its owner closed it. The
		// launch is its spawn id, minted afresh for every spawn and revive; a closed
		// row of another spawn id is a prior incarnation whose id a revive or respawn
		// is reusing, and its fresh prebind comes after the child starts (R270-001).
		// Without a spawn id, only the same native session or process is this launch.
		const thisLaunch = (seat) =>
			requestedSpawn
				? seat.spawn_id === requestedSpawn
				: seat.session === sessionId || sameProcess(seat, host);
		if (
			!prior &&
			closed.some(
				(seat) => seat.id === requestedId && seat.tombstoned_at != null && thisLaunch(seat),
			)
		) {
			const error = new NativeError(
				`Pij seat ${requestedId} was closed; native registration stopped`,
				false,
				`this Pij seat (${requestedId}) was closed`,
			);
			error.closed = true;
			throw error;
		}
		throw new NativeError("Spawn prebind identity is not corroborated by the host process", !prior);
	}
	if (requestedSpawn && (!prior || prior.spawn_id !== requestedSpawn))
		throw new NativeError("Spawn correlation does not match observed process identity");
	const replacing = prior && nonempty(prior.session) && prior.session !== sessionId;
	// New identities are allocated by the daemon's normal memorable-name allocator.
	// Existing addresses, including older hash names, remain stable on resume.
	const id = !replacing && prior ? prior.id : "";
	const spawnId = prior?.spawn_id;
	return Object.freeze({
		id,
		harness: "copilot",
		harness_session: sessionId,
		folder,
		pid: host.pid,
		proc_start: host.proc_start,
		relay: false,
		native_extension_delivery: true,
		...(host.pane ? { pane: host.pane } : {}),
		...(replacing ? { supersedes: prior.id } : {}),
		...(spawnId ? { spawn_id: spawnId } : {}),
		...(prior?.parent ? { parent: prior.parent } : {}),
		...(extension
			? { extension_build: extension.extension_build, extension_path: extension.extension_path }
			: {}),
	});
}

function verifyRegisteredSeat(seat, registration) {
	if (
		!nonempty(seat?.id) ||
		(registration.id !== "" && seat.id !== registration.id) ||
		seat.harness !== "copilot" ||
		seat.session !== registration.harness_session ||
		!sameProcess(seat, registration) ||
		!samePane(seat, registration) ||
		seat.native_extension_delivery !== true
	)
		throw new NativeError(
			"Daemon registration identity/capability readback mismatch; native receiving refused",
		);
}

/** Resolve a new address before creating its durable journal namespace. */
/** `attempt` names why (plan 211): `explicit`, or `lease-retry` after a standby. */
export async function resolveRegistration(
	client,
	registration,
	signal,
	precedence,
	attempt = "explicit",
) {
	if (registration.id !== "") return registration;
	const seat = await registerWithPrecedence(
		client,
		{ ...registration, attempt },
		signal,
		precedence,
	);
	throwIfStopped(signal);
	verifyRegisteredSeat(seat, registration);
	const bound = { ...registration, id: seat.id };
	delete bound.supersedes;
	return Object.freeze(bound);
}

class InboxWaitDeadline extends Error {}

/** F174: a refused TCP connection, as Node's fetch reports it (cause code, or each of an AggregateError's). */
function refusedConnection(error) {
	let current = error;
	for (let depth = 0; depth < 5 && current !== null && typeof current === "object"; depth++) {
		if (current.code === "ECONNREFUSED") return true;
		if (Array.isArray(current.errors) && current.errors.length > 0)
			return current.errors.every((each) => each?.code === "ECONNREFUSED");
		current = current.cause;
	}
	return false;
}

export class DaemonClient {
	constructor({
		addr,
		stateDir,
		fetch: fetcher = globalThis.fetch,
		readKey = () => readFile(join(stateDir, "daemon.key"), "utf8"),
		requestTimeoutMs = 65000,
		restartWaitMs = RESTART_WAIT_MS,
		pause = (ms, signal) => sleep(ms, undefined, { signal }),
	}) {
		if (!/^(?:[a-zA-Z0-9_.-]+|\[[a-fA-F0-9:]+\]):\d+$/.test(addr))
			throw new NativeError("PIJ_RS_ADDR must be host:port, without a URL path");
		const url = new URL(`http://${addr}`);
		const port = Number(addr.slice(addr.lastIndexOf(":") + 1));
		if (!Number.isInteger(port) || port < 1 || port > 65535)
			throw new NativeError("PIJ_RS_ADDR requires a valid explicit port");
		this.url = url.origin;
		this.fetch = fetcher;
		this.readKey = readKey;
		this.requestTimeoutMs = requestTimeoutMs;
		this.restartWaitMs = restartWaitMs;
		this.pause = pause;
	}

	async request(path, body, signal) {
		return (await this.#requestEnvelope(path, body, signal)).data;
	}

	/**
	 * `duringTurn`: this claim is made while a turn a pij message started is
	 * still running (plan 214, C31); the daemon answers a `turn-wait` hold when
	 * the seat's mid-turn steering is off.
	 * `steer` is the seat's mid-turn steering as the daemon reports it (absent: off).
	 * @returns {Promise<{claims: unknown[], steer: boolean, hold: {kind: "consent" | "native-target" | "turn-wait", reason: string} | null}>}
	 */
	async claimInbox(tuple, signal, duringTurn = false) {
		const query = new URLSearchParams({
			...tuple,
			wait: "true",
			...(duringTurn ? { during_turn: "true" } : {}),
		});
		const envelope = await this.#requestEnvelope(`/v1/inbox?${query}`, undefined, signal, true);
		if (envelope.meta != null && typeof envelope.meta !== "string")
			throw new NativeError(
				"Malformed native inbox hold metadata; receiving held without acknowledgement",
			);
		const prefix = "native-consumer-held:";
		const reason = envelope.meta?.startsWith(prefix) ? envelope.meta.slice(prefix.length) : null;
		return {
			claims: envelope.data,
			steer: envelope.details?.mid_turn_steer === true,
			hold:
				reason === null
					? null
					: {
							kind: reason.startsWith("native-target-session:")
								? "native-target"
								: reason.startsWith("turn-wait")
									? "turn-wait"
									: "consent",
							reason,
						},
		};
	}

	async nativeSnapshot(tuple, signal) {
		const query = new URLSearchParams(tuple);
		// Revalidate the native incarnation; typing remains informational.
		const snapshot = await this.request(`/v1/inbox/typing?${query}`, undefined, signal);
		const proof = snapshot?.native_consumer;
		if (
			!proof ||
			proof.native_session !== tuple.native_session ||
			proof.pid !== tuple.pid ||
			proof.proc_start !== tuple.proc_start
		)
			throw new NativeError(
				"Native identity observation unavailable or invalid; receiving stopped without injection",
			);
		return snapshot;
	}

	/**
	 * F174: a refused connection is tried again, from 250 ms doubling to 4 s,
	 * for up to `restartWaitMs` (pauses and wall clock alike), then refused
	 * naming a restart. Only a refused connection: nothing reached the daemon,
	 * so a write cannot happen twice. A timeout, a reset or any reply is
	 * answered as before, and only the routes in WAITS_OUT_RESTART wait.
	 *
	 * The daemon that comes back has a new boot key, so the key is read again
	 * before each try. It publishes that key after it binds, so a try made with
	 * the key read just before can meet a 401: the bearer layer refuses before
	 * any handler runs, so that one is sent once more, with the key read again
	 * (review of #219, F001). Resolves to the response and the key last sent.
	 */
	async #fetchWaitingOutRestart(path, init, signal, key) {
		const waits = this.restartWaitMs > 0 && WAITS_OUT_RESTART.has(path.split("?")[0]);
		const deadline = Date.now() + this.restartWaitMs;
		let budget = this.restartWaitMs;
		let pause = RESTART_FIRST_PAUSE_MS;
		let recovering = false;
		for (;;) {
			let response;
			try {
				response = await this.fetch(`${this.url}${path}`, {
					...init,
					headers: { Authorization: `Bearer ${key}`, ...init.headers },
					signal,
				});
			} catch (error) {
				if (!waits || signal.aborted || !refusedConnection(error)) throw error;
				if (pause > budget || Date.now() + pause > deadline)
					throw new NativeError(
						`the daemon is restarting or down: retry, or run pij-rs ping (${this.url.slice("http://".length)} refused connections for ${Math.round(this.restartWaitMs / 1000)} s)`,
						true,
						"Pij daemon restarting or down",
					);
				await this.pause(pause, signal);
				budget -= pause;
				pause = Math.min(pause * 2, RESTART_MAX_PAUSE_MS);
				recovering = true;
				key = await this.#keyAgain(key);
				continue;
			}
			if (!recovering || response.status !== 401) return { response, key };
			recovering = false;
			await response.body?.cancel();
			key = await this.#keyAgain(key);
		}
	}

	/** The boot key read again; an unreadable or empty file keeps `held`. */
	async #keyAgain(held) {
		try {
			return (await this.readKey()).trim() || held;
		} catch {
			return held;
		}
	}

	async #requestEnvelope(path, body, signal, inboxWait = false) {
		let key;
		try {
			key = (await this.readKey()).trim();
		} catch {
			throw new NativeError(
				"Pij daemon.key unavailable; check PIJ_RS_STATE_DIR and daemon readiness",
				true,
			);
		}
		if (!key) throw new NativeError("Pij daemon.key is empty", true);
		const timeout = AbortSignal.timeout(this.requestTimeoutMs);
		const requestSignal = signal ? AbortSignal.any([signal, timeout]) : timeout;
		let response;
		let raw;
		try {
			({ response, key } = await this.#fetchWaitingOutRestart(
				path,
				{
					method: body === undefined ? "GET" : "POST",
					headers: body === undefined ? {} : { "Content-Type": "application/json" },
					...(body === undefined ? {} : { body: JSON.stringify(body) }),
				},
				requestSignal,
				key,
			));
			raw = await response.text();
		} catch (error) {
			if (signal?.aborted) throw signal.reason;
			if (error instanceof NativeError) throw error;
			// Only our unanswered long-poll deadline renews; body/read and foreign errors still fail.
			if (inboxWait && !response && timeout.aborted && error === timeout.reason)
				throw new InboxWaitDeadline();
			throw new NativeError(
				`Pij transport unavailable (${error?.name ?? "network error"}); retrying with refreshed credentials`,
				true,
				"Pij transport unavailable",
			);
		}
		let envelope;
		try {
			envelope = JSON.parse(raw);
		} catch {
			/* Preserve the real HTTP diagnostic below. */
		}
		if (!response.ok || envelope?.ok !== true || envelope.v !== 2 || !("data" in envelope)) {
			const diagnostic = raw.replaceAll(key, "[redacted]").slice(0, ERROR_BODY_LIMIT);
			const nativeUnavailable =
				(path.startsWith("/v1/inbox?") ||
					path.startsWith("/v1/inbox/typing?") ||
					path === "/v1/inbox/ack") &&
				response.status === 400 &&
				envelope?.ok === false &&
				envelope.v === 2 &&
				envelope.command === "pij inbox" &&
				envelope.error === "refused" &&
				envelope.meta ===
					"daemon/native-inbox: native-extension-unavailable: Copilot requires current native registration";
			// Only this typed registration refusal may project remote fields into the timeline.
			// Everything else retains its bounded raw diagnostic outside the native banner.
			const hostRefusal =
				path === "/v1/register" &&
				envelope?.ok === false &&
				envelope.v === 2 &&
				envelope.command === "pij register" &&
				envelope.error === "refused" &&
				typeof envelope.meta === "string" &&
				/^native Copilot registration refused: claimed pid is not an actual Copilot host executable; observed basename="[^"\\/\r\n]{1,255}", replaced=(?:true|false)$/.test(
					envelope.meta,
				);
			// Plan 211 (AC4): this address is retired and this session may not take
			// it; no retry can succeed, so the loops stop instead of re-registering.
			const retired =
				path === "/v1/register" &&
				response.status === 400 &&
				envelope?.v === 2 &&
				envelope.ok === false &&
				envelope.details?.code === "E-RS-SEAT-RETIRED";
			// F196: a pane recorded for a seat whose process the daemon cannot check.
			// Only validated fields are projected; the take-over command is rebuilt here.
			const paneHeld =
				path === "/v1/register" &&
				response.status === 400 &&
				envelope?.v === 2 &&
				envelope.ok === false &&
				envelope.details?.code === "E-RS-PANE-HELD" &&
				typeof envelope.details.pane === "string" &&
				/^%\d{1,9}$/.test(envelope.details.pane) &&
				typeof envelope.details.holder === "string" &&
				/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(envelope.details.holder);
			const registrationRetry =
				path === "/v1/register" &&
				response.status === 409 &&
				envelope?.v === 2 &&
				envelope.ok === false &&
				envelope.command === "pij register" &&
				envelope.error === "refused" &&
				envelope.details?.retryable === true;
			// Plan 157 phase 2: the cold-wake refusal names the price and both ways
			// forward, so its meta is the model's whole answer, verbatim.
			const coldWake =
				path === "/v1/send" &&
				response.status === 400 &&
				envelope?.ok === false &&
				envelope.v === 2 &&
				envelope.error === "refused" &&
				typeof envelope.meta === "string" &&
				envelope.meta.startsWith(`${COLD_WAKE_CODE}:`);
			// F222: a daemon older than this route answers 404; it serves the route
			// once restarted on current code, so registration waits for that.
			const routeAhead = path.startsWith("/v1/seats/related?") && response.status === 404;
			const projected = hostRefusal || coldWake ? envelope.meta.replaceAll(key, "[redacted]") : "";
			const error = new NativeError(
				coldWake ? projected : `Pij HTTP ${response.status}: ${diagnostic}`,
				nativeUnavailable ||
					registrationRetry ||
					routeAhead ||
					response.status === 401 ||
					response.status === 429 ||
					response.status >= 500,
				hostRefusal || coldWake
					? projected
					: retired
						? "this seat address is retired (E-RS-SEAT-RETIRED); stopped re-registering"
						: paneHeld
							? `pane ${envelope.details.pane} is recorded for seat ${envelope.details.holder}, whose process pij cannot check`
							: `Pij HTTP ${response.status}`,
				registrationRetry && ["native-session", "native-holder"].includes(envelope.details.hold)
					? envelope.details.hold
					: undefined,
			);
			error.status = response.status;
			// The daemon withdrew this incarnation's registration; re-attest before an outage.
			if (nativeUnavailable) error.revoked = true;
			if (coldWake) error.coldWake = true;
			if (retired) error.retired = true;
			if (paneHeld)
				error.takeOver = `pij-rs adopt ${envelope.details.pane} --harness copilot --take-over --why <reason>`;
			throw error;
		}
		return envelope;
	}
}

async function privateDirectory(path) {
	await mkdir(path, { recursive: true, mode: 0o700 });
	const info = await lstat(path);
	if (
		!info.isDirectory() ||
		info.isSymbolicLink() ||
		(process.getuid && info.uid !== process.getuid())
	)
		throw new NativeError(
			"Acceptance directory must be owned by the current user and not a symlink",
		);
	await chmod(path, 0o700);
}

async function syncDirectory(path) {
	const handle = await open(path, "r");
	try {
		await handle.sync();
	} finally {
		await handle.close();
	}
}

function validRecord(record, message) {
	return (
		record?.message?.msg_id === message.msg_id &&
		record.message.from_machine === message.from_machine &&
		nonempty(record.message.from) &&
		nonempty(record.message.to) &&
		typeof record.message.body === "string" &&
		(record.possibleRepeat === undefined || typeof record.possibleRepeat === "boolean") &&
		(record.state === "pending" || (record.state === "accepted" && nonempty(record.nativeId)))
	);
}

/** Each exclusive intent file is also an inter-process duplicate barrier. Nothing is evicted.
 *  A record is keyed by message identity, (origin machine, msg_id), never by a bare id. */
export class FileJournal {
	constructor(stateDir, registration) {
		this.root = join(stateDir, "native-extensions");
		this.base = join(this.root, "copilot");
		// Acceptance belongs to the conversation, not the live process resuming it.
		this.directory = join(
			this.base,
			hash(JSON.stringify([registration.id, registration.harness_session])),
		);
	}
	/** Local records keep their pre-federation place; a forwarded one lives under its own
	 *  machine's directory, so no id string can reach another origin's record (plan 164 F02). */
	directoryFor(message) {
		return message.from_machine === undefined
			? this.directory
			: join(this.directory, "peers", hash(message.from_machine));
	}
	path(message) {
		return join(this.directoryFor(message), `${hash(message.msg_id)}.json`);
	}
	async prepare(message) {
		await privateDirectory(this.root);
		await privateDirectory(this.base);
		await privateDirectory(this.directory);
		if (message.from_machine === undefined) return;
		await privateDirectory(join(this.directory, "peers"));
		await privateDirectory(this.directoryFor(message));
	}
	async load(message) {
		await this.prepare(message);
		const path = this.path(message);
		try {
			const info = await lstat(path);
			if (
				!info.isFile() ||
				info.isSymbolicLink() ||
				(info.mode & 0o077) !== 0 ||
				(process.getuid && info.uid !== process.getuid())
			)
				throw new NativeError("Unsafe acceptance record permissions or file type");
			const record = JSON.parse(await readFile(path, "utf8"));
			if (!validRecord(record, message))
				throw new NativeError("Malformed acceptance record; receive held for recovery");
			return record;
		} catch (error) {
			if (error.code === "ENOENT") return undefined;
			throw error;
		}
	}
	async begin(message) {
		await this.prepare(message);
		let handle;
		try {
			handle = await open(this.path(message), "wx", 0o600);
		} catch (error) {
			if (error.code === "EEXIST") return false;
			throw error;
		}
		try {
			await handle.writeFile(JSON.stringify({ state: "pending", message }));
			await handle.sync();
		} finally {
			await handle.close();
		}
		await syncDirectory(this.directoryFor(message));
		return true;
	}
	async rearm(message, nativeId, { possibleRepeat = false } = {}) {
		const record = await this.load(message);
		if (
			record?.state !== "accepted" ||
			record.nativeId !== nativeId ||
			!sameMessage(record.message, message)
		)
			return false;
		// A lease can expire while the old consumer is still alive. Only one may retire this acceptance.
		let handle;
		try {
			handle = await open(`${this.path(message)}.${hash(nativeId)}.retry`, "wx", 0o600);
		} catch (error) {
			if (error.code === "EEXIST") return false;
			throw error;
		}
		try {
			await handle.writeFile(JSON.stringify({ message, nativeId }));
			await handle.sync();
		} finally {
			await handle.close();
		}
		await syncDirectory(this.directoryFor(message));
		const current = await this.load(message);
		if (
			current?.state !== "accepted" ||
			current.nativeId !== nativeId ||
			!sameMessage(current.message, message)
		)
			return false;
		await this.#replace({
			state: "pending",
			message,
			...(possibleRepeat ? { possibleRepeat } : {}),
		});
		return true;
	}
	async accept(message, nativeId, { possibleRepeat = false } = {}) {
		if (!nonempty(nativeId)) throw new NativeError("Native acceptance did not supply a message ID");
		await this.#replace({
			state: "accepted",
			message,
			nativeId,
			...(possibleRepeat ? { possibleRepeat } : {}),
		});
	}
	async rollbackRearm(message, nativeId, { possibleRepeat = false } = {}) {
		const record = await this.load(message);
		if (record?.state !== "pending" || !sameMessage(record.message, message))
			throw new NativeError("Native retry intent changed; receiving held without reinjection");
		await this.accept(message, nativeId, { possibleRepeat });
		await unlink(`${this.path(message)}.${hash(nativeId)}.retry`);
		await syncDirectory(this.directoryFor(message));
	}
	async #replace(record) {
		const target = this.path(record.message);
		const temporary = `${target}.${randomUUID()}.tmp`;
		const handle = await open(temporary, "wx", 0o600);
		try {
			await handle.writeFile(JSON.stringify(record));
			await handle.sync();
		} finally {
			await handle.close();
		}
		try {
			await rename(temporary, target);
			await syncDirectory(this.directoryFor(record.message));
		} finally {
			await unlink(temporary).catch((error) => {
				if (error.code !== "ENOENT") throw error;
			});
		}
	}
}

function throwIfStopped(signal) {
	signal.throwIfAborted();
}

/** Cancel the wait, not an already-issued native send. Its durable intent remains ambiguous. */
export function abortable(promise, signal) {
	throwIfStopped(signal);
	return new Promise((resolve, reject) => {
		const abort = () => reject(signal.reason);
		signal.addEventListener("abort", abort, { once: true });
		Promise.resolve(promise)
			.then(resolve, reject)
			.finally(() => signal.removeEventListener("abort", abort));
	});
}

function messageFromClaim(claim, seat) {
	const message = claim?.message;
	if (
		!positiveInteger(claim?.job_id) ||
		!nonempty(message?.msg_id) ||
		!nonempty(message.from) ||
		(message.from_machine != null && !nonempty(message.from_machine)) ||
		message.to !== seat ||
		typeof message.body !== "string" ||
		message.command != null ||
		claim.command != null
	)
		throw new NativeError(
			"Malformed, unsupported command or wrong-recipient claim; receiving held without acknowledgement",
		);
	return {
		msg_id: message.msg_id,
		from: message.from,
		...(message.from_machine == null ? {} : { from_machine: message.from_machine }),
		to: message.to,
		body: message.body,
	};
}

/** Parse a human seat address, `<seat>` or `<seat>@<machine-alias>`, into a daemon
 *  destination or `{ error }`. Mirrors crates/core/src/address.rs `parse_destination`
 *  (pinned by crates/testkit/fixtures/golden/address/cases.json): `@@` is a literal
 *  `@` in the seat; the first unescaped `@` starts the alias, which cannot contain `@`. */
function parseDestination(input) {
	let seat = "";
	let machine;
	for (let i = 0; i < input.length; i++) {
		const character = input.charAt(i);
		if (machine !== undefined) {
			if (character === "@")
				return {
					error: "machine aliases cannot contain '@' — escape '@' only inside the seat as '@@'",
				};
			machine += character;
		} else if (character !== "@") seat += character;
		else if (input.charAt(i + 1) === "@") {
			i++;
			seat += "@";
		} else machine = "";
	}
	if (seat === "") return { error: "a seat address needs a seat id" };
	if (machine === "") return { error: "a qualified seat address needs a machine alias after '@'" };
	return machine === undefined ? { seat } : { seat, machine };
}

/** How a message's sender is shown, in the address grammar `parseDestination` reads back:
 *  `seat@machine` when the daemon stamped the paired machine it was forwarded from, so a
 *  remote seat never reads as a local one (plan 164 S7) and a reply to it reaches it (F01b). */
function senderLabel(message) {
	const seat = message.from.replaceAll("@", "@@");
	return message.from_machine === undefined ? seat : `${seat}@${message.from_machine}`;
}

/** The display prefix that identifies a delivered message in Copilot's queue snapshots. */
function queuePrefix(message) {
	return `[pij from ${JSON.stringify(senderLabel(message))}; msg_id=${JSON.stringify(message.msg_id)}]\n`;
}

const POSSIBLE_REPEAT_NOTICE = "[possible repeat: check whether you already acted on this]\n";

function sameMessage(left, right) {
	return (
		left?.msg_id === right.msg_id &&
		left.from === right.from &&
		left.from_machine === right.from_machine &&
		left.to === right.to &&
		left.body === right.body
	);
}

/**
 * Consumption and completion belong to one accepted native message, including after restart.
 *
 * Completion is ASKED, never inferred (plan 169, #46 review). Copilot's run
 * state is authoritative: `metadata.isProcessing()` is true for the whole run,
 * across every HydraFusion phase, steering message and abort (canary 2026-10-13,
 * Copilot 1.0.97-1), and `queue.pendingItems()` names what is still queued or
 * steering. Events only TRIGGER a question; which channel delivered them, in
 * what order, and to which turn they belong no longer decide anything.
 *
 * The owned message is complete once it was consumed (its own `user.message`,
 * by `messageId`), and a question asked after that finds the session not
 * processing, nothing steering, no unanswered turn prompt, and the message not
 * queued. Asking happens on a trigger ({@link RUN_TRIGGERS}) and, with or
 * without one, at least every {@link RUN_STATE_REASK_MS}, so a lost trigger
 * costs a delay, never a stuck inbox. A run that continues straight into a
 * queued prompt is waited out too: over-waiting is safe, early completion is not.
 */
export class NativeCompletion {
	constructor(message, cursor, replay = false, jobId, possibleRepeat = false) {
		this.msgId = message.msg_id;
		this.fromMachine = message.from_machine;
		this.jobId = jobId;
		this.from = message.from;
		this.messagePrefix = queuePrefix(message);
		this.injectedText = `${this.messagePrefix}${possibleRepeat ? POSSIBLE_REPEAT_NOTICE : ""}${message.body}`;
		this.markedPossibleRepeat = possibleRepeat;
		this.recovery = replay;
		this.tailCursor = cursor;
		this.emptyReads = 0;
		this.lastProbeAt = 0;
		// Set/read only inside probeReceiver; tracks how long an anchor-gap
		// condition has persisted for this completion so it can be retried in
		// place for a bounded window instead of holding on first occurrence.
		this.gapFirstSeenAt = undefined;
		this.live = !replay;
		this.cursor = replay ? undefined : cursor;
		this.replay = replay;
		this.pending = [];
		this.waiters = new Set();
		// Each event triggers at most once, whichever channel repeats it.
		this.triggered = new Set();
		this.lastAskAt = Number.NEGATIVE_INFINITY;
	}
	notify() {
		for (const wake of this.waiters) wake();
	}
	async wait(promise, terminal, signal) {
		let wake;
		const observed = new Promise((resolve) => {
			wake = () => {
				if (terminal ? this.terminal || this.trigger : this.consumption) resolve();
			};
			this.waiters.add(wake);
			wake();
		});
		try {
			return await abortable(Promise.race([promise, observed]), signal);
		} finally {
			this.waiters.delete(wake);
		}
	}
	bind(nativeId) {
		this.nativeId = nativeId;
		for (const event of this.pending) this.observe(event);
		this.pending = undefined;
	}
	observe(event, fresh = true, notify = true) {
		if (this.terminal) return;
		if (this.startupReplayPending) {
			if (event.id === this.consumption?.eventId) {
				this.startupReplayPending = false;
				return;
			}
			if (!fresh) return;
		}
		// A fresh root run end before this message was consumed lets the strict
		// discard check ask whether the host dropped it. A root abort, error or
		// fused completion can end a run with no turn_end or idle after it, and a
		// steer accepted into that run is then cleared unconsumed (review of #152,
		// F003): those ends count too. The check itself is unchanged.
		if (
			fresh &&
			!this.consumption &&
			!event.agentId &&
			nonempty(event.id) &&
			DISCARD_BOUNDARIES.has(event.type)
		) {
			this.boundary = event.id;
		}
		if (!this.nativeId) {
			// Keep correlation metadata only, never buffered prompts, tool arguments or model text.
			this.pending.push({
				type: event.type,
				id: event.id,
				agentId: event.agentId,
				data: { messageId: event.data?.messageId },
			});
			return;
		}
		if (event.agentId || !nonempty(event.id)) return;
		if (
			event.type === "user.message" &&
			(event.data?.messageId === this.nativeId ||
				(this.recovery && event.data?.content === this.injectedText))
		) {
			if (this.consumption) return;
			this.consumption = { eventId: event.id };
			this.injectedText = undefined;
			if (notify) this.notify();
			return;
		}
		// A trigger before consumption belongs to an earlier run; if this run's own
		// end arrived before its prompt was seen, the bounded re-ask still finds it.
		if (this.consumption && RUN_TRIGGERS.has(event.type) && !this.triggered.has(event.id)) {
			this.triggered.add(event.id);
			// The earliest trigger since the last question names the completion.
			this.trigger ??= { type: event.type, eventId: event.id };
			if (notify) this.notify();
		}
	}
	markPossibleRepeat() {
		if (this.markedPossibleRepeat) return;
		this.injectedText = `${this.messagePrefix}${POSSIBLE_REPEAT_NOTICE}${this.injectedText.slice(this.messagePrefix.length)}`;
		this.markedPossibleRepeat = true;
	}
	/**
	 * Whether a run-state question is due: after consumption, on a trigger, or
	 * once {@link RUN_STATE_REASK_MS} has passed since consumption or the last ask.
	 */
	needsAsk(now) {
		if (this.terminal || this.consumption === undefined) return false;
		// The re-ask period counts from consumption, never from before it.
		this.consumedAt ??= now;
		if (this.lastAskAt < this.consumedAt) this.lastAskAt = this.consumedAt;
		return this.trigger !== undefined || now - this.lastAskAt >= RUN_STATE_REASK_MS;
	}
	/**
	 * Apply one run-state answer: `processing` from `metadata.isProcessing()` and
	 * the `queue.pendingItems()` snapshot. Completes only when no run is active
	 * and nothing of this message can still run.
	 */
	settle({ processing, items, steeringMessages, withdrawableTurnMessageId }, now) {
		const trigger = this.trigger;
		this.trigger = undefined;
		this.lastAskAt = now;
		const prefix = queuePrefix({
			msg_id: this.msgId,
			from: this.from,
			from_machine: this.fromMachine,
		});
		if (
			this.terminal ||
			this.consumption === undefined ||
			processing ||
			steeringMessages.length > 0 ||
			withdrawableTurnMessageId !== undefined ||
			items.some(
				(item) =>
					item.id === this.nativeId ||
					item.messageId === this.nativeId ||
					item.displayText.startsWith(prefix),
			)
		)
			return;
		this.terminal = {
			type: trigger?.type ?? "run-state",
			eventId: trigger?.eventId ?? null,
		};
	}
}

/** Root events after which the run may have ended, so run state is asked again. */
export const RUN_TRIGGERS = new Set([
	"session.idle",
	"assistant.idle",
	"abort",
	"session.error",
	"assistant.turn_end",
	"session.fusion_completed",
]);

/** Root run ends that let a not-yet-consumed message be checked for discard. */
export const DISCARD_BOUNDARIES = new Set([
	"assistant.turn_end",
	"session.idle",
	"abort",
	"session.error",
	"session.fusion_completed",
]);

/** Run state is asked at least this often after consumption, trigger or not. */
export const RUN_STATE_REASK_MS = 30_000;

export class NativeBridge {
	constructor({
		registration,
		native,
		client,
		journal,
		report,
		delay = (ms, signal) => sleep(ms, undefined, { signal }),
		heartbeatDelay = (ms, signal) => sleep(ms, undefined, { signal }),
		activityDelay = (ms, signal) => sleep(ms, undefined, { signal }),
		now = Date.now,
		setTimer = setTimeout,
		clearTimer = clearTimeout,
		precedence,
	}) {
		this.registration = Object.freeze({ ...registration });
		this.native = native;
		this.client = client;
		this.journal = journal;
		this.report = report;
		this.delay = delay;
		this.heartbeatDelay = heartbeatDelay;
		this.activityDelay = activityDelay;
		this.now = now;
		this.precedence = precedence;
		this.setTimer = setTimer;
		this.clearTimer = clearTimer;
		this.observedAt = 0;
		this.observedSeq = 0;
		this.recentEventIds = new Set();
		this.receiverController = new AbortController();
		this.heartbeatController = new AbortController();
		this.controller = new AbortController();
		this.registered = false;
		this.running = undefined;
		this.unsubscribe = undefined;
		this.completion = undefined;
		// Plan 214 (P152-F002): the one watcher for the running pij-started turn.
		this.turnWatch = undefined;
		// Plan 214 (C31): the seat's mid-turn steering, as the daemon reported it
		// with the last claim. Unknown is off: the post-ack barrier holds.
		this.steerMidTurn = false;
		// Plan 158 addendum 3: busy/idle publication, serialized so a late
		// `working` can never land after `idle`.
		this.activity = Promise.resolve();
		this.activityState = undefined;
		/** F230: the latest state Copilot's events show; the one state worth sending. */
		this.activityObserved = undefined;
		/** Aborted when a newer state is observed, ending a retry's wait. */
		this.activityRetry = new AbortController();
		this.activityUnsupported = false;
		/** The last state the daemon accepted; stop settles a seat left `working`. */
		this.activityPublished = undefined;
		/** Plan 217: the latest `session.usage_info`, sent with each activity post. */
		this.context = undefined;
		/** This incarnation's report grant from its registration; none, no reports. */
		this.contextToken = undefined;
		this.stopped = undefined;
	}
	emit(kind, details = {}) {
		this.report({
			kind,
			seat: this.registration.id,
			nativeSession: this.registration.harness_session,
			...details,
		});
	}
	/**
	 * Stops synchronously. The returned promise settles once a seat that may still
	 * read `working` has published `idle`, bounded by HOOK_REQUEST_TIMEOUT_MS; it
	 * never rejects, and repeated stops share it.
	 */
	stop(cause = "stop") {
		if (this.controller.signal.aborted) return this.stopped;
		if (this.completion && !this.completion.terminal)
			this.emit("receiver-stopped", {
				cause,
				msgId: this.completion.msgId,
				jobId: this.completion.jobId,
				nativeMessageId: this.completion.nativeId ?? null,
			});
		this.registered = false;
		this.controller.abort();
		this.receiverController.abort();
		this.heartbeatController.abort();
		this.unsubscribe?.();
		this.unsubscribe = undefined;
		// The aborted signal settles any in-flight publication before this runs.
		this.stopped = this.activity.then(() => this.publishStopIdle());
		return this.stopped;
	}
	async publishStopIdle() {
		if (
			this.activityUnsupported ||
			(this.activityPublished !== "working" && this.activityState !== "working")
		)
			return;
		try {
			await this.client.request(
				"/v1/activity",
				{
					seat: this.registration.id,
					native_session: this.registration.harness_session,
					state: "idle",
				},
				AbortSignal.timeout(HOOK_REQUEST_TIMEOUT_MS),
			);
			this.activityPublished = "idle";
		} catch (error) {
			this.emit("activity-unpublished", {
				state: "idle",
				status: error?.status ?? null,
				safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : null,
			});
		}
	}
	run() {
		if (!this.running) this.running = this.consume();
		return this.running;
	}
	/** SDK cancellation cancels our wait; an issued send can still commit remotely. */
	nativeRpc(call, operation) {
		const signal = this.receiverController.signal;
		throwIfStopped(signal);
		return new Promise((resolve, reject) => {
			let settled = false;
			let timer;
			const finish = (error, value) => {
				if (settled) return;
				settled = true;
				this.clearTimer(timer);
				signal.removeEventListener("abort", abort);
				if (error) reject(error);
				else resolve(value);
			};
			const failure = (deadline) =>
				new NativeError(
					call === "native.send"
						? "Native send outcome is ambiguous; intent preserved without ack or reinjection"
						: `Native ${call} ${deadline ? "deadline exceeded" : "failed"}; receiving held without unproven acknowledgement or reinjection`,
					false,
					`${call} ${deadline ? `deadline exceeded (${NATIVE_RPC_DEADLINE_MS}ms)` : "failed"}${call === "native.send" ? "; send outcome ambiguous, intent preserved" : ""}`,
				);
			const abort = () => finish(signal.reason);
			signal.addEventListener("abort", abort, { once: true });
			timer = this.setTimer(() => {
				const error = failure(true);
				finish(error);
				this.holdReceiving(error);
			}, NATIVE_RPC_DEADLINE_MS);
			try {
				Promise.resolve(operation()).then(
					(value) => finish(undefined, value),
					() => finish(failure(false)),
				);
			} catch {
				finish(failure(false));
			}
		});
	}
	observeProgress(event) {
		if (!nonempty(event?.id) || this.recentEventIds.has(event.id)) return;
		// Bound callback/history overlap bookkeeping, never retaining event bodies.
		this.recentEventIds.add(event.id);
		if (this.recentEventIds.size > 256)
			this.recentEventIds.delete(this.recentEventIds.values().next().value);
		this.observedSeq = Math.min(Number.MAX_SAFE_INTEGER, this.observedSeq + 1);
		this.observedAt = Math.min(
			Number.MAX_SAFE_INTEGER,
			Math.max(this.observedAt, Math.floor(this.now())),
		);
	}
	holdReceiving(error) {
		if (this.receiverController.signal.aborted) return;
		this.emit("receive-held", {
			diagnostic: error.message,
			safeDiagnostic:
				error instanceof NativeError
					? error.safeDiagnostic
					: `non-native ${error?.name ?? "error"}`,
			action:
				"Inspect native history and durable acceptance before recovery; do not blindly resend or acknowledge.",
		});
		this.receiverController.abort(error);
		this.heartbeatController.abort();
	}
	/**
	 * `attempt` names why (plan 211): `explicit` (the first), `receive`,
	 * `heartbeat` or `lease-retry` (after a standby). The daemon only counts it.
	 */
	async register(attempt = this.reconnectRegistration ? "receive" : "explicit") {
		const signal = this.controller.signal;
		const registration = this.registration;
		// A boot-time history scan that failed retries here, bounded and stoppable;
		// a failure registers with `history_unknown` (ranked lowest) rather than blocking.
		await this.precedence?.scan(this.native.rpc?.eventLog, signal).catch((error) => {
			if (signal.aborted) throw error;
		});
		const seat = await registerWithPrecedence(
			this.client,
			{ ...(this.reconnectRegistration ?? registration), attempt },
			signal,
			this.precedence,
		);
		throwIfStopped(signal);
		verifyRegisteredSeat(seat, registration);
		// Plan 217 (review S153-001): only this registration's grant may report
		// the seat's context size. An older daemon issues none.
		this.contextToken = typeof seat?.context_token === "string" ? seat.context_token : undefined;
		this.registered = true;
		// F230: re-publish the latest state after every registration. A report
		// that failed across a daemon restart is otherwise lost, and a
		// same-process re-registration keeps the state the daemon last stored.
		this.republishActivity();
		if (!this.reconnectRegistration) {
			this.reconnectRegistration = { ...registration };
			delete this.reconnectRegistration.supersedes;
			this.emit("registered", {
				pid: registration.pid,
				procStart: registration.proc_start,
				pane: registration.pane ?? null,
				// Plan 168 evidence: the rank this session claimed with, in its own log.
				precedence: this.precedence?.snapshot() ?? null,
			});
		}
	}
	async keepReceiverAlive() {
		const signal = this.heartbeatController.signal;
		let retry = INITIAL_RETRY_MS;
		let unavailable = false;
		let reregister = false;
		let stoodBy = false;
		let observedAt = 0;
		let observedSeq = 0;
		while (!signal.aborted) {
			try {
				// A lease answer is never a permanent hold (plan 167 R2): a refused, stale
				// or unavailable lease re-attests and keeps renewing. Local observation
				// counters carry on and nothing is replayed as progress, so an older
				// daemon's frozen-progress brake clears only on a genuinely live event.
				if (reregister) {
					await this.register(stoodBy ? "lease-retry" : "heartbeat");
					throwIfStopped(signal);
					reregister = false;
					stoodBy = false;
				}
				if (this.observedSeq !== observedSeq) {
					// One logical tick per changed report handles clock rollback;
					// replaying many events must never invent future wall-clock seconds.
					observedAt = Math.min(Number.MAX_SAFE_INTEGER, Math.max(observedAt + 1, this.observedAt));
					observedSeq = this.observedSeq;
				}
				const lease = await this.client.request(
					"/v1/inbox/heartbeat",
					withPrecedence(
						{ ...this.tuple(), observed_at: observedAt, observed_seq: observedSeq },
						this.precedence,
					),
					signal,
				);
				throwIfStopped(signal);
				if (lease?.state === "stale" || lease?.state === "unavailable")
					throw new NativeError(
						`Native receiver lease answered ${lease.state}; re-registering`,
						true,
						`receiver lease ${lease.state}`,
					);
				if (
					lease?.state !== "live" ||
					!positiveInteger(lease.lease_ms) ||
					!positiveInteger(lease.renew_after_ms) ||
					lease.renew_after_ms >= lease.lease_ms
				)
					throw new NativeError("Native receiver lease response is malformed; re-registering");
				if (unavailable) this.emit("receiver-lease-restored");
				unavailable = false;
				retry = INITIAL_RETRY_MS;
				await this.heartbeatDelay(lease.renew_after_ms, signal);
			} catch (error) {
				if (signal.aborted) return;
				if (error instanceof NativeError && error.retired) {
					// Plan 211 (AC4): a retired address never comes back to this session;
					// stop both loops and say so once, instead of retrying every 5 s.
					this.holdReceiving(error);
					return;
				}
				if (error instanceof NativeError && error.holdKind === "native-holder") {
					// A newer same-process session holds the seat (plan 168): stand by
					// quietly, re-attesting on this session's own next prompt.
					reregister = true;
					stoodBy = true;
					try {
						await this.standby(signal, this.heartbeatDelay);
					} catch {
						return;
					}
					retry = INITIAL_RETRY_MS;
					continue;
				}
				if (!unavailable)
					this.emit("receiver-lease-unavailable", {
						safeDiagnostic:
							error instanceof NativeError ? error.safeDiagnostic : "lease renewal failed",
					});
				unavailable = true;
				reregister = true;
				// The daemon independently expires the lease if it cannot be renewed.
				try {
					await this.heartbeatDelay(retry, signal);
				} catch {
					return;
				}
				retry = Math.min(retry * 2, MAX_RETRY_MS);
			}
		}
	}
	tuple() {
		const r = this.registration;
		return { seat: r.id, native_session: r.harness_session, pid: r.pid, proc_start: r.proc_start };
	}
	/** Quiet standby (plan 168): a log line for diagnosis, never a timeline banner. */
	async standby(signal, delay = this.delay) {
		this.emit("standby", { retryMs: this.precedence?.standbyRetryMs() ?? STANDBY_RETRY_MS });
		if (this.precedence) await this.precedence.standby(delay, signal);
		else await delay(STANDBY_RETRY_MS, signal);
	}
	async consume() {
		const signal = this.receiverController.signal;
		let retry = INITIAL_RETRY_MS;
		let failureEpisode = false;
		let holdStarted;
		let standingBy = false;
		let revokedOnce = false;
		try {
			throwIfStopped(signal);
			if (
				typeof this.native.rpc?.eventLog?.tail !== "function" ||
				typeof this.native.rpc?.eventLog?.read !== "function"
			)
				throw new NativeError(
					"Native incremental history API eventLog.tail/read is unavailable; receiving held without acknowledgement",
				);
			// One subscription for the bridge's life: a receive hold stops receiving,
			// never turn-state publication (plan 167 R4). stop() alone unsubscribes.
			this.unsubscribe = this.native.on((event) => {
				this.observeActivity(event);
				if (signal.aborted) {
					if (event.type === "session.shutdown") this.stop("session.shutdown");
					return;
				}
				this.observeProgress(event);
				const completion = this.completion;
				// Capture the completion's pre-state, not the aftermath of this event.
				const metadata = [
					"user.message",
					"assistant.message",
					"session.idle",
					"session.error",
				].includes(event.type)
					? {
							completionNativeId: completion?.nativeId ?? null,
							completionLive: completion?.live ?? false,
							consumed: completion?.consumption !== undefined,
						}
					: undefined;
				completion?.observe(event);
				// The turn's watcher hears its run's end live too, when a later
				// steered message is the current completion (P152-F002).
				const owner = this.turnWatch?.owner;
				if (owner && owner !== completion) owner.observe(event);
				if (metadata)
					this.emit("native-event", {
						type: event.type,
						eventId: typeof event.id === "string" ? event.id : null,
						nativeMessageId:
							typeof event.data?.messageId === "string" ? event.data.messageId : null,
						parentId: typeof event.parentId === "string" ? event.parentId : null,
						agentId: typeof event.agentId === "string" ? event.agentId : null,
						interactionId:
							typeof event.data?.interactionId === "string" ? event.data.interactionId : null,
						...metadata,
						terminal: completion?.terminal
							? { type: completion.terminal.type, eventId: completion.terminal.eventId }
							: null,
						grade: "native-event-not-pij-ack",
					});
				if (event.type === "session.shutdown") this.stop("session.shutdown");
			});
			while (!signal.aborted) {
				try {
					if (!this.registered) {
						// A retry after a standby is a lease retry even before the first
						// registration succeeded (review of #148, F002).
						await this.register(
							standingBy ? "lease-retry" : !this.reconnectRegistration ? "explicit" : "receive",
						);
						if (holdStarted !== undefined || standingBy) {
							this.emit("connection-ready");
							retry = INITIAL_RETRY_MS;
						}
						holdStarted = undefined;
						standingBy = false;
					}
					if (!this.heartbeat) {
						await this.observeStartup();
						this.heartbeat = this.keepReceiverAlive();
					}
					// C31 (plan 214): a turn a pij message started no longer blocks the
					// next claim. Only a turn already ended is settled first; one still
					// running is claimed into, and the message steers in (send mode
					// immediate), unless the daemon says this seat's steering is off.
					// Steering off (or unknown: an older daemon says nothing) keeps the
					// barrier: the next claim waits for that turn to end.
					if (this.completion && (this.completion.terminal || !this.steerMidTurn))
						await (this.completion.settling ?? this.waitForCompletion());
					throwIfStopped(signal);
					const duringTurn =
						this.steerMidTurn && this.completion !== undefined && !this.completion.reported;
					// The running turn is still reported when it ends, while the
					// receiver waits in a claim.
					const turnEnded = duringTurn ? this.watchTurn(this.completion) : undefined;
					const { claims, hold, steer } = await this.client.claimInbox(
						this.tuple(),
						signal,
						duringTurn,
					);
					this.steerMidTurn = steer;
					throwIfStopped(signal);
					if (!Array.isArray(claims) || claims.length > 1)
						throw new NativeError("Expected zero or one native claim; receiving held");
					if (failureEpisode) this.emit("connection-ready");
					failureEpisode = false;
					revokedOnce = false;
					if (hold?.kind === "native-target") {
						this.emit("receive-held", {
							holdKind: hold.kind,
							diagnostic: hold.reason,
							safeDiagnostic: hold.reason,
							action:
								"Resume the targeted native session or use a new seat and intentionally reissue the message; no acknowledgement was sent.",
						});
						return;
					}
					if (hold?.kind === "turn-wait") {
						this.emit("turn-wait", { reason: hold.reason });
						await turnEnded;
						continue;
					}
					if (turnEnded && !hold && claims.length === 0) {
						// Nothing yet: claim again when the turn ends or the usual
						// retry comes round, whichever is first.
						await Promise.race([turnEnded, this.delay(retry, signal)]);
						continue;
					}
					if (hold || claims.length === 0) {
						if (hold) this.emit("consent-held", { reason: hold.reason, retryMs: retry });
						await this.delay(retry, signal);
						retry = Math.min(retry * 2, MAX_RETRY_MS);
						continue;
					}
					await this.deliver(claims[0]);
					retry = INITIAL_RETRY_MS;
				} catch (error) {
					if (signal.aborted) return;
					// R277-1: our own timeout proves nothing about the receive path (a
					// refusal may simply be late), so it neither ends an outage nor
					// starts one. The daemon answers an idle claim with an empty page
					// before this fires; that returned claim ends the outage above.
					if (!(error instanceof InboxWaitDeadline)) {
						if (!error.retryable) throw error;
						// A receiver-gap retry is purely about the event log catching up to a
						// live, busy turn — it carries no registration staleness, so forcing a
						// real /v1/register round-trip on every backoff cycle would be an
						// unrelated side effect of simply waiting.
						if (!(error instanceof NativeError && error.holdKind === "receiver-gap"))
							this.registered = false;
						if (error instanceof NativeError && error.holdKind === "native-holder") {
							standingBy = true;
							failureEpisode = false;
							revokedOnce = false;
							await this.standby(signal);
							retry = INITIAL_RETRY_MS;
							continue;
						}
						if (error instanceof NativeError && error.holdKind === "native-session") {
							const now = performance.now();
							holdStarted ??= now;
							const elapsedMs = now - holdStarted;
							if (elapsedMs >= HOLD_ESCALATION_MS) retry = HOLD_ESCALATED_RETRY_MS;
							failureEpisode = false;
							this.emit("registration-wait", {
								holdKind: error.holdKind,
								elapsedMs,
								retryMs: retry,
							});
						} else if (
							error instanceof NativeError &&
							error.revoked &&
							!failureEpisode &&
							!revokedOnce
						) {
							// A withdrawn registration re-attests once before it is called an
							// outage: a newer session holding the seat is a quiet standby.
							revokedOnce = true;
						} else {
							if (holdStarted !== undefined) retry = INITIAL_RETRY_MS;
							holdStarted = undefined;
							if (!failureEpisode)
								this.emit("reconnecting", {
									diagnostic: error.message,
									safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : null,
									holdKind: error instanceof NativeError ? error.holdKind : null,
									retryMs: retry,
								});
							failureEpisode = true;
						}
					}
					await this.delay(retry, signal);
					retry = Math.min(retry * 2, MAX_RETRY_MS);
				}
			}
		} catch (error) {
			if (!signal.aborted) this.holdReceiving(error);
		} finally {
			this.heartbeatController.abort();
			this.receiverController.abort();
		}
	}
	/**
	 * Report `completion` when its turn ends, without blocking the receiver
	 * (plan 214, C31). One watcher per turn, however many messages are steered
	 * into it (review of #152, P152-F002): the turn's first message owns the
	 * watcher (one history cursor, one run-state question per trigger or re-ask),
	 * and each later message joins it and is reported, with its own msg id, when
	 * the owner's run ends. A run that has ended means nothing of it is still
	 * processing or steering, so a message consumed in it has ended too. A
	 * message never joins a watcher whose owner already saw its end: it starts
	 * the next turn's. A failure surfaces to whoever awaits the result, never as
	 * an unhandled rejection, and the next caller starts a fresh watcher.
	 */
	watchTurn(completion) {
		if (completion.settling) return completion.settling;
		const watch = this.turnWatch;
		if (watch && !watch.owner.terminal && !watch.failed) {
			watch.members.add(completion);
			completion.settling = watch.settling;
			return watch.settling;
		}
		const next = { owner: completion, members: new Set([completion]), failed: false };
		next.settling = this.waitForCompletion(completion).then(() => {
			for (const member of next.members)
				if (member !== completion) this.reportShared(member, completion);
		});
		next.settling.catch(() => {
			next.failed = true;
			for (const member of next.members)
				if (member.settling === next.settling) member.settling = undefined;
			if (this.turnWatch === next) this.turnWatch = undefined;
		});
		this.turnWatch = next;
		completion.settling = next.settling;
		return next.settling;
	}
	/** A message steered into `owner`'s turn ended with it. */
	reportShared(member, owner) {
		if (member.reported) return;
		member.terminal ??= owner.terminal;
		member.reported = true;
		this.emit("native-completed", {
			msgId: member.msgId,
			nativeMessageId: member.nativeId,
			...owner.terminal,
			turnOwnerMsgId: owner.msgId,
			grade: "observed-native-terminal-not-model-success",
		});
	}
	async waitForCompletion(completion = this.completion) {
		if (completion.reported) return;
		this.emit("completion-wait", {
			msgId: completion.msgId,
			jobId: completion.jobId,
			nativeMessageId: completion.nativeId,
		});
		await this.waitForObservation(completion, true);
		const terminal = completion.terminal;
		throwIfStopped(this.receiverController.signal);
		completion.reported = true;
		this.emit("native-completed", {
			msgId: completion.msgId,
			nativeMessageId: completion.nativeId,
			...terminal,
			grade: "observed-native-terminal-not-model-success",
		});
	}
	async readEvents(completion) {
		// One outstanding SDK read per delivery; racing a callback must not fan out
		// uncancellable requests or retain full response bodies on a pending promise.
		if (!completion.reading) {
			completion.reading = (async () => {
				const page = await this.nativeRpc("eventLog.read", () =>
					this.native.rpc.eventLog.read({
						cursor: completion.cursor,
						max: 128,
						includeEphemeral: false,
					}),
				);
				throwIfStopped(this.receiverController.signal);
				if (
					!Array.isArray(page?.events) ||
					page.events.length > 128 ||
					typeof page.cursor !== "string" ||
					typeof page.hasMore !== "boolean" ||
					page.cursorStatus !== "ok" ||
					(page.hasMore && page.cursor === completion.cursor)
				)
					throw new NativeError(
						"Native incremental history cursor expired or page malformed; receiving held without reinjection",
					);
				for (const event of page.events) {
					this.observeProgress(event);
					completion.observe(event, !completion.replay);
					if (nonempty(event.id)) completion.lastEventId = event.id;
				}
				completion.cursor = page.cursor;
				completion.hasMore = page.hasMore;
				if (!page.hasMore) {
					if (completion.replay) completion.replayComplete = true;
					completion.replay = false;
				}
				completion.emptyReads = page.events.length ? 0 : (completion.emptyReads ?? 0) + 1;
				if (
					!page.hasMore &&
					completion.emptyReads >= RECEIVER_EMPTY_READ_LIMIT &&
					this.now() - completion.lastProbeAt >= RECEIVER_PROBE_INTERVAL_MS
				)
					await this.probeReceiver(completion);
			})().finally(() => {
				completion.reading = undefined;
			});
		}
		return completion.reading;
	}
	async observeStartup() {
		// A recycled child must prove its current SDK view before asking an old
		// lease to renew. This is observation only, never consumption/terminal proof.
		const page = await this.nativeRpc("eventLog.read", () =>
			this.native.rpc.eventLog.read({ direction: "backward", max: 128, includeEphemeral: false }),
		);
		if (
			!Array.isArray(page?.events) ||
			page.events.length > 128 ||
			typeof page.cursor !== "string" ||
			typeof page.hasMore !== "boolean" ||
			page.cursorStatus !== "ok"
		)
			throw new NativeError(
				"Native startup observation page is unavailable or malformed; receiving held",
			);
		this.startupEvidence = [];
		for (const event of page.events) {
			this.observeProgress(event);
			if (event.type !== "user.message" || event.agentId || !nonempty(event.id)) continue;
			this.startupEvidence.push({
				id: event.id,
				messageId: event.data?.messageId,
				contentHash: typeof event.data?.content === "string" ? hash(event.data.content) : undefined,
			});
		}
	}
	async verifyReplayTail(completion) {
		const tail = await this.nativeRpc("eventLog.tail", () => this.native.rpc.eventLog.tail());
		if (typeof tail?.cursor !== "string")
			throw new NativeError("Native recovery history tail is malformed; receiving held");
		const page = await this.nativeRpc("eventLog.read", () =>
			this.native.rpc.eventLog.read({ direction: "backward", max: 128, includeEphemeral: false }),
		);
		throwIfStopped(this.receiverController.signal);
		if (
			!Array.isArray(page?.events) ||
			page.events.length > 128 ||
			typeof page.cursor !== "string" ||
			typeof page.hasMore !== "boolean" ||
			page.cursorStatus !== "ok"
		)
			throw new NativeError("Native recovery history endpoint is unavailable; receiving held");
		for (const event of page.events) completion.observe(event, false, false);
		if (completion.consumption) return false;
		if (page.events.length === 0) return !completion.lastEventId && !page.hasMore;
		const lastId = page.events.at(-1)?.id;
		if (!nonempty(lastId)) return false;
		if (lastId === completion.lastEventId) return true;
		const anchor = page.events.findIndex((event) => event.id === completion.lastEventId);
		if (anchor < 0) return false;
		completion.lastEventId = lastId;
		completion.cursor = tail.cursor;
		completion.tailCursor = tail.cursor;
		return false;
	}
	async probeReceiver(completion) {
		const signal = this.receiverController.signal;
		completion.lastProbeAt = this.now();
		const tail = await this.nativeRpc("eventLog.tail", () => this.native.rpc.eventLog.tail());
		if (typeof tail?.cursor !== "string")
			throw new NativeError("Native receiver progress tail is malformed; receiving held");
		if (tail.cursor === completion.tailCursor || tail.cursor === completion.cursor) {
			completion.tailCursor = tail.cursor;
			return;
		}
		// Capture the FORWARD continuation before reading a chronological bounded tail
		// window. A backward read cursor points to older events and must never replace it.
		const page = await this.nativeRpc("eventLog.read", () =>
			this.native.rpc.eventLog.read({
				direction: "backward",
				max: 128,
				includeEphemeral: false,
			}),
		);
		throwIfStopped(signal);
		if (
			!Array.isArray(page?.events) ||
			page.events.length === 0 ||
			page.events.length > 128 ||
			typeof page.cursor !== "string" ||
			typeof page.hasMore !== "boolean" ||
			page.cursorStatus !== "ok"
		)
			throw new NativeError("Native receiver progress gap is inaccessible; receiving held");
		const anchor = page.events.findIndex((event) => event.id === completion.lastEventId);
		if (anchor === page.events.length - 1) {
			completion.gapFirstSeenAt = undefined;
			completion.tailCursor = tail.cursor;
			return;
		}
		// A completed replay and a contiguous tail account for every event in this gap.
		if (anchor < 0 || !completion.replayComplete) completion.discardUncertain = true;
		const start = anchor < 0 ? 0 : anchor + 1;
		const consumedBefore = Boolean(completion.consumption);
		for (let index = start; index < page.events.length; index++) {
			const event = page.events[index];
			this.observeProgress(event);
			// A recovered historical boundary is never authority to re-inject an
			// accepted message whose consumption may have fallen in the gap.
			completion.observe(event, false, false);
		}
		if (completion.recovery && !consumedBefore && completion.consumption) {
			completion.notify?.();
			return;
		}
		// A window that shows a consumed run's possible end is settled by asking,
		// not by holding on the missing anchor: run state, not ancestry, decides.
		if (completion.msgId && anchor < 0 && !completion.terminal && completion.trigger)
			await this.askRunEnded(completion);
		if (completion.msgId && anchor < 0 && !completion.terminal) {
			completion.gapFirstSeenAt ??= this.now();
			const elapsedMs = this.now() - completion.gapFirstSeenAt;
			const message =
				"Native receiver progress gap lacks correlated terminal evidence; receiving held without acknowledgement or reinjection";
			if (elapsedMs < HOLD_ESCALATION_MS) {
				// Retry in place: the queryable event log can lag a live, busy turn
				// that the push channel is still delivering on. Leave receiverController
				// and heartbeatController untouched — the main loop's existing generic
				// retryable branch backs off and calls probeReceiver again.
				throw new NativeError(message, true, message, "receiver-gap");
			}
			// The gap has outlived the retry window: fall back to today's exact
			// non-retryable hold.
			const error = new NativeError(message);
			this.holdReceiving(error);
			throw error;
		}
		completion.gapFirstSeenAt = undefined;
		const previousEventId = completion.lastEventId ?? null;
		completion.lastEventId = page.events.at(-1).id;
		completion.cursor = tail.cursor;
		completion.tailCursor = tail.cursor;
		completion.emptyReads = 0;
		completion.replay = false;
		this.emit("receiver-rebaselined", {
			msgId: completion.msgId ?? null,
			jobId: completion.jobId ?? null,
			gap: {
				afterEventId: previousEventId,
				throughEventId: completion.lastEventId,
				observed: page.events.length - start,
				contiguous: anchor >= 0,
			},
		});
		completion.notify?.();
	}
	async waitForObservation(completion, terminal = false, message) {
		const signal = this.receiverController.signal;
		let retry = INITIAL_RETRY_MS;
		while (!(terminal ? completion.terminal : completion.consumption)) {
			throwIfStopped(signal);
			// Ask before reading: a history gap must not keep an ended run waiting.
			if (terminal && completion.needsAsk(this.now())) {
				await this.askRunEnded(completion);
				if (completion.terminal) return;
			}
			try {
				await completion.wait(this.readEvents(completion), terminal, signal);
			} catch (error) {
				if (signal.aborted || error instanceof NativeError) throw error;
				throw new NativeError(
					"Native incremental history could not be read; accepted delivery held without reinjection or unproven acknowledgement",
				);
			}
			throwIfStopped(signal);
			if (terminal ? completion.terminal : completion.consumption) return;
			if (terminal && completion.needsAsk(this.now())) continue;
			if (completion.hasMore) continue;
			if (
				message &&
				(completion.boundary || completion.replayComplete) &&
				(await this.canRetryDiscarded(completion, message))
			)
				return true;
			await completion.wait(this.delay(retry, signal), terminal, signal);
			retry = Math.min(retry * 2, MAX_RETRY_MS);
		}
	}
	/**
	 * Ask Copilot whether the consumed message's run has ended
	 * ({@link NativeCompletion#settle}). Unsupported or malformed answers hold
	 * receiving: completion is never guessed without them.
	 */
	async askRunEnded(completion) {
		const signal = this.receiverController.signal;
		const label = "Native completion";
		try {
			const pending = await this.readQueueSnapshot(label);
			const processing = await this.readProcessing(label);
			completion.settle({ ...pending, processing }, this.now());
		} catch (error) {
			if (signal.aborted || error instanceof NativeError) throw error;
			throw new NativeError(
				`${label} run-state snapshot failed; receiving held without acknowledgement`,
			);
		}
	}
	/** A validated `queue.pendingItems()` snapshot. */
	async readQueueSnapshot(label) {
		const queue = this.native.rpc?.queue;
		const metadata = this.native.rpc?.metadata;
		if (typeof queue?.pendingItems !== "function" || typeof metadata?.isProcessing !== "function")
			throw new NativeError(
				`${label} requires supported queue and processing APIs; receiving held`,
			);
		const pending = await this.nativeRpc("queue.pendingItems", () => queue.pendingItems());
		throwIfStopped(this.receiverController.signal);
		if (
			!Array.isArray(pending?.items) ||
			!pending.items.every((item) => nonempty(item?.id) && typeof item.displayText === "string") ||
			!Array.isArray(pending.steeringMessages) ||
			!pending.steeringMessages.every((item) => typeof item === "string") ||
			(pending.inFlightSteeringCount !== undefined &&
				(!Number.isSafeInteger(pending.inFlightSteeringCount) ||
					pending.inFlightSteeringCount < 0)) ||
			(pending.withdrawableTurnMessageId !== undefined &&
				!nonempty(pending.withdrawableTurnMessageId))
		)
			throw new NativeError(`${label} received malformed queue snapshot; receiving held`);
		return pending;
	}
	/** A validated `metadata.isProcessing()` answer. */
	async readProcessing(label) {
		const metadata = this.native.rpc.metadata;
		const state = await this.nativeRpc("metadata.isProcessing", () => metadata.isProcessing());
		throwIfStopped(this.receiverController.signal);
		if (typeof state?.processing !== "boolean")
			throw new NativeError(`${label} received malformed processing snapshot; receiving held`);
		return state.processing;
	}
	/**
	 * Whether a message not yet consumed when its run ended was dropped, so it
	 * may be sent again. A message still queued or a run still processing is
	 * waiting, not dropped, whatever a history gap left uncertain (F124: the
	 * gap check used to come first and held a steer that was consumed 4.4 s
	 * later). Only the resend needs that certainty: see
	 * {@link NativeBridge#waitOutUncertainDiscard}.
	 */
	async canRetryDiscarded(completion, message) {
		const signal = this.receiverController.signal;
		const label = "Native discard recovery";
		try {
			const initialEventId = completion.lastEventId;
			const initialObservedSeq = this.observedSeq;
			const pending = await this.readQueueSnapshot(label);
			const prefix = queuePrefix(message);
			const ownedQueued =
				pending.items.some(
					(item) => item.id === completion.nativeId || item.displayText.startsWith(prefix),
				) || pending.steeringMessages.some((item) => item.startsWith(prefix));
			const diagnostic = {
				jobId: completion.jobId ?? null,
				boundaryObserved: Boolean(completion.boundary),
				replayComplete: completion.replayComplete === true,
				processing: null,
				ownedQueued,
				inflightCount: pending.inFlightSteeringCount ?? null,
				historyUncertain: Boolean(completion.discardUncertain),
				rearmOutcome: "not-attempted",
			};
			const report = (outcome) => {
				diagnostic.rearmOutcome = outcome;
				diagnostic.historyUncertain = Boolean(completion.discardUncertain);
				completion.discardDiagnostic = diagnostic;
				const signature = JSON.stringify(diagnostic);
				if (completion.lastDiscardDiagnostic !== signature) {
					completion.lastDiscardDiagnostic = signature;
					this.emit("discard-recovery-check", diagnostic);
				}
			};
			if (
				ownedQueued ||
				pending.inFlightSteeringCount > 0 ||
				(completion.replayComplete &&
					(pending.items.length > 0 ||
						pending.steeringMessages.length > 0 ||
						pending.withdrawableTurnMessageId))
			) {
				report("waiting");
				return false;
			}
			diagnostic.processing = await this.readProcessing(label);
			if (diagnostic.processing) {
				report("waiting");
				return false;
			}
			// A fresh cursor read after both snapshots catches consumption whose
			// live callback was omitted. Drain pages before concluding absence.
			do {
				await this.readEvents(completion);
			} while (completion.hasMore && !completion.consumption);
			// Empty queue + idle is not proof of non-consumption if the forward
			// cursor is silently stale. Check the independent authority before rearm.
			if (!completion.consumption) await this.probeReceiver(completion);
			if (completion.recovery && !completion.consumption) {
				if (
					!(await this.verifyReplayTail(completion)) ||
					completion.lastEventId !== initialEventId
				) {
					report("waiting");
					return false;
				}
				const after = await this.readQueueSnapshot(label);
				if (
					after.items.length > 0 ||
					after.steeringMessages.length > 0 ||
					after.inFlightSteeringCount > 0 ||
					after.withdrawableTurnMessageId ||
					(await this.readProcessing(label)) ||
					!(await this.verifyReplayTail(completion))
				) {
					report("waiting");
					return false;
				}
				const final = await this.readQueueSnapshot(label);
				if (
					final.items.length > 0 ||
					final.steeringMessages.length > 0 ||
					final.inFlightSteeringCount > 0 ||
					final.withdrawableTurnMessageId ||
					(await this.readProcessing(label)) ||
					this.observedSeq !== initialObservedSeq
				) {
					report("waiting");
					return false;
				}
			}
			if (!completion.consumption && completion.discardUncertain) {
				report("uncertain");
				return this.waitOutUncertainDiscard(completion);
			}
			report(completion.consumption ? "consumed" : "eligible");
			return !completion.consumption;
		} catch (error) {
			if (signal.aborted || error instanceof NativeError) throw error;
			throw new NativeError(
				"Native discard recovery queue, processing or history snapshot failed; receiving held without reinjection",
			);
		}
	}
	/**
	 * Queue empty, run idle, consumption unseen, and a history gap means it may
	 * have been consumed unseen: never resend. Keep waiting, re-reading history
	 * on the usual backoff with the lease still renewing, so late evidence of
	 * consumption settles it. Hold only once the gap has outlived
	 * HOLD_ESCALATION_MS, as a receiver gap does.
	 */
	waitOutUncertainDiscard(completion) {
		completion.uncertainSince ??= this.now();
		const elapsedMs = this.now() - completion.uncertainSince;
		if (elapsedMs >= HOLD_ESCALATION_MS)
			throw new NativeError(
				"Native receiver progress gap cannot prove discarded consumption; receiving held without reinjection",
			);
		if (!completion.uncertainReported) {
			completion.uncertainReported = true;
			this.emit("discard-uncertain", {
				msgId: completion.msgId,
				jobId: completion.jobId ?? null,
				nativeMessageId: completion.nativeId,
				holdAfterMs: HOLD_ESCALATION_MS,
			});
		}
		return false;
	}
	async newCompletion(message, replay = false, jobId, possibleRepeat = false) {
		const tail = await this.nativeRpc("eventLog.tail", () => this.native.rpc.eventLog.tail());
		throwIfStopped(this.receiverController.signal);
		if (typeof tail?.cursor !== "string")
			throw new NativeError("Native incremental history baseline is malformed; receiving held");
		const completion = new NativeCompletion(message, tail.cursor, replay, jobId, possibleRepeat);
		if (!replay) {
			// The SDK tail cursor also counts ephemeral events, which includeEphemeral:false
			// reads never return. Anchor the baseline to the newest durable event so the
			// progress probe can tell ephemeral-only tail movement from a real durable gap.
			// Read after tail: any event between the two precedes our send either way.
			const page = await this.nativeRpc("eventLog.read", () =>
				this.native.rpc.eventLog.read({ direction: "backward", max: 1, includeEphemeral: false }),
			);
			throwIfStopped(this.receiverController.signal);
			if (!Array.isArray(page?.events) || page.events.length > 1 || page.cursorStatus !== "ok")
				throw new NativeError(
					"Native incremental history baseline anchor is malformed; receiving held",
				);
			if (this.completion?.recovery && page.events[0])
				this.completion.observe(page.events[0], false);
			if (nonempty(page.events[0]?.id)) completion.lastEventId = page.events[0].id;
		}
		return completion;
	}
	async enqueue(message, completion, onSendFailure) {
		const signal = this.receiverController.signal;
		throwIfStopped(signal);
		const prompt = completion.injectedText;
		this.completion = completion;
		let nativeId;
		try {
			nativeId = await this.nativeRpc("native.send", () =>
				this.native.send({ prompt, mode: "immediate" }),
			);
		} catch (error) {
			// A deadline aborts the receiver; the send can still commit after we stop.
			if (onSendFailure && !signal.aborted) await onSendFailure();
			throw error;
		}
		throwIfStopped(signal);
		if (!nonempty(nativeId))
			throw new NativeError("Native send returned no message ID; acceptance ambiguous");
		completion.bind(nativeId);
		await this.journal.accept(message, nativeId, {
			possibleRepeat: completion.markedPossibleRepeat,
		});
		throwIfStopped(signal);
		this.emit("native-accepted", {
			msgId: message.msg_id,
			nativeMessageId: nativeId,
			grade: "native-accepted-not-model-complete",
		});
		return {
			state: "accepted",
			message,
			nativeId,
			...(completion.markedPossibleRepeat ? { possibleRepeat: true } : {}),
		};
	}
	async #prepareNewSend() {
		const signal = this.receiverController.signal;
		throwIfStopped(signal);
		await abortable(this.client.nativeSnapshot(this.tuple(), signal), signal);
		throwIfStopped(signal);
	}
	async deliver(claim) {
		const signal = this.receiverController.signal;
		const proof = claim?.native_consumer;
		const expected = this.tuple();
		if (
			!proof ||
			proof.native_session !== expected.native_session ||
			proof.pid !== expected.pid ||
			proof.proc_start !== expected.proc_start
		)
			throw new NativeError(
				"Native consumer proof absent or mismatched; no injection or acknowledgement",
			);
		const message = messageFromClaim(claim, this.registration.id);
		let record = await this.journal.load(message);
		throwIfStopped(signal);
		if (!record) {
			await this.#prepareNewSend();
			throwIfStopped(signal);
			const completion = await this.newCompletion(message, false, claim.job_id);
			throwIfStopped(signal);
			if (await this.journal.begin(message)) {
				record = await this.enqueue(message, completion);
			} else record = await this.journal.load(message);
		}
		throwIfStopped(signal);
		if (!record || !sameMessage(record.message, message))
			throw new NativeError("Duplicate message ID has conflicting content; receive held");
		if (record.state !== "accepted" || !nonempty(record.nativeId))
			throw new NativeError(
				"Previous native send is ambiguous; held without reinjection or acknowledgement",
			);
		if (
			this.completion?.msgId !== message.msg_id ||
			this.completion.fromMachine !== message.from_machine ||
			this.completion.nativeId !== record.nativeId
		) {
			this.completion = await this.newCompletion(
				message,
				true,
				claim.job_id,
				record.possibleRepeat === true,
			);
			const expectedHash = hash(this.completion.injectedText);
			this.completion.bind(record.nativeId);
			for (const evidence of this.startupEvidence ?? []) {
				if (
					!this.completion.consumption &&
					(evidence.messageId === record.nativeId ||
						(evidence.contentHash !== undefined && evidence.contentHash === expectedHash))
				) {
					const alreadyConsumed = Boolean(this.completion.consumption);
					this.completion.observe(
						{ type: "user.message", id: evidence.id, data: { messageId: record.nativeId } },
						false,
					);
					if (!alreadyConsumed && this.completion.consumption)
						this.completion.startupReplayPending = true;
				}
			}
		}
		while (await this.waitForObservation(this.completion, false, message)) {
			throwIfStopped(signal);
			await this.#prepareNewSend();
			if (this.completion.consumption) break;
			const completion = await this.newCompletion(message, false, claim.job_id);
			if (!(await this.canRetryDiscarded(this.completion, message))) continue;
			if (this.completion.consumption) break;
			const possibleRepeat = this.completion.recovery || record.possibleRepeat === true;
			if (possibleRepeat) completion.markPossibleRepeat();
			const rearmed = await this.journal.rearm(message, record.nativeId, { possibleRepeat });
			this.emit("discard-recovery-check", {
				...this.completion.discardDiagnostic,
				rearmOutcome: rearmed ? "rearmed" : "not-owned",
			});
			if (!rearmed)
				throw new NativeError(
					"Native discard retry intent is already owned or ambiguous; receiving held without reinjection",
				);
			throwIfStopped(signal);
			if (this.completion.consumption) {
				await this.journal.accept(message, record.nativeId, {
					possibleRepeat: record.possibleRepeat === true,
				});
				break;
			}
			const discarded = this.completion;
			let rolledBack = false;
			try {
				record = await this.enqueue(message, completion, async () => {
					await this.journal.rollbackRearm(message, record.nativeId, { possibleRepeat });
					if (possibleRepeat) discarded.markPossibleRepeat();
					this.completion = discarded;
					rolledBack = true;
					this.emit("native-requeue-failed", { jobId: claim.job_id });
				});
			} catch (error) {
				if (rolledBack && !signal.aborted)
					throw new NativeError(
						"Native recovery submission failed before acceptance; retrying",
						true,
						"native recovery submission failed; retrying",
					);
				throw error;
			}
			this.emit("native-requeued", {
				msgId: message.msg_id,
				nativeMessageId: record.nativeId,
				discardedNativeId: discarded.nativeId,
				boundaryId: discarded.boundary,
				...(possibleRepeat ? { possibleRepeat: true } : {}),
			});
		}
		throwIfStopped(signal);
		const acknowledged = await this.client.request(
			"/v1/inbox/ack",
			{ ...this.tuple(), job_id: claim.job_id },
			signal,
		);
		throwIfStopped(signal);
		if (acknowledged !== claim.job_id)
			throw new NativeError("Daemon ack did not confirm this job ID");
		this.emit("inbox-acknowledged", {
			jobId: claim.job_id,
			msgId: message.msg_id,
			nativeMessageId: record.nativeId,
			grade: "native-consumed-not-model-complete",
		});
	}
	/**
	 * Foreground turns only: sub-agent turns never flip the seat's busy/idle state.
	 * A HydraFusion turn emits no root turn_start until its commit, so its routing
	 * is the start of work (plan 169).
	 *
	 * F207: a root `assistant.turn_end` is NOT idle. Copilot emits it at every
	 * tool boundary and starts the next phase ms later (wallaby and opossum at
	 * 00:02:06Z: idle, then working 4 ms after), and that blip closed two seats
	 * mid memory turn. The turn ends at `session.idle`, which Copilot emits once
	 * its run is no longer processing.
	 *
	 * F212: a lost login (see `copilotAuthErrorKind`) is reported once the run
	 * ends, after that run's idle publication, so the daemon decides on a seat
	 * whose turn is over.
	 */
	observeActivity(event) {
		const lostLogin = copilotAuthErrorKind(event);
		if (lostLogin) this.lostLogin = lostLogin;
		if (event?.agentId) return;
		if (event?.type === "session.usage_info") this.observeContext(event.data);
		// A fused turn that ends without a commit ends at its aggregate completion
		// or abort. A failed route does not: its fallback model still runs the turn.
		const state =
			event?.type === "assistant.turn_start" || event?.type === "session.fusion_route_started"
				? "working"
				: ["session.idle", "session.fusion_completed", "abort"].includes(event?.type)
					? "idle"
					: undefined;
		if (state && state !== this.activityObserved) {
			this.activityObserved = state;
			this.activityRetry.abort();
			this.activityRetry = new AbortController();
		}
		if (state && state !== this.activityState && !this.activityUnsupported) {
			this.activityState = state;
			this.activity = this.activity.then(() => this.publishActivity(state));
		}
		if (state === "idle" && this.lostLogin) {
			const kind = this.lostLogin;
			this.lostLogin = undefined;
			this.activity = this.activity.then(() => this.reportLostLogin(kind));
		}
	}
	/**
	 * F212: tell the daemon this seat's Copilot lost its login. It decides
	 * (restart, or a notice to the parent and prime); this only reports. Never
	 * throws, carries no error text, and an older daemon's 404 is ignored.
	 */
	async reportLostLogin(kind) {
		if (!this.registered || this.controller.signal.aborted) return;
		try {
			const answer = await this.client.request(
				AUTH_ERROR_ROUTE,
				// R254-004: the process it ran in, so a late report from a process
				// a /restart replaced is refused, never read as the new one's.
				{ ...this.tuple(), kind },
				AbortSignal.any([this.controller.signal, AbortSignal.timeout(HOOK_REQUEST_TIMEOUT_MS)]),
			);
			this.emit("lost-login-reported", { lostLogin: kind, action: answer?.action ?? null });
		} catch (error) {
			if (this.controller.signal.aborted) return;
			this.emit("lost-login-unreported", {
				lostLogin: kind,
				status: error?.status ?? null,
				safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : null,
			});
		}
	}
	/**
	 * Plan 217: Copilot's `session.usage_info` is ephemeral (never in
	 * events.jsonl), so the daemon cannot read this session's size from its
	 * transcript. Keep the latest; the next activity post carries it.
	 */
	observeContext(data) {
		const tokens = data?.currentTokens;
		if (!Number.isSafeInteger(tokens) || tokens < 0) return;
		const window = data?.tokenLimit;
		this.context = {
			context_tokens: tokens,
			...(Number.isSafeInteger(window) && window > 0 ? { context_window_tokens: window } : {}),
		};
	}
	/**
	 * F230: send the latest observed state again, as it is now: queued behind
	 * any publication in flight, it must not read a state observed after it,
	 * or an older state queued behind it would land last (review of #284). A
	 * retry waiting for the same state ends its wait, so this one sends at once.
	 */
	republishActivity() {
		const state = this.activityObserved;
		if (!state || this.activityUnsupported) return;
		this.activityState = state;
		this.activityRetry.abort();
		this.activityRetry = new AbortController();
		this.activity = this.activity.then(() => this.publishActivity(state));
	}
	/**
	 * F230: a failed report is retried after each wait in ACTIVITY_RETRY_MS,
	 * then dropped until the next observed transition or registration publishes
	 * again. A newer observed state supersedes it at once, so only the
	 * latest state is ever sent.
	 */
	async publishActivity(state) {
		for (let attempt = 0; ; attempt++) {
			// Retries only: a first send keeps the order states were observed in.
			if (attempt > 0 && this.activityObserved !== state) return;
			const superseded = this.activityRetry.signal;
			if (this.activityUnsupported || !this.registered || this.controller.signal.aborted) {
				// Not published: the next observed transition must try again.
				if (this.activityState === state) this.activityState = undefined;
				return;
			}
			const body = {
				seat: this.registration.id,
				native_session: this.registration.harness_session,
				state,
			};
			const token = this.contextToken;
			const context = token && this.context ? { ...this.context, context_token: token } : undefined;
			try {
				try {
					await this.client.request(
						"/v1/activity",
						{ ...body, ...context },
						this.controller.signal,
					);
				} catch (error) {
					// A refused report (a grant from before a daemon restart, or a
					// daemon that knows no reports) still publishes the state; reports
					// resume with the next registration's grant.
					if (!context || ![400, 422].includes(error?.status) || this.controller.signal.aborted)
						throw error;
					if (this.contextToken === token) this.contextToken = undefined;
					await this.client.request("/v1/activity", body, this.controller.signal);
				}
				this.activityPublished = state;
				return;
			} catch (error) {
				if (this.controller.signal.aborted) return;
				// An older daemon has no activity route; stop asking for this runtime.
				if (error?.status === 404) this.activityUnsupported = true;
				this.emit("activity-unpublished", {
					state,
					status: error?.status ?? null,
					safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : null,
				});
				// A newer state was observed (even before this attempt began): it is
				// queued behind this one, so this never waits to retry a state the
				// seat has left (review of #284).
				if (this.activityObserved !== state) return;
				const wait = ACTIVITY_RETRY_MS[attempt];
				if (this.activityUnsupported || wait === undefined) {
					if (this.activityState === state) this.activityState = undefined;
					return;
				}
				try {
					await this.activityDelay(wait, AbortSignal.any([this.controller.signal, superseded]));
				} catch {
					// Stopped, or a newer state is queued behind this one.
					return;
				}
			}
		}
	}
	/**
	 * Claim this seat's held FYIs for a typed prompt (plan 158). The daemon's
	 * block is the only rendering; it passes through verbatim. Never throws.
	 */
	async claimFyis() {
		if (!this.registered || this.controller.signal.aborted) return undefined;
		try {
			const claim = await this.client.request(
				"/v1/fyi/claim",
				{
					seat: this.registration.id,
					native_session: this.registration.harness_session,
					via: "hook:copilot",
				},
				AbortSignal.any([this.controller.signal, AbortSignal.timeout(HOOK_REQUEST_TIMEOUT_MS)]),
			);
			return claim?.count > 0 && nonempty(claim.block)
				? { additionalContext: claim.block }
				: undefined;
		} catch (error) {
			this.emit("fyi-claim-failed", {
				safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : null,
			});
			return undefined;
		}
	}
	/**
	 * Plan 226: hand the run's final text to the daemon when it ends with a pij
	 * block, show the human one line, and return the agent-stop hook's answer:
	 * a block (one follow-up turn) only on failure, and only when this stop is
	 * not itself a follow-up. Never throws; no block, no call.
	 */
	async turnEnd(text, stopHookActive) {
		if (!this.registered || this.controller.signal.aborted || !endsWithPijFence(text))
			return undefined;
		let outcome;
		try {
			const result = await this.client.request(
				TURN_END_ROUTE,
				{ text, caller: replyCaller(this.registration), via: "hook:copilot" },
				AbortSignal.any([this.controller.signal, AbortSignal.timeout(TURN_END_TIMEOUT_MS)]),
			);
			outcome = turnEndOutcome(result, stopHookActive);
			this.emit("turn-end", { outcome: result?.outcome ?? null, ran: result?.ran ?? null });
		} catch (error) {
			if (this.controller.signal.aborted) return undefined;
			outcome = turnEndUnreached(error, stopHookActive);
			this.emit("turn-end-unreached", {
				status: error?.status ?? null,
				safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : null,
			});
		}
		if (outcome.line !== undefined)
			await Promise.resolve()
				.then(() => this.native.log(outcome.line, { level: outcome.level }))
				.catch(() => this.emit("turn-end-unshown"));
		return outcome.block === undefined ? undefined : { decision: "block", reason: outcome.block };
	}
	async send(input) {
		if (!this.registered || this.controller.signal.aborted)
			return { ok: false, error: "Pij native session is not registered; no message sent" };
		if (!nonempty(input?.to) || !nonempty(input?.message))
			return { ok: false, error: "pij_send requires nonempty to and message strings" };
		const force = input.force === true;
		// The daemon refuses these too; refusing here sends nothing at all.
		if (force && input.fyi === true)
			return { ok: false, error: `${COLD_WAKE_CODE}: force wakes a message; never with fyi` };
		if (force && !nonempty(input.reason))
			return {
				ok: false,
				error: `${COLD_WAKE_CODE}: force needs a non-empty reason saying why the wake is worth it`,
			};
		const destination = parseDestination(input.to);
		if (destination.error !== undefined)
			return { ok: false, error: `pij_send: ${destination.error}; no message sent` };
		const inReplyTo = input.in_reply_to;
		if (inReplyTo !== undefined && (!nonempty(inReplyTo) || /\s/.test(inReplyTo)))
			return {
				ok: false,
				error: "pij_send: in_reply_to must be one id with no spaces; no message sent",
			};
		const msgId = randomUUID();
		try {
			const receipt = await this.client.request(
				"/v1/send",
				{
					from: this.registration.id,
					to: destination,
					body: input.message,
					msg_id: msgId,
					...(input.fyi === true ? { fyi: true } : {}),
					...(force ? { force: true, reason: input.reason } : {}),
					// Every send carries this seat's registered identity and folder:
					// a role send finds its project from the cwd, and (F154) a reply
					// binds to this seat (by pane, or by native session when
					// paneless) so a holder's reply answers the request it names.
					caller: replyCaller(this.registration),
					...(inReplyTo === undefined ? {} : { in_reply_to: inReplyTo }),
				},
				this.controller.signal,
			);
			throwIfStopped(this.controller.signal);
			if (receipt?.msg_id !== msgId)
				throw new NativeError("Daemon send receipt has a different message ID");
			return {
				ok: true,
				receipt,
				grade: "pij-receipt-not-model-complete",
				// Plan 159: a held FYI that looks like a question; still held.
				...(typeof receipt.warning === "string" ? { warning: receipt.warning } : {}),
			};
		} catch (error) {
			if (error?.coldWake === true)
				return { ok: false, msg_id: msgId, error: error.message, grade: "refused-not-sent" };
			return { ok: false, msg_id: msgId, error: error.message, grade: "send-outcome-unconfirmed" };
		}
	}
}

/** The caller context every send carries: the registration the daemon already holds. */
export function replyCaller(registration) {
	return {
		PIJ_SESSION_ID: registration.id,
		HARNESS_SESSION_ID: registration.harness_session,
		...(registration.pane ? { TMUX_PANE: registration.pane } : {}),
		cwd: registration.folder,
	};
}

/**
 * Plan 226: the cheap tail check before any daemon call. The text, trimmed at
 * the end, closes a fence, and some line opens a `pij` one. The daemon does the
 * real parse; this only spares the call on the turns that cannot have a block.
 */
export function endsWithPijFence(text) {
	if (typeof text !== "string" || !text.trimEnd().endsWith("```")) return false;
	return text.split("\n").some((line) => line.trimStart().startsWith("```pij"));
}

/**
 * Plan 226: the root agent's last reply in the current run, from the native
 * event stream. Sub-agent messages are ignored; a new prompt or an abort starts
 * over; a message is handed over at most once.
 */
export class TurnEndTracker {
	constructor() {
		this.last = undefined;
		this.taken = new Set();
	}
	observe(event) {
		if (!event || nonempty(event.agentId)) return;
		if (event.type === "user.message" || event.type === "abort") this.last = undefined;
		else if (
			event.type === "assistant.message" &&
			nonempty(event.data?.messageId) &&
			typeof event.data.content === "string"
		)
			this.last = { messageId: event.data.messageId, content: event.data.content };
	}
	/** The run's final text, once; undefined when there is none or it was taken. */
	take() {
		const last = this.last;
		this.last = undefined;
		if (!last || this.taken.has(last.messageId)) return undefined;
		this.taken.add(last.messageId);
		if (this.taken.size > TURN_END_TAKEN_LIMIT) this.taken.delete(this.taken.values().next().value);
		return last.content;
	}
}

/**
 * Plan 226: what the human sees and whether the seat gets its one follow-up
 * turn. `result` is the daemon's turn-end data; `followup` set means it failed.
 * The follow-up is given only when this stop is not itself a follow-up.
 * @returns {{line?: string, level: "info" | "warning", block?: string}}
 */
export function turnEndOutcome(result, stopHookActive) {
	const failed = nonempty(result?.followup);
	const summary = nonempty(result?.summary) ? result.summary : failed ? "pij ✗ block failed" : "";
	if (!failed) return { ...(summary ? { line: summary } : {}), level: "info" };
	return stopHookActive
		? { line: `${summary} (no follow-up: this turn was already one)`, level: "warning" }
		: { line: summary, level: "warning", block: result.followup };
}

/**
 * Plan 226: the daemon never answered with a result. A refusal (an HTTP status)
 * ran nothing; a lost or timed-out call may have run some of the block, so the
 * seat is told not to resend blindly.
 */
export function turnEndUnreached(error, stopHookActive) {
	const refused = Number.isInteger(error?.status) && error.status >= 400 && error.status < 500;
	const reason =
		clipReason(
			error instanceof NativeError ? error.safeDiagnostic : refused ? `HTTP ${error.status}` : "",
		) || "the daemon did not answer";
	const [line, followup] = refused
		? [
				`pij ✗ block not run: the daemon refused it (${reason})`,
				`[pij] Your end-of-turn pij block did not run: the daemon refused it (${reason}). Nothing was sent.\nFix it and end your reply with a corrected pij block, or say why not.`,
			]
		: [
				`pij ? block outcome unknown: ${reason}`,
				`[pij] Your end-of-turn pij block's outcome is unknown (${reason}): some of its commands may have run.\nCheck before you resend any of them, or say why not.`,
			];
	return turnEndOutcome({ summary: line, followup }, stopHookActive);
}

/** How much of a no-result reason the human and the seat see. */
export const TURN_END_REASON_CHARS = 120;

/**
 * A transport or refusal reason: its first line, trimmed, control characters
 * escaped, cut at TURN_END_REASON_CHARS (as OMP's `clipReason`).
 */
export function clipReason(reason) {
	const first = (String(reason ?? "").split("\n")[0] ?? "").trim();
	// biome-ignore lint/suspicious/noControlCharactersInRegex: escaping them is the point
	const escaped = first.replace(/[\u0000-\u001f\u007f-\u009f]/g, (ch) => {
		return `\\u{${ch.charCodeAt(0).toString(16)}}`;
	});
	const chars = Array.from(escaped);
	return chars.length <= TURN_END_REASON_CHARS
		? escaped
		: `${chars.slice(0, TURN_END_REASON_CHARS).join("")}…`;
}

/** Follow OS parent links; neither the extension child nor pane shell is the host. */
export async function resolveNativeHost({ parentPid, inspectProcess, pane, paneProcess }) {
	if (pane !== undefined && (!/^%\d+$/.test(pane) || !positiveInteger(paneProcess)))
		throw new NativeError("Native pane identity could not be observed");
	const seen = new Set();
	let pid = parentPid;
	let host;
	let inPane = pane === undefined;
	while (positiveInteger(pid) && pid > 1 && seen.size < 64 && !seen.has(pid)) {
		seen.add(pid);
		const observed = await inspectProcess(pid);
		if (observed.pid !== pid || !positiveInteger(observed.proc_start))
			throw new NativeError("Native ancestor identity changed during observation");
		if (!host && /(?:^|[/\\])copilot(?:\.exe)?$/.test(observed.command)) host = observed;
		if (pid === paneProcess) inPane = true;
		if (host && inPane) break;
		pid = observed.ppid;
	}
	if (!host || !inPane)
		throw new NativeError(
			"Cannot verify a Copilot host ancestor in the exact pane; native registration refused",
		);
	const confirmed = await inspectProcess(host.pid);
	if (
		confirmed.proc_start !== host.proc_start ||
		confirmed.ppid !== host.ppid ||
		confirmed.command !== host.command
	)
		throw new NativeError("Native host incarnation changed during observation");
	return Object.freeze({
		pid: host.pid,
		proc_start: host.proc_start,
		...(pane === undefined ? {} : { pane }),
	});
}

/** Native timeline diagnostics share an episode across bootstrap and receive reconnects. */
export function createNativeReporter({ log, capture }) {
	let unavailable = false;
	let registrationWaiting = false;
	let registrationEscalated = false;
	let standingBy = false;
	let bannerShown = false;
	return (event) => {
		if (event.kind === "registered" || event.kind === "connection-ready") {
			unavailable = false;
			registrationWaiting = false;
			registrationEscalated = false;
			if (standingBy) capture({ kind: "standby-ended" });
			standingBy = false;
			// Plan 168 R8: an "unavailable" line left on screen reads as a live outage,
			// so the recovery that follows one is shown exactly once.
			const recovered = bannerShown;
			bannerShown = false;
			if (event.kind === "registered") capture(event);
			if (!recovered) return;
			return Promise.resolve()
				.then(() => log("[pij native] reconnected", { level: "info" }))
				.catch(() => capture({ kind: "native-diagnostic-unavailable", failureKind: event.kind }));
		}
		// Plan 168: standing by behind a newer same-process session is not an outage;
		// it is logged once per episode and never shown on the native timeline.
		if (event.kind === "standby") {
			unavailable = false;
			registrationWaiting = false;
			registrationEscalated = false;
			if (!standingBy) capture(event);
			standingBy = true;
			return;
		}
		if (event.kind === "registration-wait" && event.holdKind === "native-session") {
			unavailable = false;
			capture({
				kind: event.kind,
				holdKind: event.holdKind,
				elapsedMs: event.elapsedMs,
				retryMs: event.retryMs,
			});
			const escalated = event.elapsedMs >= HOLD_ESCALATION_MS;
			if (escalated ? registrationEscalated : registrationWaiting || !(event.elapsedMs >= 10000))
				return;
			registrationWaiting = true;
			registrationEscalated ||= escalated;
			const message = escalated
				? "[pij native] still waiting for this pane's resumed Copilot session after 10 min; pij delivery is unavailable in this window"
				: "[pij native] waiting for this pane's resumed Copilot session";
			return Promise.resolve()
				.then(() => log(message, { level: "info" }))
				.catch(() => capture({ kind: "native-diagnostic-unavailable", failureKind: event.kind }));
		}
		if (event.kind === "native-requeued") {
			capture(event);
			return Promise.resolve()
				.then(() => log("📨 re-queued 1 pij messages after interrupt", { level: "info" }))
				.catch(() => capture({ kind: "native-diagnostic-unavailable", failureKind: event.kind }));
		}
		if (
			["registration-wait", "reconnecting", "receive-held", "extension-unavailable"].includes(
				event.kind,
			)
		) {
			registrationWaiting = false;
			registrationEscalated = false;
			if (unavailable && !["receive-held", "extension-unavailable"].includes(event.kind)) return;
			unavailable = true;
			bannerShown = true;
			const advice =
				event.kind === "receive-held"
					? event.holdKind === "native-target"
						? "queued work targets another native session; resume that native session or use a new seat and intentionally reissue the message; receiving stopped without acknowledgement; outgoing pij_send remains available"
						: "receiving held; inspect native history and acceptance before recovery, do not blindly resend or acknowledge"
					: event.kind === "extension-unavailable"
						? event.closed
							? // F222: a /restart inherits this launch's ids and stops again; a revive or new spawn mints a new launch.
								`${event.safeDiagnostic}; pij delivery is off and no retry is scheduled; revive this seat or spawn a new one to rejoin pij; ordinary Copilot remains usable`
							: event.takeOver
								? // F196: a restart alone meets the same holder; the take-over clears it.
									`native registration failed: ${event.safeDiagnostic}; take the pane over with \`${event.takeOver}\` (from this pane, or ask the prime), then /restart; ordinary Copilot remains usable`
								: `native registration failed: ${event.safeDiagnostic ?? "native initialization failed"}; no retry is scheduled — restart the Copilot CLI (/restart or relaunch) to recover; ordinary Copilot remains usable`
						: event.kind === "reconnecting" && event.holdKind === "receiver-gap"
							? "native receiver progress is temporarily lagging behind a live turn; retrying in place, not a Pij daemon issue; ordinary Copilot remains usable"
							: "check the Pij daemon and PIJ_RS_ADDR/PIJ_RS_STATE_DIR; retrying when available; ordinary Copilot remains usable";
			// Never project the raw diagnostic: HTTP/OS errors may carry bodies or credentials.
			// The stderr log keeps the SAFE diagnostic so a hold is diagnosable after the fact.
			capture({
				kind: event.kind,
				holdKind: event.holdKind ?? null,
				safeDiagnostic: event.safeDiagnostic ?? null,
				retryMs: event.retryMs ?? null,
			});
			return Promise.resolve()
				.then(() => log(`[pij native] unavailable: ${event.kind}; ${advice}`, { level: "info" }))
				.catch(() => capture({ kind: "native-diagnostic-unavailable", failureKind: event.kind }));
		}
		capture(event);
	};
}
