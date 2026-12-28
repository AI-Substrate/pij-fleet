import { execFile } from "node:child_process";
import { readlink } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { promisify } from "node:util";
import { joinSession } from "@microsoft/copilot-sdk/extension";
import {
	chooseRegistration,
	broadKillRefusal,
	createNativeReporter,
	DaemonClient,
	extensionBuildIdentity,
	FileJournal,
	HOLD_ESCALATED_RETRY_MS,
	HOLD_ESCALATION_MS,
	INITIAL_RETRY_MS,
	MAX_RETRY_MS,
	NativeBridge,
	NativeError,
	NativePrecedence,
	normalizeExecutable,
	parseProcessStart,
	registrationRows,
	relatedSeatsPath,
	resolveNativeHost,
	resolveRegistration,
	TurnEndTracker,
} from "./store.mjs";

const execute = promisify(execFile);

async function inspectProcess(pid) {
	const options = { encoding: "utf8", env: { ...process.env, LC_ALL: "C" }, timeout: 3000 };
	const [identity, started] = await Promise.all([
		execute("ps", ["-p", String(pid), "-o", "pid=,ppid=,comm="], options),
		execute("ps", ["-p", String(pid), "-o", "lstart="], options),
	]);
	const row = /^\s*(\d+)\s+(\d+)\s+(.+?)\s*$/.exec(identity.stdout);
	if (!row) throw new NativeError("Cannot inspect Copilot ancestor process");
	const executable =
		process.platform === "linux"
			? normalizeExecutable(await readlink(`/proc/${pid}/exe`))
			: { command: row[3], replaced: false };
	return {
		pid: Number(row[1]),
		ppid: Number(row[2]),
		// Linux comm is a mutable task name (Copilot reports MainThread), not its executable.
		...executable,
		proc_start: parseProcessStart(started.stdout),
	};
}

function report(event) {
	// stdout belongs to the SDK parent-process JSON-RPC transport. Never log message bodies or keys.
	console.error(`[pij-native] ${JSON.stringify({ at: new Date().toISOString(), ...event })}`);
}

async function startExtension() {
	const controller = new AbortController();
	const signal = controller.signal;
	let bridge;
	let session;
	let unsubscribe;
	// Plan 226: the run's final reply, from the native event stream.
	const turnEnd = new TurnEndTracker();
	const nativeReport = createNativeReporter({
		log: (message, options) => session.log(message, options),
		capture: report,
	});
	const stop = (cause) => {
		if (signal.aborted) return;
		controller.abort();
		// A seat left working publishes idle (bounded, never rejects) before exit.
		const settled = bridge?.stop(cause);
		unsubscribe?.();
		// A disconnected parent may never answer detach; only this extension process is stopped.
		void Promise.all([
			settled,
			Promise.race([session?.disconnect().catch(() => undefined), sleep(1000)]),
		]).finally(() => process.exit(0));
	};
	for (const event of ["SIGTERM", "SIGINT", "SIGHUP", "disconnect"])
		process.once(event, () => stop(event));
	process.stdin.once("end", () => stop("stdin.end"));
	process.stdin.once("close", () => stop("stdin.close"));
	process.once("exit", (code) => bridge?.stop(`process.exit:${code}`));

	try {
		// Copilot CLI 1.0.113+ SDK (F208): tools live under `tools.definitions` and
		// callbacks under `hooks.handlers`. The SDK silently ignores the older flat
		// shape, which drops pij_send and both hooks without an error.
		session = await joinSession({
			tools: {
				definitions: [
					{
						name: "pij_send",
						description:
							'Send a message to a Pij peer from this native Copilot seat. A receipt proves queue/native acceptance, not completed model work. Call explicitly; replies are never automatically forwarded. For fire-and-forget sends that close your reply, end it with a pij block instead (no extra call); see the pij skill. Before setting `fyi: true`, ask: does the recipient have to do anything because of this message? Yes: normal send, even if you need no reply. No: fyi, which is only for information the recipient does not have to act on. Never fyi: "step done, your turn", hand-offs, "ready", work or a phase complete, review verdicts, blockers, questions, decisions. An FYI never wakes anyone: it rides along on the recipient\'s next turn, so an idle seat will not see it until something else wakes it. FYI examples: "merged #452, nothing needed from you"; "heads-up: main moved, rebase when you next touch it"; progress notes nobody is waiting on. A cold recipient (large context, idle over an hour, not working) refuses a waking message with E-RS-COLD-WAKE naming the price (a designated prime never refuses: the wake goes through, audited); if the recipient has nothing to do with it, resend with fyi; if they have to act, resend with force and a reason when the wake is worth that price (audited), or let their parent decide. When you answer a role request (its header reads `[pij role:<role> request <id> …]`), pass that <id> as in_reply_to: that is what marks the request answered and stops its time limit.',
						parameters: {
							type: "object",
							properties: {
								to: {
									type: "string",
									description:
										"Recipient Pij seat ID, or seat@machine for a paired machine (copy a `[pij from …]` sender verbatim), or `role:<id>[/<instance>]` to send to a role's holder in this seat's project",
								},
								message: { type: "string", description: "Message body" },
								fyi: {
									type: "boolean",
									description:
										'Does the recipient have to do anything because of this message? Yes: leave this off and send normally, even when you need no reply. No: true holds it until the recipient\'s next turn; it wakes no one. Never for "step done, your turn", hand-offs, "ready", verdicts, blockers, questions or decisions. Never with force',
								},
								force: {
									type: "boolean",
									description:
										"Wake a cold recipient anyway (otherwise refused with E-RS-COLD-WAKE and the price). Needs reason; never with fyi",
								},
								reason: {
									type: "string",
									pattern: "\\S",
									description:
										"Why this forced cold wake is worth its price; recorded in the daemon's audit. Required with force",
								},
								in_reply_to: {
									type: "string",
									pattern: "^\\S+$",
									description:
										"The id of the message this answers. When answering a role request, its request id (from `[pij role:<role> request <id> …]`): a reply from the request's holder marks it answered",
								},
							},
							required: ["to", "message"],
							additionalProperties: false,
						},
						handler: async (input, invocation) => {
							if (
								!session ||
								invocation.sessionId !== session.sessionId ||
								!bridge ||
								signal.aborted
							)
								return { ok: false, error: "Pij native identity is not ready for this session" };
							return bridge.send(input);
						},
					},
				],
			},
			hooks: {
				handlers: {
					// A one-directional safety interlock for shared shell processes:
					// broad-kill tools are denied, while guard errors fail open.
					onPreToolUse: async (input, invocation) => {
						try {
							if (
								!session ||
								invocation?.sessionId !== session.sessionId ||
								(input?.sessionId ?? session.sessionId) !== session.sessionId
							)
								return undefined;
							const result = broadKillRefusal(input?.toolName, input?.toolArgs);
							if (!result.blocked) return { permissionDecision: "allow" };
							return {
								permissionDecision: "deny",
								permissionDecisionReason: result.reason,
							};
						} catch (error) {
							report({
								kind: "broad-kill-guard-error",
								error: error instanceof Error ? error.name : typeof error,
							});
							return { permissionDecision: "allow" };
						}
					},
					// Plan 158: a typed prompt carries this seat's held FYIs as context.
					onUserPromptSubmitted: async (input, invocation) => {
						if (
							!session ||
							!bridge ||
							signal.aborted ||
							invocation?.sessionId !== session.sessionId ||
							(input?.sessionId ?? session.sessionId) !== session.sessionId
						)
							return undefined;
						return bridge.claimFyis();
					},
					// Plan 226: a reply ending in a pij block runs it at the natural end of
					// the run (never on abort); failure gives the seat one follow-up turn.
					onAgentStop: async (input, invocation) => {
						const text = turnEnd.take();
						if (
							!session ||
							!bridge ||
							signal.aborted ||
							invocation?.sessionId !== session.sessionId ||
							(input?.sessionId ?? session.sessionId) !== session.sessionId
						)
							return undefined;
						return bridge.turnEnd(text, input?.stopHookActive === true);
					},
				},
			},
		});
		signal.throwIfAborted();
		if (!session.sessionId || session.sessionId !== process.env.SESSION_ID)
			throw new NativeError("Joined native session does not match extension parent context");
		// Plan 168: this host's load time and its session's newest prompt rank it
		// against any other live session of the same Copilot process.
		const precedence = new NativePrecedence({ loadedAt: Math.floor(performance.timeOrigin) });
		const unsubscribePrecedence = session.on((event) => precedence.observeLive(event));
		const unsubscribeTurnEnd = session.on((event) => turnEnd.observe(event));
		const unsubscribeShutdown = session.on("session.shutdown", () => stop("session.shutdown"));
		unsubscribe = () => {
			unsubscribePrecedence();
			unsubscribeTurnEnd();
			unsubscribeShutdown();
		};

		const pane = process.env.TMUX_PANE || undefined;
		let paneProcess;
		if (pane) {
			if (!/^%\d+$/.test(pane)) throw new NativeError("Malformed native TMUX_PANE");
			const result = await execute("tmux", ["display-message", "-p", "-t", pane, "#{pane_pid}"], {
				encoding: "utf8",
				timeout: 3000,
			});
			paneProcess = Number(result.stdout.trim());
		}
		const host = await resolveNativeHost({
			parentPid: process.ppid,
			inspectProcess,
			pane,
			paneProcess,
		});
		const stateDir = process.env.PIJ_RS_STATE_DIR ?? join(homedir(), ".pij-rs");
		if (!stateDir.trim()) throw new NativeError("PIJ_RS_STATE_DIR cannot be empty");
		const client = new DaemonClient({
			addr: process.env.PIJ_RS_ADDR ?? "127.0.0.1:7461",
			stateDir,
		});
		let retry = INITIAL_RETRY_MS;
		// Identity evidence only: an unreadable build never blocks registration.
		const extension = await extensionBuildIdentity(import.meta.dirname).catch(() => undefined);
		let failureEpisode = false;
		let holdStarted;
		let standingBy = false;
		while (!signal.aborted) {
			try {
				// An unreadable history never blocks registration: the session registers
				// with `history_unknown` (ranked lowest), its first live prompt sets a real
				// value, and the bridge rescans on re-register.
				await precedence.scan(session.rpc?.eventLog, signal).catch((error) => {
					if (signal.aborted) throw error;
					nativeReport({
						kind: "precedence-unscanned",
						safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : null,
					});
				});
				// F222: only this registration's own rows, never the whole roster.
				const related = await client.request(
					relatedSeatsPath({
						requestedId: process.env.PIJ_SESSION_ID,
						sessionId: session.sessionId,
						pid: host.pid,
					}),
					undefined,
					signal,
				);
				const registration = await resolveRegistration(
					client,
					chooseRegistration({
						sessionId: session.sessionId,
						host,
						folder: process.cwd(),
						...registrationRows(related?.seats),
						env: process.env,
						extension,
					}),
					signal,
					precedence,
					standingBy ? "lease-retry" : "explicit",
				);
				signal.throwIfAborted();
				if (holdStarted !== undefined || standingBy) nativeReport({ kind: "connection-ready" });
				bridge = new NativeBridge({
					registration,
					native: session,
					client,
					journal: new FileJournal(stateDir, registration),
					report: nativeReport,
					precedence,
				});
				// One immutable native-session consumer. Held receiving leaves the explicit outgoing tool alive.
				await bridge.run();
				return;
			} catch (error) {
				if (signal.aborted) return;
				if (!error.retryable) throw error;
				if (error instanceof NativeError && error.holdKind === "native-holder") {
					// A newer same-process session holds this pane's seat: stand by
					// quietly until this session is used or that holder goes silent.
					standingBy = true;
					failureEpisode = false;
					nativeReport({ kind: "standby", retryMs: precedence.standbyRetryMs() });
					await precedence.standby((ms, wait) => sleep(ms, undefined, { signal: wait }), signal);
					retry = INITIAL_RETRY_MS;
					continue;
				}
				if (error instanceof NativeError && error.holdKind === "native-session") {
					const now = performance.now();
					holdStarted ??= now;
					const elapsedMs = now - holdStarted;
					if (elapsedMs >= HOLD_ESCALATION_MS) retry = HOLD_ESCALATED_RETRY_MS;
					failureEpisode = false;
					nativeReport({
						kind: "registration-wait",
						holdKind: error.holdKind,
						elapsedMs,
						retryMs: retry,
					});
				} else {
					if (holdStarted !== undefined) retry = INITIAL_RETRY_MS;
					holdStarted = undefined;
					if (!failureEpisode)
						nativeReport({ kind: "registration-wait", diagnostic: error.message, retryMs: retry });
					failureEpisode = true;
				}
				await sleep(retry, undefined, { signal });
				retry = Math.min(retry * 2, MAX_RETRY_MS);
			}
		}
	} catch (error) {
		if (signal.aborted) return;
		if (session)
			await nativeReport({
				kind: "extension-unavailable",
				safeDiagnostic: error instanceof NativeError ? error.safeDiagnostic : undefined,
				takeOver: error instanceof NativeError ? error.takeOver : undefined,
				closed: error instanceof NativeError ? error.closed : undefined,
			});
		else
			console.error(
				"[pij native] unavailable: native-join; check Copilot native extension support. Ordinary Copilot remains usable; no fallback transport is enabled.",
			);
	}
}

void startExtension().catch(() =>
	report({
		kind: "extension-unavailable",
		action: "Native extension initialization failed; no fallback transport is enabled.",
	}),
);
