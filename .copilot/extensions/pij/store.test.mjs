import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtemp, readFile, rm, stat } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { setImmediate as flush } from "node:timers/promises";
import {
	ACTIVITY_RETRY_MS,
	AUTH_ERROR_ROUTE,
	BROAD_KILL_MODE,
	broadKillRefusal,
	chooseRegistration,
	createNativeReporter,
	DaemonClient,
	FileJournal,
	NativeBridge,
	NativeCompletion,
	NativeError,
	NativePrecedence,
	parseProcessStart,
	registrationRows,
	resolveRegistration,
	STANDBY_REFUSAL_LIMIT,
	STANDBY_RETRY_MS,
	STANDBY_STOPPED_RETRY_MS,
} from "./store.mjs";

const registration = Object.freeze({
	id: "pij-test",
	harness: "copilot",
	harness_session: "native-137",
	folder: "/work",
	pid: 137,
	proc_start: 20260905120000,
	pane: "%137",
	relay: false,
	native_extension_delivery: true,
});
const descriptor = {
	id: registration.id,
	harness: "copilot",
	session: registration.harness_session,
	folder: registration.folder,
	pane: registration.pane,
	proc: { pid: registration.pid, proc_start: registration.proc_start },
	native_extension_delivery: true,
	typing_grace_ms: 60000,
};
const claim = {
	job_id: 137,
	message: {
		msg_id: "message-137",
		from: "pij-peer",
		to: registration.id,
		body: "Hello; /new stays data",
	},
	native_consumer: {
		native_session: registration.harness_session,
		pid: registration.pid,
		proc_start: registration.proc_start,
	},
};
const tuple = {
	seat: registration.id,
	native_session: registration.harness_session,
	pid: registration.pid,
	proc_start: registration.proc_start,
};
test("broad-kill precision refuse/allow matrix", () => {
	const refuse = [
		'pkill -f "fight/tests/test_smooth.gd" -u $USER',
		"killall node",
		"xargs pkill foo",
		'bash -c "pkill foo"',
		"(pkill foo)",
		"echo $(pkill foo)",
		"echo `pkill foo`",
		"sudo -u bob pkill foo",
		"env A=B pkill foo",
		"kill 0",
		'kill "0"',
		"kill -TERM 0",
		"kill -9 0",
		"kill -- 0",
		"kill -1 123",
		"kill -9 -1",
		"kill -- -1234",
		'kill -- "-1234"',
		"kill $(pgrep foo)",
		'kill "$(pgrep foo)"',
		"pgrep foo | xargs kill",
		"ps aux | grep old-worker | xargs kill",
		"ps aux | awk '{print $1}' | xargs kill",
		"kill $(ps aux | awk '{print $1}')",
		"for p in $(ps aux | awk '{print $1}'); do kill $p; done",
	];
	for (const command of refuse) {
		const result = broadKillRefusal("bash", { command }, "enforce");
		assert.equal(typeof result, "string", command);
		assert.match(result, /pgrep -u "\$USER" -fl 'pattern'/);
		assert.match(result, /PID you recorded when YOU started it/);
	}

	const allow = [
		"command -v pkill",
		"kill -l",
		"kill -l 9",
		"kill -s TERM 123",
		"kill --signal TERM 123",
		"kill -0 123",
		"kill -s 0 123",
		"kill -n 0 123",
		'kill -0 "$PID"',
		'kill -0 -- "-1234"',
		"kill -0 -- -$pgid",
		"kill -0 $(pgrep foo)",
		"kill $!",
		"kill $$",
		"kill 123",
		"kill -- 123 456",
		"kill -TERM 123",
		"kill -9 12345",
		'kill "$PID"',
		"kill $PID",
		"kill 12345 2>/dev/null",
		"kill 123 2> file",
		'kill "$PID" 2>/dev/null',
		"pgrep -u $USER -fl old-worker",
		"ps aux | grep old-worker",
		"ps aux | grep old-worker; kill 123",
		'echo "pkill -f old-worker"',
		"grep -n pkill README.md",
		"git commit -m 'mention pkill in test'",
		"cat <<'EOF'\npkill -f old-worker\nEOF",
		"echo $(echo plain)",
		"echo `echo plain`",
		"for p in $(cat /tmp/my-owned-pids); do kill $p; done",
	];
	for (const command of allow) {
		assert.equal(broadKillRefusal("bash", { command }, "enforce"), undefined, command);
	}
	assert.equal(broadKillRefusal("read_file", { command: "pkill foo" }, "enforce"), undefined);
	assert.equal(
		broadKillRefusal("bash", { command: "x".repeat(64 * 1024 + 1) }, "enforce"),
		undefined,
	);
	const budgetCommand = `echo ${"x".repeat(64 * 1024 - 5)}`;
	const started = performance.now();
	assert.equal(broadKillRefusal("bash", { command: budgetCommand }, "enforce"), undefined);
	assert.ok(performance.now() - started < 100);
});

test("over-budget commands log one category without command text", () => {
	const lines = [];
	const originalError = console.error;
	console.error = (...args) => lines.push(args.join(" "));
	try {
		assert.equal(
			broadKillRefusal("bash", { command: `SECRET ${"x".repeat(64 * 1024)}` }, "enforce"),
			undefined,
		);
		assert.equal(lines.length, 1);
		assert.match(lines[0], /"category":"budget"/);
		assert.doesNotMatch(lines[0], /SECRET/);
	} finally {
		console.error = originalError;
	}
});

test("broad-kill mode defaults to log and budget/malformed inputs fail open", () => {
	assert.equal(BROAD_KILL_MODE, "log");
	assert.equal(broadKillRefusal("bash", { command: "pkill foo" }, "off"), undefined);
	assert.equal(broadKillRefusal("bash", { command: "pkill foo" }, "log"), undefined);
	assert.equal(typeof broadKillRefusal("bash", { command: "pkill foo" }, "enforce"), "string");
	assert.equal(broadKillRefusal("bash", null, "enforce"), undefined);
	assert.equal(broadKillRefusal("bash", { command: 123 }, "enforce"), undefined);
	assert.equal(broadKillRefusal("bash", { command: ["pkill", "foo"] }, "enforce"), undefined);

	const slowInputs = [
		"ps aux | grep old | xargs kill; ".repeat(4000),
		"ps aux ".repeat(12000),
		`cat <<EOF\n${"x\n".repeat(4000)}EOF\n`.repeat(20),
		"echo $(".repeat(4000) + "x".repeat(8000),
	];
	for (const command of slowInputs) {
		const started = performance.now();
		broadKillRefusal("bash", { command }, "enforce");
		assert.ok(performance.now() - started < 100, command.length.toString());
	}
});
function observedTyping(overrides = {}, consumer = tuple) {
	return {
		state: "observed",
		native_consumer: {
			native_session: consumer.native_session,
			pid: consumer.pid,
			proc_start: consumer.proc_start,
		},
		typing_grace_ms: 60000,
		observed_at_ms: 100000,
		retry_after_ms: 0,
		source: "pane-observed-edit-recency",
		...overrides,
	};
}
function unavailableTyping(overrides = {}) {
	const { retry_after_ms, source, ...snapshot } = observedTyping();
	return {
		...snapshot,
		state: "unavailable",
		reason: "native-typing-sensor-unavailable",
		...overrides,
	};
}
const unavailableRefusal = {
	ok: false,
	v: 2,
	command: "pij inbox",
	error: "refused",
	meta: "daemon/native-inbox: native-extension-unavailable: Copilot requires current native registration",
};
function deferred() {
	let resolve;
	const promise = new Promise((r) => {
		resolve = r;
	});
	return { promise, resolve };
}
function fixture(overrides = {}) {
	const trace = [];
	const records = new Map();
	const history = [];
	const accepted = deferred();
	let observer;
	let claims = 0;
	const journal = {
		async load(message) {
			return records.get(message.msg_id);
		},
		async begin(message) {
			trace.push("intent");
			if (records.has(message.msg_id)) return false;
			records.set(message.msg_id, { state: "pending", message });
			return true;
		},
		async accept(message, nativeId, { possibleRepeat = false } = {}) {
			trace.push("persist");
			records.set(message.msg_id, {
				state: "accepted",
				message,
				nativeId,
				...(possibleRepeat ? { possibleRepeat } : {}),
			});
		},
		async rearm(message, nativeId, { possibleRepeat = false } = {}) {
			const record = records.get(message.msg_id);
			if (record?.state !== "accepted" || record.nativeId !== nativeId) return false;
			trace.push("retry-intent");
			records.set(message.msg_id, {
				state: "pending",
				message,
				...(possibleRepeat ? { possibleRepeat } : {}),
			});
			return true;
		},
		async rollbackRearm(message, nativeId, { possibleRepeat = false } = {}) {
			records.set(message.msg_id, {
				state: "accepted",
				message,
				nativeId,
				...(possibleRepeat ? { possibleRepeat } : {}),
			});
		},
	};
	// Copilot's run state. A test that delivers events from a run still in flight
	// sets `processing` and ends the run with `endRun()`; by default the session is
	// idle whenever it is asked, as after a run that has finished.
	const runState = {
		processing: false,
		items: [],
		steeringMessages: [],
		withdrawableTurnMessageId: undefined,
	};
	const native = {
		on(fn) {
			trace.push("subscribe");
			observer = fn;
			return () => trace.push("unsubscribe");
		},
		async send(input) {
			trace.push("send");
			assert.equal(input.mode, "immediate");
			history.push({
				type: "user.message",
				id: "user-native-message-137",
				data: { messageId: "native-message-137" },
			});
			return "native-message-137";
		},
		async getEvents() {
			return history;
		},
		rpc: {
			eventLog: {
				async tail() {
					const events = await native.getEvents();
					if (!Array.isArray(events)) return undefined;
					return { cursor: String(events.length) };
				},
				async read({ cursor = "0", max, direction }) {
					if (direction === "backward")
						return {
							events: history.slice(-max),
							cursor: "backward-tail",
							hasMore: history.length > max,
							cursorStatus: "ok",
						};
					const snapshot = await native.getEvents();
					const events = snapshot.slice(Number(cursor), Number(cursor) + max);
					const next = Number(cursor) + events.length;
					return {
						events,
						cursor: String(next),
						hasMore: next < snapshot.length,
						cursorStatus: "ok",
					};
				},
			},
			// Copilot's run state, read through the same RPCs the bridge asks.
			metadata: {
				async isProcessing() {
					return { processing: runState.processing };
				},
			},
			queue: {
				async pendingItems() {
					return {
						items: runState.items,
						steeringMessages: runState.steeringMessages,
						...(runState.withdrawableTurnMessageId === undefined
							? {}
							: { withdrawableTurnMessageId: runState.withdrawableTurnMessageId }),
					};
				},
			},
		},
	};
	const client = {
		async nativeSnapshot(consumer, signal) {
			assert.equal(signal.aborted, false);
			trace.push("identity");
			return observedTyping({}, consumer);
		},
		async claimInbox(consumer, signal) {
			const query = new URLSearchParams({ ...consumer, wait: "true" });
			return { claims: await this.request(`/v1/inbox?${query}`, undefined, signal), hold: null };
		},
		async request(path, body, signal) {
			if (path === "/v1/inbox/heartbeat")
				return { state: "live", lease_ms: 60000, renew_after_ms: 20000 };
			if (path === "/v1/register") {
				trace.push("register");
				return descriptor;
			}
			if (path.startsWith("/v1/inbox?")) {
				trace.push("claim");
				assert.deepEqual(Object.fromEntries(new URLSearchParams(path.split("?")[1])), {
					...Object.fromEntries(Object.entries(tuple).map(([k, v]) => [k, String(v)])),
					wait: "true",
				});
				if (claims++ === 0) return [claim];
				return new Promise((resolve) =>
					signal.addEventListener("abort", () => resolve([]), { once: true }),
				);
			}
			if (path === "/v1/inbox/ack") {
				trace.push("ack");
				assert.deepEqual(body, { ...tuple, job_id: claim.job_id });
				return claim.job_id;
			}
			if (path === "/v1/send") {
				trace.push("outgoing");
				return { msg_id: body.msg_id, outcome: { outcome: "queued" }, at: 137 };
			}
			throw new Error(`Unexpected path ${path}`);
		},
	};
	const reports = [];
	const bridge = new NativeBridge({
		registration,
		journal,
		native,
		client,
		report: (event) => {
			reports.push(event);
			if (event.kind === "inbox-acknowledged") accepted.resolve();
		},
		...overrides,
	});
	return {
		bridge,
		trace,
		records,
		history,
		accepted,
		journal,
		native,
		client,
		reports,
		event: (event) => observer(event),
		runState,
		/** The run ends: Copilot stops processing, then emits `event` (a trigger). */
		endRun: (event) => {
			runState.processing = false;
			if (event) observer(event);
		},
	};
}

function discardedQueueFixture() {
	const f = fixture({ delay: () => flush() });
	const state = { processing: true, items: [], sends: 0, queueReads: 0, processingReads: 0 };
	state.steeringMessages = [];
	f.native.rpc = {
		...f.native.rpc,
		queue: {
			pendingItems: async () => {
				state.queueReads++;
				return {
					items: state.items,
					steeringMessages: state.steeringMessages,
					inFlightSteeringCount: state.inFlightSteeringCount,
				};
			},
		},
		metadata: {
			isProcessing: async () => {
				state.processingReads++;
				return { processing: state.processing };
			},
		},
	};
	f.native.send = async () => {
		f.trace.push("send");
		const nativeId = `queued-native-${++state.sends}`;
		if (state.sends > 1)
			f.history.push(
				{ type: "user.message", id: "recovered-user", data: { messageId: nativeId } },
				{
					type: "assistant.message",
					id: "recovered-final",
					parentId: "recovered-user",
					data: { toolRequests: [] },
				},
				{ type: "assistant.turn_end", id: "recovered-end", parentId: "recovered-final", data: {} },
			);
		return nativeId;
	};
	return { ...f, state };
}

function resumedDiscardFixture(events = []) {
	const f = discardedQueueFixture();
	const prompts = [];
	f.state.processing = false;
	f.records.set(claim.message.msg_id, {
		state: "accepted",
		message: claim.message,
		nativeId: "old-native",
	});
	f.history.push({ type: "assistant.turn_end", id: "old-end", data: {} }, ...events);
	f.native.send = async ({ prompt }) => {
		f.trace.push("send");
		f.state.sends++;
		prompts.push(prompt);
		f.history.push({
			type: "user.message",
			id: "recovered-user",
			data: { messageId: "recovered-native" },
		});
		return "recovered-native";
	};
	return { ...f, prompts };
}

const steeringWarning = (originatingMessageId) => ({
	type: "session.warning",
	id: "old-warning",
	data: { warningType: "steering_not_delivered", originatingMessageId },
});

for (const [label, events] of [
	["no warning", []],
	["matching warning", [steeringWarning("old-native")]],
	["unmatched warning", [steeringWarning("someone-else")]],
	["unnamed warning", [steeringWarning(undefined)]],
]) {
	test(`resumed idle accepted message requeues without a new turn: ${label}`, async (t) => {
		const f = resumedDiscardFixture(events);
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 1);
		assert.match(f.prompts[0], /possible repeat: check whether you already acted on this/i);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
		assert.equal(f.reports.filter((event) => event.kind === "native-requeued").length, 1);
		const diagnostic = f.reports.find(
			(event) => event.kind === "discard-recovery-check" && event.rearmOutcome === "rearmed",
		);
		assert.equal(diagnostic.jobId, claim.job_id);
		assert.equal(diagnostic.boundaryObserved, false);
		assert.equal(diagnostic.replayComplete, true);
		assert.equal(diagnostic.processing, false);
		assert.equal(diagnostic.ownedQueued, false);
		assert.equal(diagnostic.historyUncertain, false);
		assert.equal(JSON.stringify(diagnostic).includes(claim.message.body), false);
	});
}

test("resumed warning while processing neither acknowledges nor resends", async (t) => {
	const f = resumedDiscardFixture([steeringWarning("old-native")]);
	f.state.processing = true;
	let delays = 0;
	f.bridge.delay = () =>
		new Promise((resolve) => {
			delays++;
			setTimeout(resolve, 10);
		});
	t.after(() => f.bridge.stop());
	f.bridge.run();
	await new Promise((resolve) => setTimeout(resolve, 50));
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.state.sends, 0);
	assert.ok(delays <= 6, "receiver must not spin on the warning");
	assert.equal(f.reports.filter((event) => event.kind === "discard-recovery-check").length, 1);
});

test("unrelated warning on first history page cannot resend consumption on a later page", async (t) => {
	const events = [
		steeringWarning("someone-else"),
		...Array.from({ length: 200 }, (_, i) => ({
			type: "assistant.message",
			id: `old-message-${i}`,
			data: {},
		})),
		{ type: "user.message", id: "consumed-user", data: { messageId: "old-native" } },
	];
	const f = resumedDiscardFixture(events);
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
	assert.equal(f.state.sends, 0);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
});

for (const [label, event, expectedSends] of [
	["unrelated event", { type: "session.model_change", id: "unrelated-event", data: {} }, 1],
	[
		"consumption",
		{ type: "user.message", id: "late-consumption", data: { messageId: "old-native" } },
		0,
	],
]) {
	test(`resumed idle receiver handles ${label} arriving during the final tail check`, async (t) => {
		const f = resumedDiscardFixture();
		const tail = f.native.rpc.eventLog.tail;
		let calls = 0;
		f.native.rpc.eventLog.tail = async () => {
			if (++calls === 2) f.history.push(event);
			return tail();
		};
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, expectedSends);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
		assert.equal(
			f.reports.some((report) => report.kind === "discard-uncertain"),
			false,
		);
	});
}

test("replay recognizes the exact injected pij text even when the native message ID differs", async (t) => {
	const f = resumedDiscardFixture([
		steeringWarning("someone-else"),
		{
			type: "user.message",
			id: "earlier-altered-text",
			data: {
				messageId: "another-native",
				content: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\nchanged`,
			},
		},
		...Array.from({ length: 200 }, (_, i) => ({
			type: "assistant.message",
			id: `old-text-message-${i}`,
			data: {},
		})),
		{
			type: "user.message",
			id: "consumed-by-text",
			data: {
				messageId: "different-native",
				content: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
			},
		},
	]);
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
	assert.equal(f.state.sends, 0);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
});

for (const [label, body] of [
	["altered", "not the injected text"],
	["truncated", claim.message.body.slice(0, -1)],
]) {
	test(`replay marks a ${label} prior delivery as a possible repeat`, async (t) => {
		const f = resumedDiscardFixture([
			{
				type: "user.message",
				id: "different-text",
				data: {
					messageId: "different-native",
					content: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${body}`,
				},
			},
		]);
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 1);
		assert.match(f.prompts[0], /possible repeat/i);
		assert.equal(f.records.get(claim.message.msg_id).possibleRepeat, true);
		assert.equal(f.reports.find((event) => event.kind === "native-requeued").possibleRepeat, true);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	});
}

test("altered matching text observed during rearm marks and records the retry", async (t) => {
	const f = resumedDiscardFixture();
	const rearm = f.journal.rearm;
	f.journal.rearm = async (...args) => {
		const result = await rearm(...args);
		f.event({
			type: "user.message",
			id: "late-altered",
			data: {
				messageId: "different-native",
				content: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\nchanged`,
			},
		});
		return result;
	};
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
	assert.equal(f.state.sends, 1);
	assert.match(f.prompts[0], /possible repeat/i);
	assert.equal(f.records.get(claim.message.msg_id).possibleRepeat, true);
});

for (const [label, event] of [
	["quoted later", { type: "user.message", prefix: "Quoted example: " }],
	["assistant message", { type: "assistant.message" }],
	["tool output", { type: "tool.execution_complete" }],
	["sub-agent prompt", { type: "user.message", agentId: "sub-agent" }],
]) {
	test(`replay ignores pij text in a ${label}`, async (t) => {
		const text = `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`;
		const f = resumedDiscardFixture([
			{
				type: event.type,
				id: "unrelated-text",
				agentId: event.agentId,
				data: { messageId: "different-native", content: `${event.prefix ?? ""}${text}` },
			},
		]);
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 1);
		assert.match(f.prompts[0], /possible repeat/i);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	});
}

test("ordinary pre-bind delivery does not use exact-text correlation", () => {
	const completion = new NativeCompletion(claim.message, "0");
	completion.observe({
		type: "user.message",
		id: "early-consumption",
		data: {
			messageId: "different-native",
			content: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
		},
	});
	assert.equal(JSON.stringify(completion.pending).includes(claim.message.body), false);
	completion.bind("accepted-native");
	assert.equal(completion.consumption, undefined);
});

test("ordinary live delivery does not use exact-text correlation", () => {
	const completion = new NativeCompletion(claim.message, "0");
	completion.bind("accepted-native");
	completion.observe({
		type: "user.message",
		id: "other-consumption",
		data: {
			messageId: "different-native",
			content: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
		},
	});
	assert.equal(completion.consumption, undefined);
});

for (const stale of [false, true]) {
	test(`resume detects durable consumption with ${stale ? "stale" : "current"} forward reads`, async (t) => {
		const f = resumedDiscardFixture([
			{ type: "user.message", id: "proof", data: { messageId: "old-native" } },
		]);
		const read = f.native.rpc.eventLog.read;
		f.native.rpc.eventLog.read = async (input) => {
			if (!stale || input.direction === "backward" || f.state.sends) return read(input);
			const events = input.cursor === undefined || input.cursor === "0" ? [f.history[0]] : [];
			return { events, cursor: "1", hasMore: false, cursorStatus: "ok" };
		};
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 0);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	});
}

test("resume checks a backward window even when the sampled tail is unchanged", async (t) => {
	const f = resumedDiscardFixture([
		{ type: "user.message", id: "proof", data: { messageId: "old-native" } },
	]);
	const read = f.native.rpc.eventLog.read;
	let backwards = 0;
	f.native.rpc.eventLog.read = async (input) => {
		if (input.direction === "backward") {
			backwards++;
			if (backwards === 1)
				return { events: [f.history[0]], cursor: "1", hasMore: false, cursorStatus: "ok" };
			return read(input);
		}
		return {
			events: input.cursor === undefined || input.cursor === "0" ? [f.history[0]] : [],
			cursor: "1",
			hasMore: false,
			cursorStatus: "ok",
		};
	};
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
	assert.ok(backwards >= 2);
	assert.equal(f.state.sends, 0);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
});

test("resume does not resend when a stale forward endpoint is outside the backward window", async (t) => {
	const f = resumedDiscardFixture(
		Array.from({ length: 130 }, (_, i) => ({
			type: "assistant.message",
			id: `outside-window-${i}`,
			data: {},
		})),
	);
	const read = f.native.rpc.eventLog.read;
	f.native.rpc.eventLog.read = async (input) => {
		if (input.direction === "backward") return read(input);
		return {
			events: input.cursor === undefined || input.cursor === "0" ? [f.history[0]] : [],
			cursor: "1",
			hasMore: false,
			cursorStatus: "ok",
		};
	};
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50; i++) await flush();
	assert.equal(f.state.sends, 0);
	assert.equal(f.trace.includes("ack"), false);
});

for (const match of ["native ID", "exact text"]) {
	test(`resume honors startup consumption by ${match} even if subsequent history lags`, async (t) => {
		const content = `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`;
		const f = resumedDiscardFixture([
			{
				type: "user.message",
				id: "startup-proof",
				data: {
					messageId: match === "native ID" ? "old-native" : "different-native",
					content,
				},
			},
		]);
		const read = f.native.rpc.eventLog.read;
		let backwards = 0;
		f.native.rpc.eventLog.read = async (input) => {
			if (input.direction === "backward" && ++backwards === 1) return read(input);
			return {
				events: input.direction === "backward" || !input.cursor ? [f.history[0]] : [],
				cursor: "1",
				hasMore: false,
				cursorStatus: "ok",
			};
		};
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 0);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	});
}

test("startup consumption does not attribute earlier replayed run ends after a live event", () => {
	const completion = new NativeCompletion(claim.message, "0", true);
	completion.bind("old-native");
	completion.observe({ type: "user.message", id: "proof", data: { messageId: "old-native" } });
	completion.startupReplayPending = true;
	completion.observe({ type: "assistant.message", id: "live", data: {} }, true);
	completion.observe({ type: "assistant.turn_end", id: "earlier-end", data: {} }, false);
	assert.equal(completion.trigger, undefined);
	completion.observe(
		{ type: "user.message", id: "proof", data: { messageId: "old-native" } },
		false,
	);
	completion.observe({ type: "assistant.turn_end", id: "later-end", data: {} }, false);
	assert.equal(completion.trigger?.eventId, "later-end");
});

test("resume marks a repeat if durable consumption arrives during journal rearm", async (t) => {
	const f = resumedDiscardFixture();
	const rearm = f.journal.rearm;
	f.journal.rearm = async (...args) => {
		const result = await rearm(...args);
		f.history.push({ type: "user.message", id: "rearm-proof", data: { messageId: "old-native" } });
		return result;
	};
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
	assert.equal(f.state.sends, 1);
	assert.match(f.prompts[0], /possible repeat/i);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
});

for (const movement of ["processing", "unrelated durable events"]) {
	test(`resume submits immediately after reservation despite ${movement}`, async (t) => {
		const f = resumedDiscardFixture();
		t.after(() => f.bridge.stop());
		const rearm = f.journal.rearm;
		let reserved = false;
		let eventCount = 0;
		f.journal.rearm = async (...args) => {
			const owned = await rearm(...args);
			reserved = owned;
			if (owned && movement === "processing") f.state.processing = true;
			return owned;
		};
		const pending = f.native.rpc.queue.pendingItems;
		f.native.rpc.queue.pendingItems = async () => {
			if (reserved && movement === "unrelated durable events")
				f.history.push({ id: `evt-${++eventCount}`, type: "session.model_change", data: {} });
			return pending();
		};
		f.bridge.run();
		for (let i = 0; i < 100 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(reserved, true);
		assert.equal(f.state.sends, 1);
		assert.match(f.prompts[0], /possible repeat: check whether you already acted on this/i);
		assert.equal(f.records.get(claim.message.msg_id).state, "accepted");
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	});
}

for (const failure of ["rejected", "missing native ID", "deadline"]) {
	test(`${failure} after recovery committed does not send again on resume`, async (t) => {
		const f = resumedDiscardFixture();
		let expire;
		f.bridge.setTimer = (fn) => {
			expire = fn;
		};
		f.bridge.clearTimer = () => {};
		f.native.send = async ({ prompt }) => {
			f.state.sends++;
			f.prompts.push(prompt);
			if (failure === "rejected") throw new Error("submission refused");
			if (failure === "deadline") {
				expire();
				return "late-native";
			}
			return undefined;
		};
		t.after(() => f.bridge.stop());
		f.bridge.run();
		const rejected = failure === "rejected";
		const outcome = rejected ? "native-requeue-failed" : "receive-held";
		for (let i = 0; i < 50 && !f.reports.some((event) => event.kind === outcome); i++)
			await flush();
		assert.equal(f.state.sends, 1);
		assert.equal(f.trace.includes("ack"), false);
		assert.match(f.prompts[0], /possible repeat/i);
		assert.ok(f.reports.some((event) => event.kind === outcome));
		const restored = f.records.get(claim.message.msg_id);
		assert.equal(restored.state, rejected ? "accepted" : "pending");
		if (rejected) assert.equal(restored.nativeId, "old-native");
		f.bridge.stop();

		const resumed = resumedDiscardFixture([
			{
				type: "user.message",
				id: "committed",
				data: { messageId: "new-native", content: f.prompts[0] },
			},
		]);
		resumed.records.set(claim.message.msg_id, restored);
		t.after(() => resumed.bridge.stop());
		resumed.bridge.run();
		for (let i = 0; i < 50 && !resumed.trace.includes("ack"); i++) await flush();
		assert.equal(resumed.state.sends, 0);
		assert.equal(resumed.trace.filter((entry) => entry === "ack").length, rejected ? 1 : 0);
		if (!rejected) assert.ok(resumed.reports.some((event) => event.kind === "receive-held"));
		else {
			const absent = resumedDiscardFixture();
			absent.records.set(claim.message.msg_id, restored);
			t.after(() => absent.bridge.stop());
			absent.bridge.run();
			for (let i = 0; i < 50 && !absent.trace.includes("ack"); i++) await flush();
			assert.deepEqual(absent.prompts, f.prompts);
			assert.equal(absent.trace.filter((entry) => entry === "ack").length, 1);
		}
	});
}

for (const movement of ["processing", "queue"]) {
	test(`resume rechecks ${movement} when history changes in the final check`, async (t) => {
		const f = resumedDiscardFixture();
		const tail = f.native.rpc.eventLog.tail;
		let calls = 0;
		let changed = false;
		f.native.rpc.eventLog.tail = async () => {
			if (++calls === 4) {
				changed = true;
				f.history.push({ type: "assistant.turn_start", id: "new-turn", data: {} });
				if (movement === "processing") f.state.processing = true;
				else f.state.items = [{ id: "old-native", displayText: "restored" }];
			}
			return tail();
		};
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !changed; i++) await flush();
		for (let i = 0; i < 10; i++) await flush();
		assert.equal(changed, true);
		assert.equal(f.state.sends, 0);
		assert.equal(f.trace.includes("ack"), false);
		f.state.processing = false;
		f.state.items = [];
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 1);
		assert.match(f.prompts[0], /possible repeat/i);
	});
}

for (const blocked of ["processing", "queued", "inflight"]) {
	test(`resumed recovery waits for ${blocked} without a fresh turn boundary`, async (t) => {
		const f = resumedDiscardFixture();
		if (blocked === "processing") f.state.processing = true;
		if (blocked === "queued")
			f.state.items = [{ id: "another-item", displayText: "another prompt" }];
		if (blocked === "inflight") f.state.inFlightSteeringCount = 1;
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 10; i++) await flush();
		assert.equal(f.state.sends, 0);
		assert.equal(f.trace.includes("ack"), false);
		f.state.processing = false;
		f.state.items = [];
		f.state.inFlightSteeringCount = 0;
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 1);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	});
}

for (const movement of ["processing", "queue"]) {
	test(`resume rechecks ${movement} after the last history endpoint check`, async (t) => {
		const f = resumedDiscardFixture();
		const verify = f.bridge.verifyReplayTail.bind(f.bridge);
		let checks = 0;
		let changed = false;
		f.bridge.verifyReplayTail = async (...args) => {
			const result = await verify(...args);
			if (++checks === 4) {
				changed = true;
				if (movement === "processing") f.state.processing = true;
				else f.state.items = [{ id: "restored", displayText: "pending prompt" }];
			}
			return result;
		};
		t.after(() => f.bridge.stop());
		f.bridge.run();
		for (let i = 0; i < 50 && !changed; i++) await flush();
		for (let i = 0; i < 10; i++) await flush();
		assert.equal(changed, true);
		assert.equal(f.state.sends, 0);
		assert.equal(f.trace.includes("ack"), false);
		f.state.processing = false;
		f.state.items = [];
		for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
		assert.equal(f.state.sends, 1);
		assert.match(f.prompts[0], /possible repeat/i);
	});
}

test("resume restarts the final check when a live event arrives without a history callback", async (t) => {
	const f = resumedDiscardFixture();
	const verify = f.bridge.verifyReplayTail.bind(f.bridge);
	let checks = 0;
	let changed = false;
	let retried = false;
	const release = deferred();
	f.bridge.verifyReplayTail = async (...args) => {
		const result = await verify(...args);
		if (++checks === 4) {
			changed = true;
			f.event({ type: "session.model_change", id: "late-live-event", data: {} });
		}
		if (checks === 5) {
			retried = true;
			await release.promise;
		}
		return result;
	};
	t.after(() => {
		release.resolve();
		f.bridge.stop();
	});
	f.bridge.run();
	for (let i = 0; i < 50 && !retried; i++) await flush();
	assert.equal(changed, true);
	assert.equal(retried, true);
	assert.equal(f.state.sends, 0);
	release.resolve();
	for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
	assert.equal(f.state.sends, 1);
	assert.match(f.prompts[0], /possible repeat/i);
});

test("second resume after a recovered message is accepted but not consumed retries once", async (t) => {
	const first = resumedDiscardFixture();
	first.native.send = async () => {
		first.state.sends++;
		return "recovered-native";
	};
	t.after(() => first.bridge.stop());
	first.bridge.run();
	for (
		let i = 0;
		i < 50 && first.records.get(claim.message.msg_id)?.nativeId !== "recovered-native";
		i++
	)
		await flush();
	const record = first.records.get(claim.message.msg_id);
	assert.equal(record?.nativeId, "recovered-native");
	assert.equal(first.trace.includes("ack"), false);
	first.bridge.stop();

	const second = resumedDiscardFixture();
	second.records.set(claim.message.msg_id, record);
	t.after(() => second.bridge.stop());
	second.bridge.run();
	for (let i = 0; i < 50 && !second.trace.includes("ack"); i++) await flush();
	assert.equal(second.state.sends, 1);
	assert.equal(second.trace.filter((entry) => entry === "ack").length, 1);
});

test("second resume recognizes the exact marked possible-repeat text", async (t) => {
	const f = resumedDiscardFixture([
		{
			type: "user.message",
			id: "marked-consumption",
			data: {
				messageId: "different-native",
				content: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n[possible repeat: check whether you already acted on this]\n${claim.message.body}`,
			},
		},
	]);
	f.records.set(claim.message.msg_id, {
		state: "accepted",
		message: claim.message,
		nativeId: "marked-native",
		possibleRepeat: true,
	});
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50 && !f.trace.includes("ack"); i++) await flush();
	assert.equal(f.state.sends, 0);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
});

test("second resume with a pending marked retry holds without sending or acknowledging", async (t) => {
	const f = resumedDiscardFixture();
	f.records.set(claim.message.msg_id, {
		state: "pending",
		message: claim.message,
		possibleRepeat: true,
	});
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 50 && !f.reports.some((event) => event.kind === "receive-held"); i++)
		await flush();
	assert.equal(f.state.sends, 0);
	assert.equal(f.trace.includes("ack"), false);
	assert.ok(f.reports.some((event) => event.kind === "receive-held"));
});

test("resumed receiver recovers several accepted messages one at a time", async (t) => {
	const f = resumedDiscardFixture();
	const second = {
		...claim,
		job_id: 138,
		message: { ...claim.message, msg_id: "message-138" },
	};
	f.records.set(second.message.msg_id, {
		state: "accepted",
		message: second.message,
		nativeId: "other-old-native",
	});
	const claims = [claim, second];
	const acknowledgements = [];
	const sends = [];
	const request = f.client.request.bind(f.client);
	f.client.request = async (path, body, signal) => {
		if (path !== "/v1/inbox/ack") return request(path, body, signal);
		acknowledgements.push(body.job_id);
		return body.job_id;
	};
	f.client.claimInbox = async (_tuple, signal) => {
		if (claims.length) return { claims: [claims.shift()], hold: null, steer: true };
		return new Promise((resolve) =>
			signal.addEventListener("abort", () => resolve({ claims: [], hold: null }), { once: true }),
		);
	};
	f.native.send = async ({ prompt }) => {
		sends.push(prompt);
		const nativeId = `recovered-${sends.length}`;
		f.history.push({
			type: "user.message",
			id: `user-${sends.length}`,
			data: { messageId: nativeId },
		});
		return nativeId;
	};
	t.after(() => f.bridge.stop());
	f.bridge.run();
	for (let i = 0; i < 100 && acknowledgements.length < 2; i++) await flush();
	assert.deepEqual(acknowledgements, [claim.job_id, second.job_id]);
	assert.equal(sends.length, 2);
	assert.match(sends[0], /msg_id="message-137"/);
	assert.match(sends[1], /msg_id="message-138"/);
});

test("native discard recovery: discarded enqueue resends once after the foreground idle boundary", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await flush();
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.includes("ack"), false);
	f.state.processing = false;
	f.history.push({
		type: "assistant.turn_end",
		id: "foreground-end",
		parentId: "foreground-answer",
		data: {},
	});
	await flush();
	await flush();
	assert.equal(f.state.sends, 2);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	assert.equal(f.records.get(claim.message.msg_id).nativeId, "queued-native-2");
	assert.equal(f.reports.filter((event) => event.kind === "native-requeued").length, 1);
	assert.ok(f.state.queueReads > 0);
	assert.ok(f.state.processingReads > 0);
	await flush();
	assert.equal(f.state.sends, 2);
	f.bridge.stop();
	await run;
});

test("native discard recovery: no resend while a potentially consuming turn is still processing", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await flush();
	f.history.push({
		type: "assistant.turn_end",
		id: "tool-turn-end",
		parentId: "tool-result",
		data: {},
	});
	await flush();
	await flush();
	assert.ok(f.state.processingReads > 0);
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.records.get(claim.message.msg_id).state, "accepted");
	assert.equal(
		f.reports.some((event) => event.kind === "native-requeued"),
		false,
	);
	f.bridge.stop();
	await run;
});

for (const identity of ["native ID", "exact display prefix"]) {
	test(`native discard recovery: queued item matched by ${identity} waits for later consumption`, async (t) => {
		const f = discardedQueueFixture();
		t.after(() => f.bridge.stop());
		f.state.processing = false;
		f.state.items = [
			{
				id: identity === "native ID" ? "queued-native-1" : "different-queue-item-id",
				kind: "message",
				displayText:
					identity === "native ID"
						? "opaque preview"
						: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
				agentMode: "interactive",
			},
		];
		const run = f.bridge.run();
		await flush();
		f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
		await flush();
		await flush();
		assert.ok(f.state.queueReads > 0);
		assert.equal(f.state.sends, 1);
		assert.equal(f.trace.includes("ack"), false);
		f.state.items = [];
		f.state.processing = true;
		f.history.push({
			type: "user.message",
			id: "later-user",
			data: { messageId: "queued-native-1" },
		});
		await f.accepted.promise;
		assert.equal(f.state.sends, 1);
		assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
		f.bridge.stop();
		await run;
	});
}

test("native discard recovery: fresh consumption proof wins over empty queue and ACKs once", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await flush();
	f.state.processing = false;
	f.history.push(
		{ type: "assistant.turn_end", id: "foreground-end", data: {} },
		{ type: "user.message", id: "consumed-user", data: { messageId: "queued-native-1" } },
		{ type: "assistant.message", id: "consumed-answer", parentId: "consumed-user", data: {} },
		{ type: "assistant.turn_end", id: "consumed-end", parentId: "consumed-answer", data: {} },
	);
	await f.accepted.promise;
	await flush();
	await flush();
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 2);
	f.bridge.stop();
	await run;
});

test("native discard recovery: replayed historical boundary cannot authorize resend", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	f.state.processing = false;
	f.history.push({ type: "assistant.turn_end", id: "before-enqueue-end", data: {} });
	const run = f.bridge.run();
	await flush();
	await flush();
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.includes("ack"), false);
	f.history.push({ type: "assistant.turn_end", id: "after-enqueue-end", data: {} });
	await flush();
	await flush();
	assert.equal(f.state.sends, 2);
	f.bridge.stop();
	await run;
});

test("native discard recovery: missing rpc holds visibly at a fresh boundary without ACK or resend", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	delete f.native.rpc.queue;
	delete f.native.rpc.metadata;
	const run = f.bridge.run();
	await flush();
	f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
	await flush();
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.includes("ack"), false);
	assert.ok(
		f.reports.some(
			(event) =>
				event.kind === "receive-held" && /recovery.*queue.*processing/i.test(event.diagnostic),
		),
	);
	f.bridge.stop();
	await run;
});

for (const veto of ["steering prefix", "inflight count"]) {
	test(`native discard recovery: ${veto} vetoes duplicate injection`, async (t) => {
		const f = discardedQueueFixture();
		t.after(() => f.bridge.stop());
		f.state.processing = false;
		if (veto === "steering prefix")
			f.state.steeringMessages = [
				`[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
			];
		else f.state.inFlightSteeringCount = 1;
		const run = f.bridge.run();
		await flush();
		f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
		await flush();
		await flush();
		assert.equal(f.state.sends, 1);
		assert.equal(f.trace.includes("ack"), false);
		assert.equal(f.trace.includes("retry-intent"), false);
		assert.equal(
			f.reports.some((event) => event.kind === "native-requeued"),
			false,
		);
		assert.ok(f.state.queueReads > 0);
		f.bridge.stop();
		await run;
	});
}

test("native discard recovery: successful retry notice uses native timeline without message content", async () => {
	const logs = [];
	const captured = [];
	const report = createNativeReporter({
		log: async (message, options) => logs.push({ message, options }),
		capture: (event) => captured.push(event),
	});
	await report({
		kind: "native-requeued",
		msgId: "opaque-message",
		nativeMessageId: "opaque-native",
	});
	assert.deepEqual(logs, [
		{ message: "📨 re-queued 1 pij messages after interrupt", options: { level: "info" } },
	]);
	assert.equal(captured.filter((event) => event.kind === "native-requeued").length, 1);
});

test("terminal registration failure replaces retry advice without exposing raw diagnostics", async () => {
	const logs = [];
	const report = createNativeReporter({
		log: async (message) => logs.push(message),
		capture: () => undefined,
	});
	await report({ kind: "registration-wait", diagnostic: "SECRET_SERVER_BODY" });
	assert.match(logs[0], /retrying when available/);
	await report({
		kind: "extension-unavailable",
		diagnostic: "SECRET_SERVER_BODY",
		safeDiagnostic: "Native host incarnation changed during observation",
	});
	assert.equal(logs.length, 2);
	assert.match(
		logs[1],
		/native registration failed: Native host incarnation changed during observation/,
	);
	assert.match(logs[1], /no retry is scheduled.*restart the Copilot CLI \(\/restart or relaunch\)/);
	assert.match(logs[1], /ordinary Copilot remains usable/);
	assert.doesNotMatch(logs[1], /retrying when available|SECRET_SERVER_BODY/);
});

test("terminal registration failure without safe identity detail never projects an arbitrary error", async () => {
	const logs = [];
	const report = createNativeReporter({
		log: async (message) => logs.push(message),
		capture: () => undefined,
	});
	await report({ kind: "extension-unavailable", diagnostic: "SECRET_KEY ENV_VALUE MESSAGE_BODY" });
	assert.match(logs[0], /native registration failed: native initialization failed/);
	assert.doesNotMatch(logs[0], /SECRET_KEY|ENV_VALUE|MESSAGE_BODY|retrying when available/);
});

test("terminal banner projects only structured host refusal and redacts the daemon key", async () => {
	const logs = [];
	const report = createNativeReporter({
		log: async (message) => logs.push(message),
		capture: () => undefined,
	});
	const client = new DaemonClient({
		addr: "127.0.0.1:1",
		stateDir: "/isolated",
		readKey: async () => "fixture-key",
		fetch: async () =>
			new Response(
				JSON.stringify({
					ok: false,
					v: 2,
					command: "pij register",
					error: "refused",
					meta: 'native Copilot registration refused: claimed pid is not an actual Copilot host executable; observed basename="fixture-key", replaced=true',
					data: { body: "SECRET_MESSAGE_BODY", env: "SECRET_ENV_VALUE" },
				}),
				{ status: 400 },
			),
	});
	await client.request("/v1/register", registration).then(
		() => assert.fail("host refusal must fail registration"),
		(error) =>
			report({
				kind: "extension-unavailable",
				diagnostic: error.message,
				safeDiagnostic: error.safeDiagnostic,
			}),
	);
	assert.match(logs[0], /observed basename="\[redacted\]", replaced=true/);
	assert.doesNotMatch(logs[0], /fixture-key|SECRET_MESSAGE_BODY|SECRET_ENV_VALUE/);
});

test("native discard recovery: a substring in another queued item does not claim ownership", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	f.state.processing = false;
	f.state.items = [
		{
			id: "foreign-id",
			kind: "message",
			displayText: `quoted [pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
		},
	];
	const run = f.bridge.run();
	await flush();
	f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
	await flush();
	await flush();
	assert.equal(f.state.sends, 2);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	f.bridge.stop();
	await run;
});

test("native discard recovery: fresh history catches consumption during queue inspection", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	f.state.processing = false;
	const pendingItems = f.native.rpc.queue.pendingItems;
	f.native.rpc.queue.pendingItems = async () => {
		f.history.push({
			type: "user.message",
			id: "racing-user",
			data: { messageId: "queued-native-1" },
		});
		return pendingItems();
	};
	const run = f.bridge.run();
	await flush();
	f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
	await f.accepted.promise;
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.includes("retry-intent"), false);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	f.bridge.stop();
	await run;
});

test("native discard recovery: stop during queue snapshot cannot rearm or send", async () => {
	const f = discardedQueueFixture();
	const inspecting = deferred();
	const pending = deferred();
	f.native.rpc.queue.pendingItems = () => {
		inspecting.resolve();
		return pending.promise;
	};
	const run = f.bridge.run();
	await flush();
	f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
	await inspecting.promise;
	f.bridge.stop();
	await run;
	pending.resolve({ items: [], steeringMessages: [] });
	await flush();
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.includes("retry-intent"), false);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.records.get(claim.message.msg_id).state, "accepted");
});

test("native discard recovery: consumption during journal rearm restores acceptance without resend", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	f.state.processing = false;
	const rearm = f.journal.rearm;
	f.journal.rearm = async (message, nativeId) => {
		const owned = await rearm(message, nativeId);
		nativeUser(f, nativeId, "racing-consumption");
		return owned;
	};
	const run = f.bridge.run();
	await flush();
	f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
	await f.accepted.promise;
	assert.equal(f.state.sends, 1);
	assert.equal(f.records.get(claim.message.msg_id).state, "accepted");
	assert.equal(f.records.get(claim.message.msg_id).nativeId, "queued-native-1");
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	f.bridge.stop();
	await run;
});

for (const count of [-1, 0.5, "1", null]) {
	test(`native discard recovery: malformed inflight count ${JSON.stringify(count)} holds`, async (t) => {
		const f = discardedQueueFixture();
		t.after(() => f.bridge.stop());
		f.state.processing = false;
		f.state.inFlightSteeringCount = count;
		const run = f.bridge.run();
		await flush();
		f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
		await flush();
		await flush();
		assert.equal(f.state.sends, 1);
		assert.equal(f.trace.includes("ack"), false);
		assert.ok(
			f.reports.some(
				(event) => event.kind === "receive-held" && /malformed queue/i.test(event.diagnostic),
			),
		);
		f.bridge.stop();
		await run;
	});
}

for (const unavailable of [
	"missing queue API",
	"missing processing API",
	"malformed queue",
	"malformed processing",
	"queue error",
	"processing error",
]) {
	test(`native discard recovery: ${unavailable} never authorizes resend`, async (t) => {
		const f = discardedQueueFixture();
		t.after(() => f.bridge.stop());
		f.state.processing = false;
		if (unavailable === "missing queue API") delete f.native.rpc.queue.pendingItems;
		if (unavailable === "missing processing API") delete f.native.rpc.metadata.isProcessing;
		if (unavailable === "malformed queue") f.native.rpc.queue.pendingItems = async () => ({});
		if (unavailable === "malformed processing")
			f.native.rpc.metadata.isProcessing = async () => ({ processing: null });
		if (unavailable === "queue error")
			f.native.rpc.queue.pendingItems = async () => {
				throw new Error("queue unavailable");
			};
		if (unavailable === "processing error")
			f.native.rpc.metadata.isProcessing = async () => {
				throw new Error("processing unavailable");
			};
		const run = f.bridge.run();
		await flush();
		f.history.push({ type: "assistant.turn_end", id: "foreground-end", data: {} });
		await flush();
		await flush();
		assert.equal(f.state.sends, 1);
		assert.equal(f.trace.includes("ack"), false);
		assert.equal(f.records.get(claim.message.msg_id).state, "accepted");
		assert.ok(
			f.reports.some(
				(event) =>
					event.kind === "receive-held" &&
					/discard|recovery|queue|processing/i.test(event.diagnostic),
			),
		);
		f.bridge.stop();
		await run;
	});
}

test("native discard recovery: possible-repeat marker persists through journal rearm and acceptance", async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-repeat-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const journal = new FileJournal(home, registration);
	await journal.begin(claim.message);
	await journal.accept(claim.message, "discarded-native");
	assert.equal(
		await journal.rearm(claim.message, "discarded-native", { possibleRepeat: true }),
		true,
	);
	assert.equal(
		(await new FileJournal(home, registration).load(claim.message)).possibleRepeat,
		true,
	);
	await journal.accept(claim.message, "recovered-native", { possibleRepeat: true });
	assert.equal(
		(await new FileJournal(home, registration).load(claim.message)).possibleRepeat,
		true,
	);
});

test("native discard recovery: failed submission releases retry intent for a later attempt", async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-retry-failure-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const journal = new FileJournal(home, registration);
	await journal.begin(claim.message);
	await journal.accept(claim.message, "discarded-native");
	assert.equal(
		await journal.rearm(claim.message, "discarded-native", { possibleRepeat: true }),
		true,
	);
	await journal.rollbackRearm(claim.message, "discarded-native");
	assert.equal((await journal.load(claim.message)).state, "accepted");
	assert.equal(
		await journal.rearm(claim.message, "discarded-native", { possibleRepeat: true }),
		true,
	);
});

test("native discard recovery: concurrent journal rearm preserves one exclusive retry intent", async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-rearm-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const first = new FileJournal(home, registration);
	const second = new FileJournal(home, registration);
	await first.begin(claim.message);
	await first.accept(claim.message, "discarded-native");
	const winners = await Promise.all([
		first.rearm(claim.message, "discarded-native"),
		second.rearm(claim.message, "discarded-native"),
	]);
	assert.deepEqual(winners.sort(), [false, true]);
	assert.equal((await first.load(claim.message)).state, "pending");
	assert.equal(await second.begin(claim.message), false);
	await first.accept(claim.message, "recovered-native");
	assert.equal(await second.rearm(claim.message, "discarded-native"), false);
	assert.equal((await second.load(claim.message)).nativeId, "recovered-native");
});

test("native consumption: accepted send stays unacknowledged until matching user message", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	const history = [];
	f.native.getEvents = async () => history;
	const run = f.bridge.run();
	await flush();
	assert.equal(f.records.get(claim.message.msg_id).state, "accepted");
	assert.equal(f.trace.includes("ack"), false);
	history.push({
		type: "user.message",
		id: "consumed-user",
		data: { messageId: "native-message-137" },
	});
	await f.accepted.promise;
	assert.equal(f.trace.filter((entry) => entry === "send").length, 1);
	f.bridge.stop();
	await run;
});

test("native consumption: missed callbacks recover consumption and final turn from history", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	const history = [
		{
			type: "user.message",
			id: "history-user",
			data: { messageId: "native-message-137", interactionId: "history-interaction" },
		},
		{
			type: "assistant.message",
			id: "history-answer",
			parentId: "history-user",
			data: { interactionId: "history-interaction", toolRequests: [] },
		},
		{ type: "assistant.turn_end", id: "history-end", parentId: "history-answer", data: {} },
	];
	f.native.getEvents = async () => (f.trace.includes("send") ? history : []);
	const run = f.bridge.run();
	await flush();
	assert.equal(f.trace.includes("ack"), true);
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 2);
	assert.equal(
		f.reports.filter(
			(event) => event.kind === "native-completed" && event.type === "assistant.turn_end",
		).length,
		1,
	);
	f.bridge.stop();
	await run;
});

test("native consumption: unrelated history and idle cannot acknowledge acceptance", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	f.native.getEvents = async () => [
		{ type: "user.message", id: "other-user", data: { messageId: "other-native" } },
		{ type: "session.idle", id: "other-idle", parentId: "other-user", data: {} },
	];
	const run = f.bridge.run();
	await flush();
	f.event({
		type: "session.idle",
		id: "unrelated-idle",
		data: { messageId: "native-message-137" },
	});
	await flush();
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 1);
	f.bridge.stop();
	await run;
});

test("native consumption: accepted duplicate recovers history without native resend", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	f.records.set(claim.message.msg_id, {
		state: "accepted",
		message: claim.message,
		nativeId: "recovered-native",
	});
	let reads = 0;
	f.native.getEvents = async () => {
		reads++;
		return [
			{ type: "user.message", id: "recovered-user", data: { messageId: "recovered-native" } },
			{
				type: "assistant.message",
				id: "recovered-answer",
				parentId: "recovered-user",
				data: { toolRequests: [] },
			},
			{ type: "assistant.turn_end", id: "recovered-end", parentId: "recovered-answer", data: {} },
		];
	};
	const run = f.bridge.run();
	await flush();
	assert.ok(reads > 0);
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.includes("ack"), true);
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 2);
	f.bridge.stop();
	await run;
});

test("native consumption: accepted duplicate without matching history stays unacknowledged while processing", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	f.runState.processing = true;
	f.records.set(claim.message.msg_id, {
		state: "accepted",
		message: claim.message,
		nativeId: "missing-native",
	});
	const run = f.bridge.run();
	await flush();
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 1);
	f.bridge.stop();
	await run;
});

test("native consumption: history polling backs off and stops after correlated final completion", async (t) => {
	const waits = [];
	const f = fixture({
		delay: async (ms) => {
			waits.push(ms);
			if (waits.length === 8)
				f.history.push(
					{ type: "user.message", id: "history-user", data: { messageId: "native-message-137" } },
					{ type: "assistant.message", id: "history-answer", parentId: "history-user", data: {} },
					{ type: "assistant.turn_end", id: "history-end", parentId: "history-answer", data: {} },
				);
			await flush();
		},
	});
	t.after(() => f.bridge.stop());
	let reads = 0;
	f.native.getEvents = async () => {
		reads++;
		return waits.length < 8 ? [] : f.history;
	};
	const run = f.bridge.run();
	await f.accepted.promise;
	await flush();
	assert.ok(waits[1] > waits[0], "empty history backs off instead of hot-looping");
	assert.equal(waits.at(-1), waits.at(-2), "backoff reaches a bounded ceiling");
	const completedReads = reads;
	await flush();
	assert.equal(reads, completedReads, "correlated completion stops history polling");
	f.bridge.stop();
	await run;
});

test("native consumption: replayed tool turns and unrelated final turns cannot complete owned work", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	const history = [
		{
			type: "user.message",
			id: "owned-user",
			data: { messageId: "native-message-137", interactionId: "owned" },
		},
		{
			type: "assistant.message",
			id: "owned-tool",
			parentId: "owned-user",
			data: { interactionId: "owned", toolRequests: [{ toolCallId: "tool" }] },
		},
		{ type: "assistant.turn_end", id: "tool-end", parentId: "owned-tool", data: {} },
		{
			type: "assistant.message",
			id: "foreign-final",
			parentId: "foreign-root",
			data: { interactionId: "foreign", toolRequests: [] },
		},
		{ type: "assistant.turn_end", id: "foreign-end", parentId: "foreign-final", data: {} },
		{
			type: "assistant.message",
			id: "child-final",
			parentId: "tool-end",
			agentId: "child",
			data: { toolRequests: [] },
		},
		{
			type: "assistant.turn_end",
			id: "child-end",
			parentId: "child-final",
			agentId: "child",
			data: {},
		},
		{ type: "abort", id: "global-abort", parentId: "foreign-root", data: { reason: "user" } },
	];
	f.native.getEvents = async () => (f.trace.includes("send") ? history : []);
	// The owned run is still in flight while the others' turns are replayed.
	f.runState.processing = true;
	const run = f.bridge.run();
	await f.accepted.promise;
	await flush();
	await flush();
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 1);
	assert.equal(
		f.reports.some((event) => event.kind === "native-completed"),
		false,
	);
	f.runState.processing = false;
	history.push(
		{
			type: "assistant.message",
			id: "owned-final",
			parentId: "omitted-permission",
			data: { interactionId: "owned", toolRequests: [] },
		},
		{ type: "assistant.turn_end", id: "owned-end", parentId: "owned-final", data: {} },
	);
	await flush();
	await flush();
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 2);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	assert.equal(
		f.reports.filter((event) => event.kind === "native-completed" && event.eventId === "owned-end")
			.length,
		1,
	);
	f.bridge.stop();
	await run;
});

test("native consumption: stop during history read ignores late proof without ACK or resend", async () => {
	const f = fixture();
	const reading = deferred();
	const history = deferred();
	let reads = 0;
	f.native.getEvents = () => {
		if (reads++ === 0) return Promise.resolve([]);
		reading.resolve();
		return history.promise;
	};
	const run = f.bridge.run();
	await reading.promise;
	f.bridge.stop();
	await run;
	history.resolve([
		{ type: "user.message", id: "late-user", data: { messageId: "native-message-137" } },
	]);
	await flush();
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.trace.filter((entry) => entry === "send").length, 1);
	assert.equal(f.records.get(claim.message.msg_id).state, "accepted");
	assert.equal(f.trace.filter((entry) => entry === "unsubscribe").length, 1);
});

test("native consumption: callbacks can prove consumption during an outstanding history read", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const reading = deferred();
	let reads = 0;
	f.native.getEvents = () => {
		if (reads++ === 0) return Promise.resolve([]);
		reading.resolve();
		return new Promise(() => {});
	};
	const run = f.bridge.run();
	await reading.promise;
	nativeUser(f, "native-message-137");
	await f.accepted.promise;
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	f.bridge.stop();
	await run;
});

for (const unsupported of ["missing", "rejected", "malformed"]) {
	test(`native consumption: ${unsupported} history API holds without ACK`, async () => {
		const f = fixture();
		if (unsupported === "missing") delete f.native.getEvents;
		else
			f.native.getEvents = async () => {
				if (unsupported === "rejected") throw new Error("SDK disconnected");
				return undefined;
			};
		await f.bridge.run();
		assert.equal(f.trace.includes("ack"), false);
		assert.equal(f.trace.filter((entry) => entry === "send").length, 0);
		assert.ok(f.reports.some((event) => event.kind === "receive-held"));
		f.bridge.stop();
	});
}

test("acceptance is persisted before tuple-bound acknowledgement, not model completion", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.deepEqual(f.trace.slice(0, 8), [
		"subscribe",
		"register",
		"claim",
		"identity",
		"intent",
		"send",
		"persist",
		"ack",
	]);
	assert.equal(f.records.get(claim.message.msg_id).nativeId, "native-message-137");
	assert.ok(
		f.reports.some(
			(e) => e.kind === "inbox-acknowledged" && e.grade === "native-consumed-not-model-complete",
		),
	);
});

// Plan 164 S7: a sender forwarded from a paired machine is never shown as a local seat.
for (const [machine, sender] of [
	["laptop", "pij-peer@laptop"],
	[undefined, "pij-peer"],
]) {
	test(`native prompt names the sender as ${sender} and journals its machine`, async () => {
		const f = fixture();
		const forwarded = {
			...claim,
			message: { ...claim.message, ...(machine === undefined ? {} : { from_machine: machine }) },
		};
		const request = f.client.request.bind(f.client);
		f.client.request = async (path, body, signal) => {
			const result = await request(path, body, signal);
			return path.startsWith("/v1/inbox?")
				? result.map((c) => (c === claim ? forwarded : c))
				: result;
		};
		const prompts = [];
		const send = f.native.send;
		f.native.send = async (input) => {
			prompts.push(input.prompt);
			return send(input);
		};
		const run = f.bridge.run();
		await f.accepted.promise;
		f.bridge.stop();
		await run;
		assert.deepEqual(prompts, [
			`[pij from ${JSON.stringify(sender)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
		]);
		assert.equal(f.records.get(claim.message.msg_id).message.from_machine, machine);
	});
}

// Plan 164 F02: identity is (origin machine, msg_id); a forwarded `X` is not the local `X`.
test("real journal keeps a local and a forwarded message with the same msg_id apart", async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-origin-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const journal = new FileJournal(home, registration);
	const drained = deferred();
	const reports = [];
	const f = fixture({
		journal,
		delay: () => flush(),
		report: (event) => {
			reports.push(event);
			if (event.kind === "receive-held") drained.resolve();
		},
	});
	t.after(() => f.bridge.stop());
	const local = { ...claim, job_id: 1 };
	const forwarded = {
		...claim,
		job_id: 2,
		message: { ...claim.message, from_machine: "laptop", body: "from the laptop" },
	};
	const repeat = { ...forwarded, job_id: 3 };
	const queue = [local, forwarded, repeat];
	f.client.claimInbox = async (_consumer, signal) => {
		const next = queue.shift();
		if (next) return { claims: [next], hold: null };
		drained.resolve();
		return new Promise((resolve) =>
			signal.addEventListener("abort", () => resolve({ claims: [], hold: null }), { once: true }),
		);
	};
	const acks = [];
	const request = f.client.request;
	f.client.request = async (path, body, signal) => {
		if (path !== "/v1/inbox/ack") return request(path, body, signal);
		acks.push(body.job_id);
		return body.job_id;
	};
	const prompts = [];
	f.native.send = async (input) => {
		const n = prompts.push(input.prompt);
		f.history.push(
			{ type: "user.message", id: `user-${n}`, data: { messageId: `native-${n}` } },
			{ type: "assistant.message", id: `answer-${n}`, parentId: `user-${n}`, data: {} },
			{ type: "assistant.turn_end", id: `end-${n}`, parentId: `answer-${n}`, data: {} },
		);
		return `native-${n}`;
	};
	const run = f.bridge.run();
	await drained.promise;
	f.bridge.stop();
	await run;
	assert.deepEqual(
		reports.filter((event) => event.kind === "receive-held").map((event) => event.diagnostic),
		[],
	);
	assert.deepEqual(prompts, [
		`[pij from "pij-peer"; msg_id="message-137"]\n${claim.message.body}`,
		`[pij from "pij-peer@laptop"; msg_id="message-137"]\nfrom the laptop`,
	]);
	assert.deepEqual(acks, [1, 2, 3], "the exact forwarded repeat is the same message");
	assert.equal((await journal.load(local.message)).nativeId, "native-1");
	assert.equal((await journal.load(forwarded.message)).nativeId, "native-2");
	// A local record stays where it was before origin keys existed.
	const legacyName = `${createHash("sha256").update(claim.message.msg_id).digest("hex")}.json`;
	assert.equal(journal.path(local.message), join(journal.directory, legacyName));
	assert.ok(journal.path(forwarded.message).startsWith(join(journal.directory, "peers")));
});

test("busy native turn consumes immediate steering and journals its returned message ID", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	f.history.push(
		{ type: "user.message", id: "human-user", data: { messageId: "human-prompt" } },
		{ type: "assistant.turn_start", id: "human-turn", parentId: "human-user", data: {} },
	);
	f.native.send = async ({ mode }) => {
		const nativeId = "busy-steering-message";
		// Model the native busy-turn contract: enqueue accepts without consuming yet.
		if (mode === "immediate") {
			f.history.push({
				type: "user.message",
				id: "steering-user",
				parentId: "human-turn",
				data: { messageId: nativeId, delivery: "steering" },
			});
		}
		return nativeId;
	};
	// The human's run is in flight; the steering message joins it.
	f.runState.processing = true;
	const run = f.bridge.run();
	await flush();
	assert.equal(f.history.at(-1).data.delivery, "steering");
	assert.equal(f.records.get(claim.message.msg_id).nativeId, "busy-steering-message");
	assert.ok(
		f.reports.some(
			(event) =>
				event.kind === "inbox-acknowledged" &&
				event.nativeMessageId === "busy-steering-message" &&
				event.grade === "native-consumed-not-model-complete",
		),
	);
	assert.equal(
		f.reports.some((event) => event.kind === "native-completed"),
		false,
	);
	assert.equal(f.trace.filter((step) => step === "claim").length, 1);
	nativeTerminal(f, "human-turn");
	await flush();
	assert.equal(f.trace.filter((step) => step === "claim").length, 1);
	f.endRun();
	nativeTerminal(f, "steering-user");
	await flush();
	assert.equal(f.trace.filter((step) => step === "claim").length, 2);
	f.bridge.stop();
	await run;
});

test("accepted duplicate after restart only acknowledges, never reinjects", async () => {
	const f = fixture();
	f.client.nativeSnapshot = async () =>
		assert.fail("Accepted duplicates do not authorize a new injection");
	f.records.set(claim.message.msg_id, {
		state: "accepted",
		message: claim.message,
		nativeId: "already-native",
	});
	f.history.push({
		type: "user.message",
		id: "already-user",
		data: { messageId: "already-native" },
	});
	const run = f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.includes("ack"), true);
});

for (const [name, change] of [
	[
		"ambiguous prior send",
		(f) => f.records.set(claim.message.msg_id, { state: "pending", message: claim.message }),
	],
	[
		"recipient mismatch",
		(f) => {
			const request = f.client.request;
			f.client.request = (p, b, s) =>
				p.startsWith("/v1/inbox?")
					? [{ ...claim, message: { ...claim.message, to: "someone-else" } }]
					: request(p, b, s);
		},
	],
	[
		"unsupported command",
		(f) => {
			const request = f.client.request;
			f.client.request = (p, b, s) =>
				p.startsWith("/v1/inbox?")
					? [{ ...claim, message: { ...claim.message, command: "new" } }]
					: request(p, b, s);
		},
	],
	[
		"multiple claims",
		(f) => {
			const request = f.client.request;
			f.client.request = (p, b, s) =>
				p.startsWith("/v1/inbox?") ? [claim, claim] : request(p, b, s);
		},
	],
	[
		"storage failure",
		(f) => {
			f.journal.begin = async () => {
				throw new Error("disk full");
			};
		},
	],
	[
		"duplicate id with changed body",
		(f) =>
			f.records.set(claim.message.msg_id, {
				state: "accepted",
				message: { ...claim.message, body: "other" },
				nativeId: "other-native",
			}),
	],
]) {
	test(`${name} holds without native send or ack; outgoing remains available`, async () => {
		const f = fixture();
		change(f);
		await f.bridge.run();
		assert.equal(f.trace.includes("send"), false);
		assert.equal(f.trace.includes("ack"), false);
		assert.ok(f.reports.some((e) => e.kind === "receive-held"));
		const result = await f.bridge.send({ to: "pij-peer", message: "diagnostic" });
		assert.equal(result.ok, true);
		f.bridge.stop();
	});
}

test("send rejection is ambiguous and never acknowledged or retried", async () => {
	const f = fixture();
	f.native.send = async () => {
		f.trace.push("send");
		throw new Error("connection lost after enqueue");
	};
	await f.bridge.run();
	assert.equal(f.trace.filter((x) => x === "send").length, 1);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.records.get(claim.message.msg_id).state, "pending");
	f.bridge.stop();
});

test("native acceptance followed by failed persistence stays unacknowledged", async () => {
	const f = fixture();
	f.journal.accept = async () => {
		throw new Error("disk full");
	};
	await f.bridge.run();
	assert.equal(f.trace.includes("send"), true);
	assert.equal(f.trace.includes("ack"), false);
	f.bridge.stop();
});

test("late native completion after stop cannot acknowledge another generation", async () => {
	const f = fixture();
	const sending = deferred();
	const completion = deferred();
	f.native.send = () => {
		sending.resolve();
		return completion.promise;
	};
	const run = f.bridge.run();
	await sending.promise;
	f.bridge.stop();
	await run;
	completion.resolve("late-native");
	await Promise.resolve();
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.records.get(claim.message.msg_id).state, "pending");
	assert.equal((await f.bridge.send({ to: "pij-peer", message: "late" })).ok, false);
});

test("two run calls share a single consumer; buffered events never forward replies", async () => {
	const f = fixture();
	const first = f.bridge.run();
	assert.equal(first, f.bridge.run());
	await f.accepted.promise;
	for (const type of ["user.message", "assistant.message", "session.idle", "session.error"])
		f.event({ type, data: { messageId: "buffered", content: "reply" } });
	assert.equal(f.trace.includes("outgoing"), false);
	f.bridge.stop();
	await first;
});

test("outgoing tool ignores spoofed from, mints unique ids and returns queue grade", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	const sent = [];
	const request = f.client.request;
	f.client.request = (path, body, signal) => {
		if (path === "/v1/send") sent.push(body);
		return request(path, body, signal);
	};
	for (let i = 0; i < 2; i++)
		assert.equal(
			(await f.bridge.send({ to: "pij-peer", message: "reply", from: "forged" })).ok,
			true,
		);
	assert.equal(sent[0].from, registration.id);
	assert.equal(sent[0].body, "reply");
	assert.notEqual(sent[0].msg_id, sent[1].msg_id);
	f.bridge.stop();
	await run;
});

// Plan 164 F01b: `seat@alias` reaches the paired machine; the grammar is the shared Rust golden.
test("outgoing tool parses every golden address into the daemon destination", async (t) => {
	const cases = JSON.parse(
		await readFile(
			new URL("../../../crates/testkit/fixtures/golden/address/cases.json", import.meta.url),
			"utf8",
		),
	);
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	const sent = [];
	const request = f.client.request;
	f.client.request = (path, body, signal) => {
		if (path === "/v1/send") sent.push(body);
		return request(path, body, signal);
	};
	for (const c of cases) {
		sent.length = 0;
		const result = await f.bridge.send({ to: c.input, message: "reply" });
		if (c.error) {
			assert.equal(result.ok, false, c.input);
			assert.deepEqual(sent, [], c.input);
		} else {
			assert.equal(result.ok, true, c.input);
			assert.deepEqual(
				sent.map((body) => body.to),
				[c.machine === null ? { seat: c.seat } : { seat: c.seat, machine: c.machine }],
				c.input,
			);
		}
	}
	f.bridge.stop();
	await run;
});

test("activity: foreground turns publish working then idle in order; failures never break the turn", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	const published = [];
	const gates = [];
	const request = f.client.request;
	f.client.request = (path, body, signal) => {
		if (path !== "/v1/activity") return request(path, body, signal);
		assert.deepEqual(Object.keys(body).sort(), ["native_session", "seat", "state"]);
		assert.equal(body.seat, registration.id);
		assert.equal(body.native_session, registration.harness_session);
		published.push(body.state);
		const gate = deferred();
		gates.push(gate);
		return gate.promise.then((outcome) => {
			if (outcome instanceof Error) throw outcome;
			return { seat: body.seat, state: body.state, changed: true };
		});
	};
	const httpError = (status) => Object.assign(new Error(`Pij HTTP ${status}`), { status });

	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	f.event({ type: "assistant.turn_end", id: "sub-end", agentId: "sub-agent-9", data: {} });
	f.event({ type: "session.idle", id: "idle-1", data: {} });
	await flush();
	assert.deepEqual(published, ["working"], "idle waits for the in-flight working publication");
	gates[0].resolve("ok");
	await flush();
	assert.deepEqual(published, ["working", "idle"]);
	f.event({ type: "session.idle", id: "idle-2", data: {} });
	await flush();
	assert.deepEqual(published, ["working", "idle"], "an unchanged state is not republished");

	gates[1].resolve(httpError(500));
	await flush();
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "activity-unpublished").map((e) => e.state),
		["idle"],
	);
	assert.equal((await f.bridge.send({ to: "pij-peer", message: "still usable" })).ok, true);

	// An older daemon without the route stops publication for this runtime.
	f.event({ type: "assistant.turn_start", id: "turn-2", data: {} });
	await flush();
	gates[2].resolve(httpError(404));
	await flush();
	f.event({ type: "session.idle", id: "turn-2-idle", data: {} });
	f.event({ type: "assistant.turn_start", id: "turn-3", data: {} });
	await flush();
	assert.deepEqual(published, ["working", "idle", "working"]);
	f.bridge.stop();
	await run;
});

test("F212: a lost login is reported once its run ends, after the idle, with its process and no text", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	const calls = [];
	const request = f.client.request;
	f.client.request = async (path, body, signal) => {
		if (path === "/v1/activity") {
			calls.push(["activity", body.state]);
			return { seat: body.seat, state: body.state, changed: true };
		}
		if (path !== AUTH_ERROR_ROUTE) return request(path, body, signal);
		calls.push(["lost-login", body]);
		return { action: "restart" };
	};
	const secret = "Authorization error. Your credentials may be expired or invalid. (Request ID: X)";

	f.event({ type: "assistant.turn_start", id: "t1", data: {} });
	f.event({
		type: "session.error",
		id: "e1",
		data: { errorType: "authorization", statusCode: 401, message: secret },
	});
	f.event({
		type: "session.error",
		id: "e2",
		data: { errorType: "authorization", statusCode: 401, message: secret },
	});
	await flush();
	assert.deepEqual(calls, [["activity", "working"]], "nothing is reported mid-run");
	f.event({ type: "session.idle", id: "i1", data: {} });
	await flush();
	assert.deepEqual(calls, [
		["activity", "working"],
		["activity", "idle"],
		[
			"lost-login",
			{
				seat: registration.id,
				native_session: registration.harness_session,
				pid: registration.pid,
				proc_start: registration.proc_start,
				kind: "authorization",
			},
		],
	]);
	assert.ok(!JSON.stringify(calls).includes("credentials"), "no error text leaves the extension");

	// A sub-agent's credential-authority refusal is the process's login too; it
	// is reported at the next idle even when the seat was already idle.
	f.event({
		type: "session.error",
		id: "e3",
		agentId: "sub-agent-1",
		data: {
			errorType: "query",
			message: "Execution failed: GitHub credential authority error: sign in again",
		},
	});
	f.event({ type: "session.idle", id: "i2", data: {} });
	await flush();
	assert.equal(calls.at(-1)[1].kind, "credential-authority");

	// Any other error, or a 401 that is not `authorization`, reports nothing.
	const before = calls.length;
	for (const data of [
		{ errorType: "quota", statusCode: 402, message: "You have exceeded your monthly quota" },
		{
			errorType: "authentication",
			statusCode: 401,
			message: "Authentication failed with provider",
		},
		{ errorType: "query", message: "No response was returned. GitHub credential authority error:" },
	])
		f.event({ type: "session.error", id: `x-${data.errorType}`, data });
	f.event({ type: "assistant.turn_start", id: "t2", data: {} });
	f.event({ type: "session.idle", id: "i3", data: {} });
	await flush();
	assert.deepEqual(
		calls.slice(before).map(([kind]) => kind),
		["activity", "activity"],
	);
	f.bridge.stop();
	await run;
});

test("F212: an unreachable or older daemon never breaks the turn that lost its login", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	const request = f.client.request;
	f.client.request = async (path, body, signal) => {
		if (path === "/v1/activity") return { seat: body.seat, state: body.state, changed: true };
		if (path === AUTH_ERROR_ROUTE) throw Object.assign(new Error("Pij HTTP 404"), { status: 404 });
		return request(path, body, signal);
	};
	f.event({
		type: "session.error",
		id: "e1",
		data: { errorType: "authorization", statusCode: 401 },
	});
	f.event({ type: "session.idle", id: "i1", data: {} });
	await flush();
	assert.deepEqual(
		f.reports.filter(({ kind }) => kind === "lost-login-unreported").map(({ status }) => status),
		[404],
	);
	assert.equal((await f.bridge.send({ to: "pij-peer", message: "still usable" })).ok, true);
	f.bridge.stop();
	await run;
});

test("F207: a tool boundary (root assistant.turn_end, then turn_start) publishes no idle; session.idle does", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	const published = [];
	const request = f.client.request;
	f.client.request = (path, body, signal) => {
		if (path !== "/v1/activity") return request(path, body, signal);
		published.push(body.state);
		return Promise.resolve({ seat: body.seat, state: body.state, changed: true });
	};
	// wallaby at 00:02:06Z: a shell tool finished, then Copilot's per-tool boundary.
	f.event({ type: "assistant.turn_start", id: "phase-1", data: {} });
	f.event({ type: "assistant.turn_end", id: "phase-1-end", data: {} });
	f.event({ type: "assistant.turn_start", id: "phase-2", data: {} });
	await flush();
	assert.deepEqual(published, ["working"], "no idle between a tool's phases");
	f.event({ type: "assistant.turn_end", id: "phase-2-end", data: {} });
	await flush();
	assert.deepEqual(published, ["working"], "a root turn_end alone is not the end of the turn");
	f.event({ type: "session.idle", id: "session-idle", data: {} });
	await flush();
	assert.deepEqual(published, ["working", "idle"]);
	f.bridge.stop();
	await run;
});

/**
 * A running bridge whose /v1/activity requests are recorded; stopped after the test.
 * `grant` is the context-report grant its registration answers with (plan 217).
 */
async function activityBridge(t, answer = () => ({ changed: true }), { grant, delay } = {}) {
	const f = fixture({
		...(delay ? { activityDelay: delay } : {}),
		// No lease renewal: a test re-registers by hand.
		heartbeatDelay: () => new Promise(() => {}),
	});
	if (grant !== undefined) {
		const register = f.client.request;
		f.client.request = async (path, body, signal) => {
			const answered = await register.call(f.client, path, body, signal);
			return path === "/v1/register" ? { ...answered, context_token: grant } : answered;
		};
	}
	const run = f.bridge.run();
	t.after(() => {
		f.bridge.stop();
		return run;
	});
	await f.accepted.promise;
	const published = [];
	const request = f.client.request;
	f.client.request = async (path, body, signal) => {
		if (path !== "/v1/activity") return request(path, body, signal);
		published.push({ state: body.state, signal });
		const outcome = answer(body);
		if (outcome instanceof Error) throw outcome;
		return { seat: body.seat, state: body.state, ...outcome };
	};
	return { f, published, states: () => published.map((entry) => entry.state) };
}

test("activity: sub-agent turns never flip the seat's state", async (t) => {
	const { f, states } = await activityBridge(t);
	f.event({ type: "assistant.turn_start", id: "sub-start", agentId: "sub-agent-9", data: {} });
	f.event({ type: "assistant.turn_end", id: "sub-end", agentId: "sub-agent-9", data: {} });
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await flush();
	assert.deepEqual(states(), ["working"]);
});

test("activity: a HydraFusion turn is working from routing, not only at its commit", async (t) => {
	const { f, states } = await activityBridge(t);
	// Recorded Copilot 1.0.97: phases emit no root turn_start; only the commit does.
	f.event({ type: "session.fusion_route_started", id: "route", ephemeral: true, data: {} });
	f.event({ type: "assistant.fusion_phase_completed", id: "primary-done", data: {} });
	await flush();
	assert.deepEqual(states(), ["working"]);
	f.event({ type: "assistant.turn_start", id: "commit-start", data: {} });
	f.event({ type: "assistant.turn_end", id: "commit-end", data: {} });
	f.event({ type: "session.idle", id: "commit-idle", data: {} });
	await flush();
	assert.deepEqual(states(), ["working", "idle"]);
});

// #46 review: a fused turn that ends without a commit has no root turn_end.
for (const terminal of ["abort", "session.fusion_completed"]) {
	test(`activity: routing's working is settled by ${terminal}`, async (t) => {
		const { f, states } = await activityBridge(t);
		f.event({ type: "session.fusion_route_started", id: "route", ephemeral: true, data: {} });
		await flush();
		f.event({
			type: terminal,
			id: "end",
			data: { reason: "user_initiated", outcome: "cancelled", fusionId: "fusion-1" },
		});
		await flush();
		assert.deepEqual(states(), ["working", "idle"]);
	});
}

test("activity: a failed route keeps working, because its fallback still runs", async (t) => {
	const { f, states } = await activityBridge(t);
	f.event({ type: "session.fusion_route_started", id: "route", ephemeral: true, data: {} });
	f.event({ type: "session.fusion_route_failed", id: "failed", data: { fallbackModel: "m" } });
	await flush();
	assert.deepEqual(states(), ["working"]);
});

test("activity: session.idle settles a working seat to idle", async (t) => {
	const { f, states } = await activityBridge(t);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	f.event({ type: "session.idle", id: "idle-1", data: {} });
	await flush();
	assert.deepEqual(states(), ["working", "idle"]);
});

// Plan 217 AC6: the size the daemon cannot read from events.jsonl, sent only
// with this registration's grant (review S153-001).
test("activity: the latest session.usage_info size rides the next post with the registration's grant", async (t) => {
	let refuseContext = false;
	const bodies = [];
	const { f } = await activityBridge(
		t,
		(body) => {
			bodies.push(body);
			return refuseContext && "context_tokens" in body
				? Object.assign(new Error("Pij HTTP 400"), { status: 400 })
				: { changed: true };
		},
		{ grant: "grant-1" },
	);
	const usage = (id, currentTokens, extra = {}) =>
		f.event({
			type: "session.usage_info",
			id,
			ephemeral: true,
			...extra,
			data: { currentTokens, tokenLimit: 952000, messagesLength: 40 },
		});
	const sent = () =>
		bodies.map((body) => [
			body.state,
			body.context_tokens,
			body.context_window_tokens,
			body.context_token,
		]);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await flush();
	usage("u-sub", 9, { agentId: "sub-agent-9" });
	usage("u-1", 640000);
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	await flush();
	assert.deepEqual(sent(), [
		["working", undefined, undefined, undefined],
		["idle", 640000, 952000, "grant-1"],
	]);
	// A refused report (a stale grant) still publishes the state, then stops
	// reporting until a registration answers with a new grant.
	refuseContext = true;
	f.event({ type: "assistant.turn_start", id: "turn-2", data: {} });
	await flush();
	f.event({ type: "session.idle", id: "turn-2-idle", data: {} });
	await flush();
	assert.deepEqual(sent().slice(2), [
		["working", 640000, 952000, "grant-1"],
		["working", undefined, undefined, undefined],
		["idle", undefined, undefined, undefined],
	]);
	assert.equal(f.reports.filter(({ kind }) => kind === "activity-unpublished").length, 0);
});

test("activity: a registration without a grant never reports a size", async (t) => {
	const bodies = [];
	const { f } = await activityBridge(t, (body) => {
		bodies.push(body);
		return { changed: true };
	});
	f.event({
		type: "session.usage_info",
		id: "u-1",
		ephemeral: true,
		data: { currentTokens: 640000, tokenLimit: 952000, messagesLength: 40 },
	});
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await flush();
	assert.deepEqual(Object.keys(bodies[0]).sort(), ["native_session", "seat", "state"]);
});

test("activity: working and idle still publish while receiving is held", async (t) => {
	const { f, states } = await activityBridge(t);
	f.bridge.holdReceiving(new NativeError("integrity hold under test"));
	await flush();
	assert.equal(f.reports.filter(({ kind }) => kind === "receive-held").length, 1);
	f.event({ type: "assistant.turn_start", id: "held-turn", data: {} });
	f.event({ type: "session.idle", id: "held-turn-idle", data: {} });
	await flush();
	assert.deepEqual(states(), ["working", "idle"], "the seat must not read working while idle");
});

test("activity: stop settles a seat left working to idle once, outside the stopped signal", async (t) => {
	const { f, published, states } = await activityBridge(t);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await flush();
	await f.bridge.stop("session.shutdown");
	assert.deepEqual(states(), ["working", "idle"]);
	assert.equal(published[1].signal.aborted, false, "the idle request outlives the stop abort");
	await f.bridge.stop("again");
	assert.equal(published.length, 2);
});

test("activity: stop publishes nothing for a seat already idle", async (t) => {
	const { f, states } = await activityBridge(t);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	await flush();
	await f.bridge.stop();
	assert.deepEqual(states(), ["working", "idle"]);
});

test("activity: a failed stop-time idle is reported and never throws", async (t) => {
	const { f, states } = await activityBridge(t, (body) =>
		body.state === "idle" ? new Error("Pij transport unavailable") : { changed: true },
	);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await flush();
	assert.equal(await f.bridge.stop(), undefined);
	assert.deepEqual(states(), ["working", "idle"]);
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "activity-unpublished").map((e) => e.state),
		["idle"],
	);
});

/** F230: activity retries wait here; each wait is recorded and ends at once unless held. */
function recordedWaits() {
	const waits = [];
	let hold = false;
	return {
		waits,
		holdNext: () => {
			hold = true;
		},
		delay: (ms, signal) => {
			waits.push(ms);
			if (!hold) return flush();
			hold = false;
			return new Promise((_resolve, reject) => {
				if (signal.aborted) reject(signal.reason);
				signal.addEventListener("abort", () => reject(signal.reason), { once: true });
			});
		},
	};
}

/** Turn the event loop until `done()`, failing (not hanging) if it never is. */
async function settles(done, what) {
	for (let turns = 0; turns < 1_000; turns++) {
		if (done()) return;
		await flush();
	}
	assert.fail(`never settled: ${what}`);
}

test("F230: an idle report that failed across a daemon restart lands after re-registration", async (t) => {
	const retry = recordedWaits();
	let down = false;
	const { f, states } = await activityBridge(
		t,
		() =>
			down
				? Object.assign(new Error("Pij transport unavailable"), { status: 503 })
				: { changed: true },
		{ delay: retry.delay },
	);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await flush();
	down = true;
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	await settles(() => retry.waits.length >= ACTIVITY_RETRY_MS.length, "every retry wait");
	await flush();
	assert.deepEqual(retry.waits, ACTIVITY_RETRY_MS, "bounded: every wait, then it stops");
	assert.equal(states().length, 2 + ACTIVITY_RETRY_MS.length);

	// The daemon is back and the seat re-registers; nothing new happened here.
	down = false;
	await f.bridge.register("heartbeat");
	await flush();
	assert.equal(states().at(-1), "idle", "the lost idle lands");
	assert.equal(f.bridge.activityPublished, "idle");
});

test("F230: a failed report retries until it lands, and a newer state supersedes it at once", async (t) => {
	const retry = recordedWaits();
	let failures = 2;
	const { f, states } = await activityBridge(
		t,
		() =>
			failures-- > 0
				? Object.assign(new Error("Pij HTTP 500"), { status: 500 })
				: { changed: true },
		{ delay: retry.delay },
	);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await settles(() => f.bridge.activityPublished === "working", "working lands");
	assert.deepEqual(states(), ["working", "working", "working"]);
	assert.deepEqual(retry.waits, ACTIVITY_RETRY_MS.slice(0, 2));

	// The turn ends and the idle report fails; while it waits to retry, a new
	// turn starts. The idle is never re-sent: only the newer working is.
	failures = 1;
	retry.holdNext();
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	await settles(() => retry.waits.length >= 3, "the idle retry waits");
	f.event({ type: "assistant.turn_start", id: "turn-2", data: {} });
	await settles(() => states().length >= 5, "the newer working is sent");
	await flush();
	assert.deepEqual(states().slice(3), ["idle", "working"]);
	assert.equal(f.bridge.activityPublished, "working");
});

/** Hold every /v1/activity request until `release()`; later ones go straight through. */
function holdActivity(f) {
	const request = f.client.request;
	let held = Promise.withResolvers();
	f.client.request = (path, body, signal) =>
		path === "/v1/activity" && held
			? held.promise.then(() => request(path, body, signal))
			: request(path, body, signal);
	return () => {
		held.resolve();
		held = undefined;
	};
}

test("F230 review: a re-registration behind a report in flight sends the state of that moment", async (t) => {
	const { f, states } = await activityBridge(t);
	const release = holdActivity(f);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	await f.bridge.register("heartbeat");
	f.event({ type: "assistant.turn_start", id: "turn-2", data: {} });
	f.event({ type: "session.idle", id: "turn-2-idle", data: {} });
	f.event({ type: "assistant.turn_start", id: "turn-3", data: {} });
	release();
	await settles(() => states().length >= 6, "every report is sent");
	await flush();
	// The re-registration's idle lands where it was observed, never after a
	// newer state: the last one sent is the seat's state now.
	assert.deepEqual(states(), ["working", "idle", "idle", "working", "idle", "working"]);
});

test("F230 review: a report superseded before it was first sent never waits to retry", async (t) => {
	const retry = recordedWaits();
	const { f, states } = await activityBridge(
		t,
		(body) =>
			body.state === "idle"
				? Object.assign(new Error("Pij HTTP 500"), { status: 500 })
				: { changed: true },
		{ delay: retry.delay },
	);
	const release = holdActivity(f);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	f.event({ type: "assistant.turn_start", id: "turn-2", data: {} });
	retry.holdNext();
	release();
	await settles(() => states().length >= 3, "the newer working is sent");
	assert.deepEqual(states(), ["working", "idle", "working"]);
	assert.deepEqual(retry.waits, [], "no wait for a state the seat has left");
});

// Review of #284 (pij-glorious-smelt's regressions, adopted where R2's did not
// already cover them).
test("F230 review: a report is sent only once the one before it is answered", async (t) => {
	const { f, states } = await activityBridge(t);
	const request = f.client.request;
	const first = Promise.withResolvers();
	let sent = 0;
	f.client.request = (path, body, signal) => {
		if (path !== "/v1/activity") return request(path, body, signal);
		sent += 1;
		return sent === 1
			? first.promise.then(() => request(path, body, signal))
			: request(path, body, signal);
	};
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await flush();
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	await flush();
	assert.equal(sent, 1, "the idle waits for the working's answer");
	first.resolve();
	await settles(() => states().length >= 2, "both are sent");
	assert.deepEqual(states(), ["working", "idle"]);
});

test("F230 review: a retry whose wait has ended never sends a state the seat has left", async (t) => {
	const waited = Promise.withResolvers();
	let failures = 1;
	const { f, states } = await activityBridge(
		t,
		() =>
			failures-- > 0
				? Object.assign(new Error("Pij HTTP 500"), { status: 500 })
				: { changed: true },
		{ delay: () => waited.promise },
	);
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await settles(() => states().length >= 1, "the working fails once");
	waited.resolve();
	f.event({ type: "session.idle", id: "turn-1-idle", data: {} });
	await settles(() => f.bridge.activityPublished === "idle", "the idle lands");
	await flush();
	assert.deepEqual(states(), ["working", "idle"]);
});

test("F230 review: the retry cap is per publication; the same state observed again starts another", async (t) => {
	const retry = recordedWaits();
	const { f, states } = await activityBridge(
		t,
		() => Object.assign(new Error("Pij transport unavailable"), { status: 503 }),
		{ delay: retry.delay },
	);
	const attempts = 1 + ACTIVITY_RETRY_MS.length;
	f.event({ type: "assistant.turn_start", id: "turn-1", data: {} });
	await settles(() => states().length >= attempts, "the first publication's attempts");
	await flush();
	f.event({ type: "assistant.turn_start", id: "turn-2", data: {} });
	await settles(() => states().length >= 2 * attempts, "the second publication's attempts");
	await flush();
	assert.equal(states().length, 2 * attempts, "each publication stops at its cap");
	assert.deepEqual(retry.waits, [...ACTIVITY_RETRY_MS, ...ACTIVITY_RETRY_MS]);
});

test("fyi claim: count gates the verbatim block; empty and failed claims add nothing", async () => {
	const golden = await readFile(
		new URL("../../../crates/testkit/fixtures/golden/fyi/block.txt", import.meta.url),
		"utf8",
	);
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	const answers = [
		{ seat: registration.id, count: 2, block: golden, ids: ["fyi-1", "fyi-2"] },
		{ seat: registration.id, count: 0, block: "", ids: [] },
		new Error("Pij transport unavailable"),
	];
	const bodies = [];
	const request = f.client.request;
	f.client.request = async (path, body, signal) => {
		if (path !== "/v1/fyi/claim") return request(path, body, signal);
		bodies.push(body);
		const answer = answers.shift();
		if (answer instanceof Error) throw answer;
		return answer;
	};

	assert.deepEqual(await f.bridge.claimFyis(), { additionalContext: golden });
	assert.equal(await f.bridge.claimFyis(), undefined);
	assert.equal(await f.bridge.claimFyis(), undefined);
	assert.deepEqual(bodies[0], {
		seat: registration.id,
		native_session: registration.harness_session,
		via: "hook:copilot",
	});
	f.bridge.stop();
	await run;
	assert.equal(await f.bridge.claimFyis(), undefined);
	assert.equal(bodies.length, 3, "a stopped bridge claims nothing");
});

for (const patch of [
	{ native_extension_delivery: false },
	{ harness: "omp" },
	{ id: "another" },
	{ session: "another-native" },
	{ proc: { pid: 138, proc_start: registration.proc_start } },
	{ pane: "%138" },
]) {
	test(`registration readback refuses ${JSON.stringify(patch)}`, async () => {
		const f = fixture();
		f.client.request = async () => ({ ...descriptor, ...patch });
		await f.bridge.run();
		assert.equal(f.trace.includes("claim"), false);
		assert.equal((await f.bridge.send({ to: "pij-peer", message: "not bound" })).ok, false);
		assert.ok(f.reports.some((e) => e.kind === "receive-held"));
		f.bridge.stop();
	});
}

test("registration tolerates additive plan135 binding metadata", async () => {
	const f = fixture();
	const request = f.client.request;
	f.client.request = (p, b, s) =>
		p === "/v1/register"
			? { ...descriptor, binding: { unexpected_future: true } }
			: request(p, b, s);
	const run = f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	await run;
});

test("manual identity requests daemon allocation; exact process rollover supersedes predecessor", () => {
	const input = {
		sessionId: registration.harness_session,
		host: { pid: registration.pid, proc_start: registration.proc_start, pane: registration.pane },
		folder: registration.folder,
		env: {},
	};
	const fresh = chooseRegistration({ ...input, seats: [] });
	assert.equal(fresh.id, "");
	assert.equal(
		fresh.id,
		chooseRegistration({
			...input,
			host: { ...input.host, pid: 999, proc_start: input.host.proc_start + 100 },
			seats: [],
		}).id,
	);
	assert.equal(chooseRegistration({ ...input, seats: [descriptor] }).id, registration.id);
	const rolled = chooseRegistration({ ...input, sessionId: "native-next", seats: [descriptor] });
	assert.equal(rolled.supersedes, registration.id);
	assert.notEqual(rolled.id, registration.id);
	assert.throws(
		() => chooseRegistration({ ...input, seats: [], env: { PIJ_SESSION_ID: "unproven" } }),
		/prebind|identity|corroborat/i,
	);
});

test("spawn binding requires exact process, pane and correlation", () => {
	const input = {
		sessionId: registration.harness_session,
		host: { pid: registration.pid, proc_start: registration.proc_start, pane: registration.pane },
		folder: registration.folder,
		env: { PIJ_SESSION_ID: registration.id, PIJ_SPAWN_ID: "spawn-137" },
	};
	assert.equal(
		chooseRegistration({
			...input,
			seats: [
				{
					...descriptor,
					proc: null,
					session: null,
					spawn_id: "spawn-137",
					native_extension_delivery: false,
				},
			],
		}).id,
		registration.id,
	);
	assert.throws(
		() => chooseRegistration({ ...input, seats: [{ ...descriptor, spawn_id: "another" }] }),
		/spawn|identity|corroborat/i,
	);
});

test("cold native resume nominates a unique attested address without trusting roster state", () => {
	const host = {
		...descriptor.proc,
		pid: 999,
		proc_start: descriptor.proc.proc_start + 100,
		pane: "%999",
	};
	for (const state of ["working", "dead"]) {
		const selected = chooseRegistration({
			sessionId: descriptor.session,
			host,
			folder: "/resumed",
			env: {},
			seats: [{ ...descriptor, state }],
		});
		assert.equal(selected.id, descriptor.id);
		assert.equal(selected.pid, host.pid);
		assert.equal(selected.proc_start, host.proc_start);
		assert.equal(selected.pane, host.pane);
		assert.equal(selected.supersedes, undefined);
	}
});

for (const [label, change] of [
	["tombstoned", { tombstoned_at: 1, state: "tombstoned" }],
	["native delivery withdrawn", { native_extension_delivery: false }],
]) {
	test(`same native session nominates its durable address when ${label}`, () => {
		const selected = chooseRegistration({
			sessionId: descriptor.session,
			host: { pid: 999, proc_start: descriptor.proc.proc_start + 100, pane: descriptor.pane },
			folder: "/resumed",
			env: {},
			seats: [{ ...descriptor, ...change }],
		});
		assert.equal(selected.id, descriptor.id);
		assert.equal(selected.supersedes, undefined);
	});
}

test("two live native addresses remain retryable despite tombstoned history", () => {
	const seats = [
		{ ...descriptor, id: "pij-history", tombstoned_at: 1 },
		descriptor,
		{ ...descriptor, id: "pij-second-live", state: "dead" },
	];
	assert.throws(
		() =>
			chooseRegistration({
				sessionId: descriptor.session,
				host: { ...descriptor.proc, pid: 999 },
				folder: "/work",
				env: {},
				seats,
			}),
		(error) => /multiple candidate/.test(error.message) && error.retryable === true,
	);
});

test("live native address outranks newer tombstones in adversarial alphabetical order", () => {
	const live = { ...descriptor, id: "pij-z-live", parent: "pij-live-parent" };
	const selected = chooseRegistration({
		sessionId: descriptor.session,
		host: { pid: 999, proc_start: descriptor.proc.proc_start + 300, pane: "%new" },
		folder: "/resumed",
		env: {},
		seats: [
			{
				...descriptor,
				id: "pij-a-retired",
				proc: { ...descriptor.proc, proc_start: descriptor.proc.proc_start + 200 },
				tombstoned_at: 2,
			},
			{ ...descriptor, id: "pij-b-retired", tombstoned_at: 1 },
			live,
		],
	});
	assert.equal(selected.id, live.id);
	assert.equal(selected.parent, live.parent);
	assert.equal(selected.supersedes, undefined);
});

test("all-tombstoned native addresses select newest process with missing starts last and id tie break", () => {
	const retired = { ...descriptor, tombstoned_at: 1, native_extension_delivery: false };
	const newest = {
		...retired,
		id: "pij-y-newest",
		proc: { ...descriptor.proc, proc_start: descriptor.proc.proc_start + 100 },
	};
	const seats = [
		{ ...retired, id: "pij-a-missing", proc: null },
		{ ...retired, id: "pij-b-older" },
		{ ...newest, id: "pij-z-tied" },
		newest,
	];
	for (const roster of [seats, [...seats].reverse()]) {
		const selected = chooseRegistration({
			sessionId: descriptor.session,
			host: { pid: 999, proc_start: descriptor.proc.proc_start + 200 },
			folder: "/resumed",
			env: {},
			seats: roster,
		});
		assert.equal(selected.id, newest.id);
		assert.equal(selected.supersedes, undefined);
	}
});

test("same-session nomination leaves missing historical process verification to the daemon", () => {
	const selected = chooseRegistration({
		sessionId: descriptor.session,
		host: { pid: 999, proc_start: descriptor.proc.proc_start + 100 },
		folder: "/resumed",
		env: {},
		seats: [{ ...descriptor, proc: null, tombstoned_at: 1 }],
	});
	assert.equal(selected.id, descriptor.id);
	assert.equal(selected.supersedes, undefined);
});

test("foreign harness cannot nominate a native session; its pane is the daemon's call (F196)", () => {
	const input = {
		sessionId: descriptor.session,
		host: { ...descriptor.proc, pid: 999 },
		folder: "/work",
		env: {},
		seats: [{ ...descriptor, harness: "pi" }],
	};
	assert.equal(chooseRegistration(input).id, "");
	// The roster carries no liveness, so a dead holder on this pane must reach
	// the daemon, which retires it, rather than be refused here.
	const onPane = chooseRegistration({ ...input, host: { ...input.host, pane: descriptor.pane } });
	assert.equal(onPane.id, "");
	assert.equal(onPane.pane, descriptor.pane);
});

test("plan 211: a fresh native address is allocated as explicit, or as a lease retry after a standby", async () => {
	const bodies = [];
	const client = {
		request: async (_path, body) => {
			bodies.push(body);
			return {
				...descriptor,
				id: "pij-bright-otter",
				session: body.harness_session,
				proc: { pid: body.pid, proc_start: body.proc_start },
				pane: body.pane,
			};
		},
	};
	const request = chooseRegistration({
		sessionId: "native-A",
		host: { ...descriptor.proc, pane: descriptor.pane },
		folder: "/work",
		env: {},
		seats: [],
	});
	assert.equal(request.id, "");
	await resolveRegistration(client, request, new AbortController().signal);
	await resolveRegistration(
		client,
		request,
		new AbortController().signal,
		undefined,
		"lease-retry",
	);
	assert.deepEqual(
		bodies.map((body) => body.attempt),
		["explicit", "lease-retry"],
	);
});

test("same-process A to B to A restores the retired native address and accepted journal", async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-retired-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const input = {
		sessionId: "native-A",
		host: { ...descriptor.proc, pane: descriptor.pane },
		folder: "/work",
		env: {},
	};
	const allocate = (request, id) =>
		resolveRegistration(
			{
				request: async () => ({
					...descriptor,
					id,
					session: request.harness_session,
					proc: { pid: request.pid, proc_start: request.proc_start },
					pane: request.pane,
				}),
			},
			request,
			new AbortController().signal,
		);
	const first = await allocate(chooseRegistration({ ...input, seats: [] }), "pij-bright-otter");
	const firstSeat = { ...descriptor, id: first.id, session: first.harness_session };
	const message = { ...claim.message, to: first.id };
	const oldJournal = new FileJournal(home, first);
	assert.equal(await oldJournal.begin(message), true);
	await oldJournal.accept(message, "old-acceptance");
	const nextRequest = chooseRegistration({ ...input, sessionId: "native-B", seats: [firstSeat] });
	assert.equal(nextRequest.supersedes, first.id);
	const next = await allocate(nextRequest, "pij-calm-badger");
	const retired = {
		...firstSeat,
		tombstoned_at: 1,
		native_extension_delivery: false,
		state: "tombstoned",
	};
	const current = { ...descriptor, id: next.id, session: next.harness_session };
	const reopenedRequest = chooseRegistration({ ...input, seats: [retired, current] });
	assert.equal(reopenedRequest.id, first.id);
	assert.equal(reopenedRequest.supersedes, undefined);
	const reopened = await resolveRegistration(
		{
			request: async () => assert.fail("Durable native identity must not request a fresh address"),
		},
		reopenedRequest,
		new AbortController().signal,
	);
	assert.notEqual(reopened.id, next.id);
	assert.equal((await new FileJournal(home, reopened).load(message)).nativeId, "old-acceptance");
	assert.equal((await oldJournal.load(message)).nativeId, "old-acceptance");
	const reopenedSeat = { ...firstSeat, id: reopened.id };
	assert.equal(
		chooseRegistration({
			...input,
			host: { ...input.host, pid: 999 },
			seats: [reopenedSeat, current],
		}).id,
		reopened.id,
	);
	const coldReopen = chooseRegistration({
		...input,
		host: { ...input.host, pid: 999 },
		seats: [retired],
	});
	assert.equal(coldReopen.id, retired.id);
	assert.equal(coldReopen.supersedes, undefined);
	assert.throws(
		() =>
			chooseRegistration({
				...input,
				seats: [retired],
				env: { PIJ_SESSION_ID: retired.id, PIJ_SPAWN_ID: "retired-launch" },
			}),
		(error) => error.retryable === false,
	);
	assert.equal(
		chooseRegistration({ ...input, seats: [{ ...retired, native_extension_delivery: true }] }).id,
		retired.id,
	);
});

test("fresh native conversation nominates new address without retiring old pane owner locally", () => {
	const host = {
		...descriptor.proc,
		pid: 999,
		proc_start: descriptor.proc.proc_start + 100,
		pane: descriptor.pane,
	};
	for (const state of ["working", "dead", "tombstoned"]) {
		const old = {
			...descriptor,
			state,
			native_extension_delivery: state !== "tombstoned",
			tombstoned_at: state === "tombstoned" ? 1 : null,
		};
		const selected = chooseRegistration({
			sessionId: "fresh-native",
			host,
			folder: "/work",
			env: {},
			seats: [old],
		});
		assert.notEqual(selected.id, old.id);
		assert.equal(selected.supersedes, undefined);
		assert.equal(selected.harness_session, "fresh-native");
		assert.equal(old.state, state);
		assert.equal(old.session, descriptor.session);
		assert.deepEqual(old.proc, descriptor.proc);
	}
});

test("verified spawn allocation retains its id and parent over a correlated session address", () => {
	const host = { ...descriptor.proc, pid: 999, pane: descriptor.pane };
	const candidate = { ...descriptor, spawn_id: "spawn-137", parent: "pij-parent" };
	const prebind = {
		...candidate,
		id: "pij-preallocated",
		parent: "pij-allocated-parent",
		session: null,
		proc: null,
		native_extension_delivery: false,
	};
	const input = {
		sessionId: descriptor.session,
		host,
		folder: "/work",
		seats: [candidate, prebind],
	};
	const selected = chooseRegistration({
		...input,
		env: { PIJ_SESSION_ID: prebind.id, PIJ_SPAWN_ID: candidate.spawn_id },
	});
	assert.equal(selected.id, prebind.id);
	assert.equal(selected.supersedes, undefined);
	assert.equal(selected.parent, prebind.parent);
});

test("fresh verified spawn keeps its allocated identity and journal separate from the saved session", async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-prebind-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const saved = {
		...descriptor,
		pane: "%old",
		spawn_id: "old-spawn",
		parent: "pij-original-parent",
	};
	const prebind = {
		id: "pij-new-prebind",
		harness: "copilot",
		session: null,
		proc: null,
		pane: "%new",
		spawn_id: "new-spawn",
		parent: "pij-new-parent",
		native_extension_delivery: false,
	};
	const savedJournal = new FileJournal(home, { ...registration, id: saved.id });
	const savedMessage = { ...claim.message, to: saved.id };
	assert.equal(await savedJournal.begin(savedMessage), true);
	await savedJournal.accept(savedMessage, "saved-acceptance");
	const selected = chooseRegistration({
		sessionId: saved.session,
		host: { pid: 999, proc_start: 200, pane: prebind.pane },
		folder: "/work",
		seats: [saved, prebind],
		env: { PIJ_SESSION_ID: prebind.id, PIJ_SPAWN_ID: prebind.spawn_id },
	});
	assert.equal(selected.id, prebind.id);
	assert.equal(selected.spawn_id, prebind.spawn_id);
	assert.equal(selected.parent, prebind.parent);
	assert.equal(selected.supersedes, undefined);
	const spawnedJournal = new FileJournal(home, selected);
	assert.equal(await spawnedJournal.load(savedMessage), undefined);
	const spawnedMessage = { ...savedMessage, to: prebind.id };
	assert.equal(await spawnedJournal.begin(spawnedMessage), true);
	await spawnedJournal.accept(spawnedMessage, "spawned-acceptance");
	assert.equal((await savedJournal.load(savedMessage)).nativeId, "saved-acceptance");
	assert.equal((await spawnedJournal.load(spawnedMessage)).nativeId, "spawned-acceptance");
});

test("verified spawn with a compatible saved session retains the allocated parent", () => {
	const saved = { ...descriptor, parent: "pij-saved-parent" };
	const prebind = {
		...saved,
		id: "pij-preallocated",
		proc: null,
		spawn_id: "spawn-137",
		parent: "pij-allocated-parent",
		native_extension_delivery: false,
	};
	const selected = chooseRegistration({
		sessionId: saved.session,
		host: { pid: 999, proc_start: descriptor.proc.proc_start + 100, pane: prebind.pane },
		folder: "/work",
		env: { PIJ_SESSION_ID: prebind.id, PIJ_SPAWN_ID: prebind.spawn_id },
		seats: [saved, prebind],
	});
	assert.equal(selected.id, prebind.id);
	assert.equal(selected.parent, prebind.parent);
	assert.equal(selected.supersedes, undefined);
});

for (const [label, change] of [
	["relay allocation", { relay: true }],
	["different native session", { session: "another-native-session" }],
	["tombstoned allocation", { tombstoned_at: 1 }],
	["different pane", { pane: "%other" }],
	["bound process", { proc: { pid: 500, proc_start: 100 } }],
	["foreign harness", { harness: "pi" }],
]) {
	test(`spawn prebind cannot bypass ownership for ${label}`, () => {
		const saved = { ...descriptor, pane: "%old", spawn_id: "old-spawn" };
		const prebind = {
			id: "pij-preallocated",
			harness: "copilot",
			proc: null,
			session: null,
			pane: "%new",
			spawn_id: "new-spawn",
			...change,
		};
		assert.throws(
			() =>
				chooseRegistration({
					sessionId: saved.session,
					host: { pid: 999, proc_start: descriptor.proc.proc_start + 100, pane: "%new" },
					folder: "/work",
					env: { PIJ_SESSION_ID: prebind.id, PIJ_SPAWN_ID: prebind.spawn_id },
					seats: [saved, prebind],
				}),
			(error) => error.retryable === false,
		);
	});
}

test("same-process native successor reload corroborates immutable launch id by spawn correlation", () => {
	const current = { ...descriptor, spawn_id: "spawn-137", parent: "pij-parent" };
	const selected = chooseRegistration({
		sessionId: current.session,
		host: { ...current.proc, pane: current.pane },
		folder: "/work",
		env: { PIJ_SESSION_ID: "pij-bootstrap-address", PIJ_SPAWN_ID: current.spawn_id },
		seats: [current],
	});
	assert.equal(selected.id, current.id);
	assert.equal(selected.spawn_id, current.spawn_id);
	assert.equal(selected.parent, current.parent);
});

test("saved native session alone cannot corroborate a wrong requested id with matching spawn", () => {
	const saved = { ...descriptor, spawn_id: "spawn-137" };
	assert.throws(
		() =>
			chooseRegistration({
				sessionId: saved.session,
				host: { pid: 999, proc_start: descriptor.proc.proc_start + 100 },
				folder: "/work",
				env: { PIJ_SESSION_ID: "pij-incorrect-request", PIJ_SPAWN_ID: saved.spawn_id },
				seats: [saved],
			}),
		(error) => /not corroborated/.test(error.message) && error.retryable === false,
	);
});

test("native session resolution precedes stale pane metadata and duplicate process candidates", () => {
	const input = {
		sessionId: descriptor.session,
		host: { ...descriptor.proc, pane: "%moved" },
		folder: "/work",
		env: {},
	};
	const selected = chooseRegistration({ ...input, seats: [descriptor] });
	assert.equal(selected.id, descriptor.id);
	assert.equal(selected.pane, input.host.pane);
	assert.throws(
		() => chooseRegistration({ ...input, seats: [descriptor, { ...descriptor, id: "duplicate" }] }),
		(error) => error.retryable === true,
	);
});

test("two live same-session addresses cannot hide behind an exact process or verified prebind", () => {
	const duplicate = {
		...descriptor,
		id: "pij-other-live",
		proc: { pid: 999, proc_start: descriptor.proc.proc_start + 100 },
	};
	const prebind = {
		id: "pij-preallocated",
		harness: "copilot",
		proc: null,
		pane: descriptor.pane,
		spawn_id: "spawn-137",
	};
	assert.throws(
		() =>
			chooseRegistration({
				sessionId: descriptor.session,
				host: { ...descriptor.proc, pane: descriptor.pane },
				folder: "/work",
				env: { PIJ_SESSION_ID: prebind.id, PIJ_SPAWN_ID: prebind.spawn_id },
				seats: [descriptor, duplicate, prebind],
			}),
		(error) => error.retryable === true,
	);
});

test("same-session nomination cannot corroborate an unrelated requested identity", () => {
	assert.throws(
		() =>
			chooseRegistration({
				sessionId: descriptor.session,
				host: { pid: 999, proc_start: descriptor.proc.proc_start + 100 },
				folder: "/work",
				env: { PIJ_SESSION_ID: "pij-unrelated-prebind" },
				seats: [descriptor],
			}),
		(error) => error.retryable === false,
	);
});

test("exact native process cannot corroborate an incorrect requested id", () => {
	assert.throws(
		() =>
			chooseRegistration({
				sessionId: descriptor.session,
				host: { ...descriptor.proc, pane: descriptor.pane },
				folder: "/work",
				env: { PIJ_SESSION_ID: "pij-incorrect-request" },
				seats: [descriptor],
			}),
		(error) => /not corroborated/.test(error.message) && error.retryable === false,
	);
});

test("correct requested id cannot corroborate an incorrect spawn correlation", () => {
	assert.throws(
		() =>
			chooseRegistration({
				sessionId: descriptor.session,
				host: { pid: 999, proc_start: descriptor.proc.proc_start + 100 },
				folder: "/work",
				env: { PIJ_SESSION_ID: descriptor.id, PIJ_SPAWN_ID: "incorrect-spawn" },
				seats: [{ ...descriptor, spawn_id: "allocated-spawn" }],
			}),
		(error) => /Spawn correlation/.test(error.message) && error.retryable === false,
	);
});

test("process start uses daemon local C-locale packed stamp with calendar checks", () => {
	assert.equal(parseProcessStart("Sat Sep  5 12:00:00 2026"), 20260905120000);
	for (const invalid of ["bad", "Mon Feb 30 12:00:00 2026", "Sat Sep 5 25:00:00 2026"])
		assert.throws(() => parseProcessStart(invalid));
});

test("real filesystem journal survives restart and hashes opaque ids with private modes", async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-journal-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const journal = new FileJournal(home, registration);
	const message = { ...claim.message, msg_id: "../../opaque/message" };
	const resumed = {
		...registration,
		pid: registration.pid + 1,
		proc_start: registration.proc_start + 100,
	};
	assert.equal(await journal.begin(message), true);
	assert.equal(await new FileJournal(home, resumed).begin(message), false);
	await journal.accept(message, "native-durable");
	const restarted = new FileJournal(home, resumed);
	assert.equal((await restarted.load(message)).nativeId, "native-durable");
	assert.equal((await stat(journal.directory)).mode & 0o777, 0o700);
	assert.equal((await stat(journal.path(message))).mode & 0o777, 0o600);
	assert.ok(journal.path(message).startsWith(journal.directory));
	const next = new FileJournal(home, { ...registration, harness_session: "different" });
	assert.equal(await next.load(message), undefined);
	assert.equal(await next.begin(message), true);
	const otherSeat = new FileJournal(home, { ...resumed, id: "different-seat" });
	assert.equal(await otherSeat.load(message), undefined);
	assert.match(await readFile(journal.path(message), "utf8"), /native-durable/);
});

test("real chooseRegistration and filesystem preserve accepted-before-ack across changed host", {
	timeout: 2000,
}, async (t) => {
	const home = await mkdtemp(join(tmpdir(), "pij-native-restart-"));
	t.after(() => rm(home, { recursive: true, force: true }));
	const input = {
		sessionId: descriptor.session,
		host: { ...descriptor.proc, pane: descriptor.pane },
		folder: "/work",
		env: {},
	};
	const selected = await resolveRegistration(
		{ request: async () => ({ ...descriptor, id: "pij-bright-otter" }) },
		chooseRegistration({ ...input, seats: [] }),
		new AbortController().signal,
	);
	const registered = { ...descriptor, id: selected.id };
	const queued = { ...claim, message: { ...claim.message, to: selected.id } };
	const journal = new FileJournal(home, selected);
	const first = fixture({ registration: selected, journal });
	t.after(() => first.bridge.stop());
	const request = first.client.request;
	let failedAcks = 0;
	first.client.claimInbox = async (consumer) => {
		assert.deepEqual(consumer, { ...tuple, seat: selected.id });
		return { claims: [queued], hold: null };
	};
	first.client.request = async (path, body, signal) => {
		if (path === "/v1/register") {
			assert.deepEqual(body, { ...selected, attempt: "explicit" });
			return registered;
		}
		if (path === "/v1/inbox/ack") {
			failedAcks++;
			assert.equal((await journal.load(claim.message)).state, "accepted");
			first.bridge.stop();
			throw new Error("Process stopped after durable acceptance before daemon acknowledgement");
		}
		return request(path, body, signal);
	};
	await first.bridge.run();
	assert.equal(failedAcks, 1);
	assert.equal(first.trace.filter((step) => step === "release").length, 0);
	assert.equal(first.trace.filter((step) => step === "send").length, 1);
	assert.equal(
		first.reports.some((event) => event.kind === "inbox-acknowledged"),
		false,
	);

	const resumed = chooseRegistration({
		...input,
		host: { ...input.host, pid: selected.pid + 1, proc_start: selected.proc_start + 100 },
		seats: [registered],
	});
	assert.equal(resumed.id, selected.id);
	assert.notEqual(resumed.pid, selected.pid);
	assert.notEqual(resumed.proc_start, selected.proc_start);
	const live = {
		native_session: resumed.harness_session,
		pid: resumed.pid,
		proc_start: resumed.proc_start,
	};
	const second = fixture({ registration: resumed, journal: new FileJournal(home, resumed) });
	t.after(() => second.bridge.stop());
	let claims = 0;
	let sends = 0;
	const acks = [];
	second.client.claimInbox = async (consumer) => {
		claims++;
		assert.deepEqual(consumer, { seat: resumed.id, ...live });
		return { claims: [{ ...queued, native_consumer: live }], hold: null };
	};
	const resumedRequest = second.client.request;
	second.client.request = async (path, body, signal) => {
		if (path === "/v1/register") {
			assert.deepEqual(body, { ...resumed, attempt: "explicit" });
			return { ...registered, proc: { pid: resumed.pid, proc_start: resumed.proc_start } };
		}
		if (path === "/v1/inbox/ack") {
			acks.push(body);
			return claim.job_id;
		}
		return resumedRequest(path, body, signal);
	};
	second.native.send = async () => {
		sends++;
		throw new Error("Duplicate native send after process restart");
	};
	second.history.push({
		type: "user.message",
		id: "resumed-user",
		data: { messageId: "native-message-137" },
	});
	const secondRun = second.bridge.run();
	await second.accepted.promise;
	await flush();
	assert.equal(claims, 1);
	assert.equal(sends, 0);
	assert.equal(second.trace.filter((step) => step === "release").length, 0);
	assert.deepEqual(acks, [{ seat: resumed.id, ...live, job_id: claim.job_id }]);
	assert.ok(
		second.reports.some(
			(event) =>
				event.kind === "inbox-acknowledged" && event.grade === "native-consumed-not-model-complete",
		),
	);
	assert.ok(second.reports.some((event) => event.kind === "completion-wait"));
	assert.equal(
		(await second.bridge.send({ to: "pij-peer", message: "restart-held outgoing" })).ok,
		true,
	);
	second.bridge.stop();
	await secondRun;
	const fresh = chooseRegistration({
		...input,
		sessionId: "brand-new-native",
		host: { ...input.host, pid: resumed.pid + 1 },
		seats: [registered],
	});
	assert.notEqual(fresh.id, selected.id);
	assert.equal(await new FileJournal(home, fresh).load(queued.message), undefined);
});

test("HTTP client reloads key on every request, binds tuple, keeps bounded non-JSON diagnostic", async () => {
	let key = "first-secret";
	const headers = [];
	const client = new DaemonClient({
		addr: "127.0.0.1:13700",
		stateDir: "/isolated",
		readKey: async () => key,
		fetch: async (_url, init) => {
			headers.push(init.headers.Authorization);
			return new Response(JSON.stringify({ ok: true, v: 2, data: [] }));
		},
	});
	await client.claimInbox(tuple);
	key = "rotated-secret";
	await client.claimInbox(tuple);
	assert.deepEqual(headers, ["Bearer first-secret", "Bearer rotated-secret"]);
	const broken = new DaemonClient({
		addr: "127.0.0.1:13700",
		stateDir: "/isolated",
		readKey: async () => key,
		fetch: async () => new Response(`not-json ${"x".repeat(10000)}`, { status: 503 }),
	});
	await assert.rejects(
		broken.claimInbox(tuple),
		(error) =>
			error.message.includes("503") &&
			error.message.includes("not-json") &&
			error.message.length < 5000 &&
			!error.message.includes(key),
	);
});

/** Node's fetch on a closed port: a TypeError whose cause carries ECONNREFUSED. */
const refused = () =>
	Object.assign(new TypeError("fetch failed"), {
		cause: Object.assign(new Error("connect ECONNREFUSED 127.0.0.1:7461"), {
			code: "ECONNREFUSED",
		}),
	});

test("F174: a refused connection waits out a daemon restart, then answers", async () => {
	const paths = [];
	const pauses = [];
	let down = 3;
	const client = new DaemonClient({
		addr: "127.0.0.1:7461",
		stateDir: "/isolated",
		readKey: async () => "k",
		pause: async (ms) => {
			pauses.push(ms);
		},
		fetch: async (url) => {
			paths.push(new URL(url).pathname);
			if (down-- > 0) throw refused();
			return new Response(JSON.stringify({ ok: true, v: 2, data: { msg_id: "m" } }));
		},
	});
	assert.deepEqual(await client.request("/v1/send", { msg_id: "m" }), { msg_id: "m" });
	assert.deepEqual(pauses, [250, 500, 1000]);
	assert.equal(paths.length, 4);
});

test("F174: the daemon that comes back has a new key, read before each try and after one 401", async () => {
	const answer = (authorization) =>
		authorization === "Bearer new-key"
			? new Response(JSON.stringify({ ok: true, v: 2, data: { msg_id: "m" } }))
			: new Response(
					JSON.stringify({ ok: false, v: 2, error: "auth", meta: "missing or wrong bearer token" }),
					{ status: 401 },
				);
	// late: the new daemon publishes its key once the first request has arrived, after its bind.
	for (const late of [false, true]) {
		let key = "old-key";
		let down = 2;
		const sent = [];
		const client = new DaemonClient({
			addr: "127.0.0.1:7461",
			stateDir: "/isolated",
			readKey: async () => key,
			pause: async () => {},
			fetch: async (_url, init) => {
				if (down-- > 0) {
					if (down === 0 && !late) key = "new-key";
					throw refused();
				}
				if (late) key = "new-key";
				sent.push(init.headers.Authorization);
				return answer(init.headers.Authorization);
			},
		});
		assert.deepEqual(await client.request("/v1/send", { msg_id: "m" }), { msg_id: "m" });
		assert.deepEqual(
			sent,
			late ? ["Bearer old-key", "Bearer new-key"] : ["Bearer new-key"],
			`late=${late}`,
		);
	}
});

test("F174: a 401 with no restart behind it is an answer, sent once", async () => {
	let sent = 0;
	const client = new DaemonClient({
		addr: "127.0.0.1:7461",
		stateDir: "/isolated",
		readKey: async () => "k",
		pause: async () => assert.fail("must not wait"),
		fetch: async () => {
			sent += 1;
			return new Response(JSON.stringify({ ok: false, v: 2, error: "auth", meta: "no" }), {
				status: 401,
			});
		},
	});
	await assert.rejects(client.request("/v1/send", { msg_id: "m" }));
	assert.equal(sent, 1);
});

test("F174: a daemon that stays down is named once the wait runs out", async () => {
	const pauses = [];
	const client = new DaemonClient({
		addr: "127.0.0.1:7461",
		stateDir: "/isolated",
		readKey: async () => "k",
		pause: async (ms) => {
			pauses.push(ms);
		},
		fetch: async () => {
			throw refused();
		},
	});
	await assert.rejects(client.request("/v1/send", { msg_id: "m" }), (error) => {
		assert.equal(
			error.message,
			"the daemon is restarting or down: retry, or run pij-rs ping (127.0.0.1:7461 refused connections for 20 s)",
		);
		return true;
	});
	assert.deepEqual(pauses, [250, 500, 1000, 2000, 4000, 4000, 4000, 4000]);
});

test("F174: a reset is never sent again, and only pij_send's route waits", async () => {
	for (const [path, failure] of [
		[
			"/v1/send",
			() => Object.assign(new TypeError("fetch failed"), { cause: { code: "ECONNRESET" } }),
		],
		["/v1/fyi/claim", refused],
		["/v1/turn-end", refused],
		["/v1/activity", refused],
		["/v1/register", refused],
		["/v1/seats/related?session=native-shell-137", refused],
	]) {
		let sent = 0;
		const client = new DaemonClient({
			addr: "127.0.0.1:7461",
			stateDir: "/isolated",
			readKey: async () => "k",
			pause: async () => assert.fail(`${path} must not wait`),
			fetch: async () => {
				sent += 1;
				throw failure();
			},
		});
		await assert.rejects(client.request(path, {}), /Pij transport unavailable/);
		assert.equal(sent, 1, path);
	}
});

test("only typed HTTP 409 registration refusals permit retry", async () => {
	const refusal = {
		ok: false,
		v: 2,
		command: "pij register",
		error: "refused",
		details: { retryable: true },
		meta: "registration temporarily unavailable",
	};
	for (const [label, path, status, envelope, retryable] of [
		["typed refusal", "/v1/register", 409, refusal, true],
		[
			"legacy HTTP 400 text",
			"/v1/register",
			400,
			{
				...refusal,
				details: undefined,
				meta: "seat id belongs to a different process incarnation; retryable",
			},
			false,
		],
		["wrong HTTP status", "/v1/register", 400, refusal, false],
		["wrong envelope version", "/v1/register", 409, { ...refusal, v: 1 }, false],
		["wrong command", "/v1/register", 409, { ...refusal, command: "pij inbox" }, false],
		["wrong error kind", "/v1/register", 409, { ...refusal, error: "retryable" }, false],
		["security refusal", "/v1/register", 409, { ...refusal, details: { retryable: false } }, false],
		["missing retry authorization", "/v1/register", 409, { ...refusal, details: undefined }, false],
		[
			"untyped retry authorization",
			"/v1/register",
			409,
			{ ...refusal, details: { retryable: "true" } },
			false,
		],
		["not a refusal", "/v1/register", 409, { ...refusal, ok: true }, false],
		["different endpoint", "/v1/send", 409, refusal, false],
	]) {
		const client = new DaemonClient({
			addr: "127.0.0.1:13700",
			stateDir: "/isolated",
			readKey: async () => "fixture-key",
			fetch: async () => new Response(JSON.stringify(envelope), { status }),
		});
		await assert.rejects(client.request(path, registration), (error) => {
			assert.equal(error.retryable, retryable, label);
			return true;
		});
	}
});

test("F222: a daemon without the related-rows route is waited out; other 404s are not", async () => {
	for (const [path, retryable] of [
		["/v1/seats/related?session=native-shell-137", true],
		["/v1/seats?scope=local", false],
		["/v1/inbox/typing?seat=pij-a", false],
	]) {
		const client = new DaemonClient({
			addr: "127.0.0.1:13700",
			stateDir: "/isolated",
			readKey: async () => "fixture-key",
			fetch: async () => new Response("", { status: 404 }),
		});
		await assert.rejects(client.request(path), (error) => {
			assert.equal(error.retryable, retryable, path);
			return true;
		});
	}
});

test("F222: a requested id the daemon names closed stops for good; one not written yet is retried", () => {
	const closedRow = {
		id: "pij-closed-child",
		harness: "copilot",
		proc: null,
		pane: "%2",
		spawn_id: "spawn-closed",
		tombstoned_at: 5,
	};
	const input = {
		sessionId: "native-session",
		host: { pid: 999, proc_start: 20260905120000, pane: "%2" },
		folder: "/work",
		env: { PIJ_SESSION_ID: closedRow.id, PIJ_SPAWN_ID: closedRow.spawn_id },
	};
	assert.throws(
		() => chooseRegistration({ ...input, ...registrationRows([closedRow]) }),
		(error) =>
			error.closed === true &&
			error.retryable === false &&
			error.safeDiagnostic === "this Pij seat (pij-closed-child) was closed",
	);
	assert.throws(
		() => chooseRegistration({ ...input, ...registrationRows([]) }),
		(error) => /not corroborated/.test(error.message) && error.retryable === true && !error.closed,
	);
});

test("R270-001: a closed row of another launch is a prior incarnation, retried until this launch's prebind registers", () => {
	// A revive (or a respawn reusing the id) mints a new spawn id and starts the
	// child before it writes the fresh prebind; until then the old closed row is all
	// the daemon has for the id.
	const stale = {
		id: "pij-revived-child",
		harness: "copilot",
		session: "old-native-session",
		proc: { pid: 555, proc_start: 20260905110000 },
		pane: "%2",
		spawn_id: "old-launch",
		tombstoned_at: 5,
	};
	const fresh = {
		id: stale.id,
		harness: "copilot",
		session: null,
		proc: null,
		pane: "%2",
		spawn_id: "new-launch",
	};
	const input = {
		sessionId: "native-session",
		host: { pid: 999, proc_start: 20260905120000, pane: "%2" },
		folder: "/work",
		env: { PIJ_SESSION_ID: stale.id, PIJ_SPAWN_ID: fresh.spawn_id },
	};
	assert.throws(
		() => chooseRegistration({ ...input, ...registrationRows([stale]) }),
		(error) => /not corroborated/.test(error.message) && error.retryable === true && !error.closed,
	);
	const registration = chooseRegistration({ ...input, ...registrationRows([fresh]) });
	assert.equal(registration.id, stale.id);
	assert.equal(registration.spawn_id, fresh.spawn_id);
	// Without a spawn id, only the same native session or process is this launch.
	const unspawned = { ...input, env: { PIJ_SESSION_ID: stale.id } };
	assert.throws(
		() => chooseRegistration({ ...unspawned, ...registrationRows([stale]) }),
		(error) => error.retryable === true && !error.closed,
	);
	assert.throws(
		() =>
			chooseRegistration({
				...unspawned,
				...registrationRows([{ ...stale, session: input.sessionId }]),
			}),
		(error) => error.closed === true && error.retryable === false,
	);
	assert.throws(
		() =>
			chooseRegistration({
				...unspawned,
				...registrationRows([{ ...stale, proc: { pid: 999, proc_start: 20260905120000 } }]),
			}),
		(error) => error.closed === true && error.retryable === false,
	);
});

test("plan 211: only a typed E-RS-SEAT-RETIRED registration refusal marks the seat retired", async () => {
	const retired = {
		ok: false,
		v: 2,
		command: "pij register",
		error: "refused",
		details: { code: "E-RS-SEAT-RETIRED", seat: "pij-old" },
		meta: "seat pij-old is retired (superseded, 1); a different session may not take it",
	};
	for (const [label, path, status, envelope, expected] of [
		["typed retired refusal", "/v1/register", 400, retired, true],
		["other code", "/v1/register", 400, { ...retired, details: { code: "E-RS-OTHER" } }, false],
		["wrong status", "/v1/register", 409, retired, false],
		["different endpoint", "/v1/send", 400, retired, false],
	]) {
		const client = new DaemonClient({
			addr: "127.0.0.1:13700",
			stateDir: "/isolated",
			readKey: async () => "fixture-key",
			fetch: async () => new Response(JSON.stringify(envelope), { status }),
		});
		await assert.rejects(client.request(path, registration), (error) => {
			assert.equal(error.retired === true, expected, label);
			assert.equal(error.retryable, false, label);
			return true;
		});
	}
});

test("F196: a typed E-RS-PANE-HELD refusal prints the take-over command, and only validated fields", async () => {
	const held = {
		ok: false,
		v: 2,
		command: "pij register",
		error: "refused",
		details: {
			code: "E-RS-PANE-HELD",
			holder: "pij-selected-alpaca",
			pane: "%135",
			take_over: "SECRET_REMOTE_TEXT",
		},
		meta: "SECRET_REMOTE_TEXT",
	};
	const banner = async (envelope, status = 400) => {
		const client = new DaemonClient({
			addr: "127.0.0.1:13700",
			stateDir: "/isolated",
			readKey: async () => "fixture-key",
			fetch: async () => new Response(JSON.stringify(envelope), { status }),
		});
		const error = await client.request("/v1/register", registration).then(
			() => assert.fail("refused"),
			(error) => error,
		);
		assert.equal(error.retryable, false);
		const logs = [];
		await createNativeReporter({ log: async (line) => logs.push(line), capture: () => {} })({
			kind: "extension-unavailable",
			safeDiagnostic: error.safeDiagnostic,
			takeOver: error.takeOver,
		});
		assert.doesNotMatch(logs[0], /SECRET_REMOTE_TEXT/);
		return logs[0];
	};
	const typed = await banner(held);
	assert.match(typed, /pane %135 is recorded for seat pij-selected-alpaca/);
	assert.match(
		typed,
		/take the pane over with `pij-rs adopt %135 --harness copilot --take-over --why <reason>`/,
	);
	assert.doesNotMatch(typed, /restart the Copilot CLI/);
	for (const details of [
		{ ...held.details, pane: "%135; rm -rf ~" },
		{ ...held.details, holder: "pij-x `whoami`" },
		{ ...held.details, code: "E-RS-OTHER" },
	]) {
		const untyped = await banner({ ...held, details });
		assert.doesNotMatch(untyped, /take-over|rm -rf|whoami/);
		assert.match(untyped, /native registration failed: Pij HTTP 400/);
	}
	assert.doesNotMatch(await banner(held, 409), /take-over/);
});

test("plan 211: a retired address stops the heartbeat instead of re-registering every few seconds", async (t) => {
	let registers = 0;
	const waits = [];
	const f = fixture({
		async heartbeatDelay(ms, signal) {
			waits.push(ms);
			await flush();
			if (waits.length > 5) f.bridge.stop();
			signal.throwIfAborted();
		},
	});
	t.after(() => f.bridge.stop());
	const request = f.client.request;
	f.client.request = async (path, body, signal) => {
		if (path === "/v1/inbox/heartbeat") return { state: "unavailable" };
		if (path === "/v1/register") {
			registers++;
			const error = new NativeError("Pij HTTP 400", false, "seat retired");
			error.retired = true;
			throw error;
		}
		return request(path, body, signal);
	};
	await f.bridge.keepReceiverAlive();
	assert.equal(registers, 1, "one re-registration, then it stops");
	assert.deepEqual(waits, [250]);
	assert.equal(f.reports.filter(({ kind }) => kind === "receive-held").length, 1, "said once");
});

async function deadlineHttpFixture(t, handler) {
	const requests = [];
	const server = createServer(async (request, response) => {
		let raw = "";
		for await (const chunk of request) raw += chunk;
		const entry = {
			url: new URL(request.url, "http://localhost"),
			method: request.method,
			authorization: request.headers.authorization,
			body: raw ? JSON.parse(raw) : undefined,
		};
		requests.push(entry);
		if (entry.url.pathname === "/v1/inbox/heartbeat") {
			response.end(
				JSON.stringify({
					ok: true,
					v: 2,
					data: { state: "live", lease_ms: 60000, renew_after_ms: 20000 },
				}),
			);
			return;
		}
		handler(entry, response);
	});
	t.after(
		() =>
			new Promise((resolve) => {
				server.closeAllConnections();
				server.close(resolve);
			}),
	);
	await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
	const client = new DaemonClient({
		addr: `127.0.0.1:${server.address().port}`,
		stateDir: "/isolated",
		readKey: async () => "deadline-key",
		requestTimeoutMs: 150,
	});
	return { client, requests };
}

test("own inbox wait deadlines renew with bounded delay without re-registering or outage logs", async (t) => {
	let polls = 0;
	const { client, requests } = await deadlineHttpFixture(t, ({ url, body }, response) => {
		if (url.pathname === "/v1/register")
			response.end(JSON.stringify({ ok: true, v: 2, data: descriptor }));
		else if (url.pathname === "/v1/inbox") {
			assert.equal(url.searchParams.get("wait"), "true");
			if (++polls === 9) response.end(JSON.stringify({ ok: true, v: 2, data: [claim] }));
		} else if (url.pathname === "/v1/inbox/ack") {
			assert.deepEqual(body, { ...tuple, job_id: claim.job_id });
			response.end(JSON.stringify({ ok: true, v: 2, data: claim.job_id }));
		} else if (url.pathname === "/v1/inbox/typing")
			response.end(JSON.stringify({ ok: true, v: 2, data: observedTyping() }));
		else if (url.pathname === "/v1/send")
			response.end(JSON.stringify({ ok: true, v: 2, data: { msg_id: body.msg_id } }));
		else assert.fail(`Unexpected request ${url.pathname}`);
	});
	const waits = [];
	const f = fixture({
		client,
		delay: async (ms) => {
			waits.push(ms);
			assert.equal(f.bridge.registered, true);
			assert.equal(f.trace.includes("send"), false);
			if (waits.length === 4)
				assert.equal(
					(await f.bridge.send({ to: "pij-peer", message: "still available" })).ok,
					true,
				);
		},
	});
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.deepEqual(waits, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
	assert.equal(polls, 9);
	assert.equal(requests.filter(({ url }) => url.pathname === "/v1/register").length, 1);
	assert.equal(requests.filter(({ url }) => url.pathname === "/v1/inbox/ack").length, 1);
	assert.equal(
		requests.every(({ authorization }) => authorization === "Bearer deadline-key"),
		true,
	);
	assert.equal(f.trace.filter((entry) => entry === "send").length, 1);
	assert.equal(
		f.reports.some(({ kind }) =>
			["reconnecting", "connection-ready", "receive-held", "consent-held"].includes(kind),
		),
		false,
	);
	assert.equal(f.trace.at(-1), "unsubscribe");
});

test("inbox wait renewal does not reset an existing outage episode", async (t) => {
	let polls = 0;
	const { client, requests } = await deadlineHttpFixture(t, ({ url }, response) => {
		if (url.pathname === "/v1/register")
			response.end(JSON.stringify({ ok: true, v: 2, data: descriptor }));
		else if (url.pathname === "/v1/inbox") {
			polls++;
			if (polls === 1 || polls === 3) {
				response.writeHead(401);
				response.end(JSON.stringify({ ok: false, v: 2, error: "unauthorized" }));
			} else if (polls === 4) response.end(JSON.stringify({ ok: true, v: 2, data: [claim] }));
		} else if (url.pathname === "/v1/inbox/typing")
			response.end(JSON.stringify({ ok: true, v: 2, data: observedTyping() }));
		else response.end(JSON.stringify({ ok: true, v: 2, data: claim.job_id }));
	});
	const waits = [];
	const f = fixture({
		client,
		delay: async (ms) => {
			waits.push(ms);
			assert.equal(f.reports.filter(({ kind }) => kind === "connection-ready").length, 0);
		},
	});
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.deepEqual(waits, [250, 500, 1000]);
	assert.equal(requests.filter(({ url }) => url.pathname === "/v1/register").length, 3);
	assert.equal(f.reports.filter(({ kind }) => kind === "reconnecting").length, 1);
	assert.equal(f.reports.filter(({ kind }) => kind === "connection-ready").length, 1);
});

test("R277-1: a refusal that arrives after the client's own timeout never reads as reconnected", async (t) => {
	let polls = 0;
	const { client } = await deadlineHttpFixture(t, ({ url }, response) => {
		if (url.pathname === "/v1/register")
			response.end(JSON.stringify({ ok: true, v: 2, data: descriptor }));
		else if (url.pathname === "/v1/inbox") {
			polls++;
			const refuse = () => {
				response.writeHead(401);
				response.end(JSON.stringify({ ok: false, v: 2, error: "unauthorized" }));
			};
			// The second refusal is slower than the client's 150 ms timeout.
			if (polls === 2) setTimeout(refuse, 300);
			else refuse();
		} else if (url.pathname === "/v1/inbox/typing")
			response.end(JSON.stringify({ ok: true, v: 2, data: observedTyping() }));
		else response.end(JSON.stringify({ ok: true, v: 2, data: claim.job_id }));
	});
	const { logs, report } = recordingReporter();
	const reports = [];
	const f = fixture({
		client,
		report: (event) => {
			reports.push(event);
			report(event);
		},
		delay: async () => {
			if (polls >= 3) f.bridge.stop();
		},
	});
	t.after(() => f.bridge.stop());
	await f.bridge.run();
	assert.equal(reports.filter(({ kind }) => kind === "connection-ready").length, 0);
	assert.equal(reports.filter(({ kind }) => kind === "reconnecting").length, 1);
	assert.equal(logs.length, 1, logs.join("\n"));
	assert.match(logs[0], /^\[pij native\] unavailable: reconnecting;/);
});

test("an idle seat's banner clears on the daemon's empty answer to its claim", async (t) => {
	let polls = 0;
	const { client, requests } = await deadlineHttpFixture(t, ({ url }, response) => {
		if (url.pathname === "/v1/register")
			response.end(JSON.stringify({ ok: true, v: 2, data: descriptor }));
		else if (url.pathname === "/v1/inbox") {
			polls++;
			if (polls === 1) {
				response.writeHead(401);
				response.end(JSON.stringify({ ok: false, v: 2, error: "unauthorized" }));
			} else {
				// The daemon answers an idle claim with an empty page (R277-1).
				response.end(JSON.stringify({ ok: true, v: 2, data: [] }));
			}
		} else if (url.pathname === "/v1/inbox/typing")
			response.end(JSON.stringify({ ok: true, v: 2, data: observedTyping() }));
		else response.end(JSON.stringify({ ok: true, v: 2, data: claim.job_id }));
	});
	const { logs, report } = recordingReporter();
	const reports = [];
	const f = fixture({
		client,
		report: (event) => {
			reports.push(event);
			report(event);
		},
		delay: async () => {
			if (polls >= 4) f.bridge.stop();
		},
	});
	t.after(() => f.bridge.stop());
	await f.bridge.run();
	assert.equal(requests.filter(({ url }) => url.pathname === "/v1/register").length, 2);
	assert.deepEqual(
		reports
			.map(({ kind }) => kind)
			.filter((kind) => kind === "reconnecting" || kind === "connection-ready"),
		["reconnecting", "connection-ready"],
	);
	assert.equal(logs.length, 2, logs.join("\n"));
	assert.match(logs[0], /^\[pij native\] unavailable: reconnecting;/);
	assert.equal(logs[1], "[pij native] reconnected");
});

test("HTTP non-wait deadlines, body stalls and connection failures remain retryable", async (t) => {
	let mode = "unanswered";
	const { client } = await deadlineHttpFixture(t, (_entry, response) => {
		if (mode === "disconnect") response.destroy();
		else if (mode === "body") {
			response.writeHead(200, { "Content-Type": "application/json" });
			response.write('{"ok":true,');
		}
	});
	for (const [path, body] of [
		["/v1/register", registration],
		["/v1/send", { to: "pij-peer", body: "test" }],
		["/v1/inbox/ack", { ...tuple, job_id: claim.job_id }],
		["/v1/seats/related?session=native-shell-137", undefined],
		["/v1/inbox?wait=false", undefined],
	])
		await assert.rejects(client.request(path, body), { retryable: true }, path);
	mode = "body";
	await assert.rejects(client.claimInbox(tuple), { retryable: true });
	mode = "disconnect";
	await assert.rejects(client.claimInbox(tuple), { retryable: true });
});

test("foreign TimeoutError remains retryable even after the own inbox deadline", async (t) => {
	const { client } = await deadlineHttpFixture(t, () => {});
	client.fetch = async (url, init) => {
		try {
			return await fetch(url, init);
		} catch {
			throw new DOMException("foreign fetch timeout", "TimeoutError");
		}
	};
	await assert.rejects(client.claimInbox(tuple), { retryable: true });
});

test("external inbox abort is cancellation even with a TimeoutError reason", async (t) => {
	const controller = new AbortController();
	const reason = new DOMException("external cancellation", "TimeoutError");
	const { client, requests } = await deadlineHttpFixture(t, () => controller.abort(reason));
	await assert.rejects(client.claimInbox(tuple, controller.signal), (error) => error === reason);
	assert.equal(requests.length, 1);
});

test("shutdown during inbox renewal delay does not claim or re-register", async (t) => {
	const { client, requests } = await deadlineHttpFixture(t, ({ url }, response) => {
		if (url.pathname === "/v1/register")
			response.end(JSON.stringify({ ok: true, v: 2, data: descriptor }));
	});
	const f = fixture({
		client,
		delay: async (_ms, signal) => {
			f.bridge.stop();
			signal.throwIfAborted();
		},
	});
	await f.bridge.run();
	assert.equal(requests.filter(({ url }) => url.pathname === "/v1/register").length, 1);
	assert.equal(requests.filter(({ url }) => url.pathname === "/v1/inbox").length, 1);
	assert.equal(requests.filter(({ url }) => url.pathname === "/v1/inbox/typing").length, 0);
	assert.equal(f.trace.includes("send"), false);
	assert.equal(
		f.reports.some(({ kind }) => ["reconnecting", "receive-held"].includes(kind)),
		false,
	);
	assert.equal(f.trace.at(-1), "unsubscribe");
});

test("accepted-but-unacked reconnect reclaims and acknowledges without second native send", async () => {
	const f = fixture({ delay: async () => undefined });
	const nativeSend = f.native.send;
	f.native.send = async (input) => {
		const nativeId = await nativeSend(input);
		nativeTerminal(f, nativeUser(f, nativeId));
		return nativeId;
	};
	const request = f.client.request;
	let acks = 0;
	let claims = 0;
	f.client.request = async (p, b, s) => {
		if (p.startsWith("/v1/inbox?") && claims++ < 2) return [claim];
		if (p === "/v1/inbox/ack" && acks++ === 0)
			throw Object.assign(new Error("HTTP503 daemon restarted"), { retryable: true });
		return request(p, b, s);
	};
	const run = f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.equal(f.trace.filter((x) => x === "send").length, 1);
	assert.equal(f.trace.filter((x) => x === "register").length, 2);
	assert.equal(f.trace.filter((x) => x === "identity").length, 1); // Recovered acceptance never authorizes another send.
	assert.ok(f.reports.some((e) => e.kind === "reconnecting"));
});

for (const hold of [null, { kind: "consent", reason: "human-consent" }]) {
	test(
		hold
			? "consent inbox holds back off with a ceiling rather than busy-loop"
			: "empty inbox waits back off with a ceiling rather than busy-loop",
		async () => {
			const waits = [];
			const f = fixture({
				delay: async (ms) => {
					waits.push(ms);
					if (waits.length === 8) f.bridge.stop();
				},
			});
			f.client.claimInbox = async () => ({ claims: [], hold });
			await f.bridge.run();
			assert.deepEqual(waits, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
			assert.equal(f.reports.filter((event) => event.kind === "consent-held").length, hold ? 8 : 0);
			assert.equal(f.trace.includes("send"), false);
			assert.equal(f.trace.includes("ack"), false);
		},
	);
}

test("user-driven native shutdown cancels the blocked inbox consumer", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	f.event({ type: "session.shutdown", data: {} });
	await run;
	assert.equal(f.bridge.controller.signal.aborted, true);
	assert.equal(f.trace.filter((x) => x === "unsubscribe").length, 1);
});

test("late stale claim after stop cannot reach native send", async () => {
	const f = fixture();
	const pending = deferred();
	const claimed = deferred();
	const request = f.client.request;
	f.client.request = (p, b, s) => {
		if (p.startsWith("/v1/inbox?")) {
			claimed.resolve();
			return pending.promise;
		}
		return request(p, b, s);
	};
	const run = f.bridge.run();
	await claimed.promise;
	f.bridge.stop();
	pending.resolve([claim]);
	await run;
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.includes("ack"), false);
});

test("native success without native message ID is not accepted", async () => {
	const f = fixture();
	f.native.send = async () => undefined;
	await f.bridge.run();
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.records.get(claim.message.msg_id).state, "pending");
	f.bridge.stop();
});

test("daemon stale-incarnation refusal holds without transport fallback", async () => {
	const f = fixture();
	const request = f.client.request;
	f.client.request = (p, b, s) => {
		if (p.startsWith("/v1/inbox?")) throw new Error("HTTP409 stale native incarnation");
		return request(p, b, s);
	};
	await f.bridge.run();
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.includes("ack"), false);
	assert.ok(f.reports.some((e) => e.kind === "receive-held" && e.diagnostic.includes("409")));
	f.bridge.stop();
});

test("HTTP skew and refused envelopes are never treated as successful claims", async () => {
	for (const response of [
		{ ok: true, v: 1, data: [] },
		{ ok: false, v: 2, error: { kind: "refused" } },
		{ ok: true, v: 2 },
	]) {
		const client = new DaemonClient({
			addr: "127.0.0.1:13700",
			stateDir: "/isolated",
			readKey: async () => "key",
			fetch: async () => new Response(JSON.stringify(response)),
		});
		await assert.rejects(client.claimInbox(tuple));
	}
});

for (const proof of [
	undefined,
	{ ...claim.native_consumer, native_session: "stale-session" },
	{ ...claim.native_consumer, pid: 999 },
	{ ...claim.native_consumer, proc_start: 1 },
]) {
	test(`native consumer proof rejects ${JSON.stringify(proof)} before injection and ack`, async () => {
		const f = fixture();
		const request = f.client.request;
		let claimed = false;
		f.client.request = (p, b, s) => {
			if (p.startsWith("/v1/inbox?")) {
				if (claimed) {
					f.bridge.stop();
					return [];
				}
				claimed = true;
				return [{ ...claim, native_consumer: proof }];
			}
			return request(p, b, s);
		};
		await f.bridge.run();
		assert.equal(f.trace.includes("send"), false);
		assert.equal(f.trace.includes("ack"), false);
		assert.ok(f.reports.some((e) => e.kind === "receive-held"));
		f.bridge.stop();
	});
}

test("spawned native rollover preserves correlation across extension reload", () => {
	const env = { PIJ_SESSION_ID: registration.id, PIJ_SPAWN_ID: "spawn-137" };
	const host = { ...descriptor.proc, pane: descriptor.pane };
	const predecessor = { ...descriptor, spawn_id: "spawn-137" };
	const next = chooseRegistration({
		sessionId: "next-native",
		host,
		folder: "/work",
		seats: [predecessor],
		env,
	});
	assert.equal(next.supersedes, predecessor.id);
	assert.equal(next.spawn_id, "spawn-137");
	const successor = { ...predecessor, id: next.id, session: "next-native" };
	const reloaded = chooseRegistration({
		sessionId: "next-native",
		host,
		folder: "/work",
		seats: [successor],
		env,
	});
	assert.equal(reloaded.id, successor.id);
	assert.equal(reloaded.supersedes, undefined);
});

test("outage emits one actionable reconnect diagnostic per failure episode", async () => {
	let attempts = 0;
	const f = fixture({
		delay: async () => {
			if (attempts >= 5) f.bridge.stop();
		},
	});
	f.client.request = async () => {
		attempts++;
		throw Object.assign(new Error("daemon.key absent: check PIJ_RS_STATE_DIR"), {
			retryable: true,
		});
	};
	await f.bridge.run();
	assert.equal(attempts, 5);
	assert.equal(f.reports.filter((e) => e.kind === "reconnecting").length, 1);
	assert.equal(f.trace.includes("send"), false);
});

test("consent hold release delivers the queued claim without a second message", async () => {
	let held = true;
	let waits = 0;
	const f = fixture({
		delay: async () => {
			waits++;
			held = false;
		},
	});
	const claimInbox = f.client.claimInbox.bind(f.client);
	f.client.claimInbox = (consumer, signal) =>
		held
			? { claims: [], hold: { kind: "consent", reason: "human-consent" } }
			: claimInbox(consumer, signal);
	const run = f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.equal(waits, 1);
	assert.ok(
		f.reports.some((event) => event.kind === "consent-held" && event.reason === "human-consent"),
	);
	assert.equal(f.trace.filter((x) => x === "send").length, 1);
});

function nativeUser(f, nativeId, id = `user-${nativeId}`, interactionId) {
	f.event({
		type: "user.message",
		id,
		parentId: "previous",
		data: { messageId: nativeId, turnId: `turn-${nativeId}`, interactionId },
	});
	return id;
}

function nativeTerminal(f, parentId, type = "session.idle", extra = {}) {
	f.event({ type, id: `terminal-${parentId}`, parentId, data: {}, ...extra });
}

/** Make the fixture's daemon report `steer`, and record each claim's `duringTurn`. */
function steering(f, steer, override) {
	const claims = [];
	const claimInbox = f.client.claimInbox.bind(f.client);
	f.client.claimInbox = async (consumer, signal, duringTurn = false) => {
		claims.push(duringTurn);
		const page = override?.(claims.length, duringTurn) ?? (await claimInbox(consumer, signal));
		return { steer, ...page };
	};
	return claims;
}

/** The running turn that the first delivery started ends. */
function endOwnedTurn(f) {
	const user = nativeUser(f, "native-message-137");
	f.event({
		type: "assistant.message",
		id: "assistant-current",
		parentId: user,
		data: { content: "done" },
	});
	f.endRun();
	nativeTerminal(f, "assistant-current");
}

test("C31: with steering on, the receiver claims into the turn its message started and still reports that turn once", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const claims = steering(f, true);
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	await flush();
	assert.deepEqual(claims, [false, true], "the second claim is made during the running turn");
	assert.equal(f.reports.filter((e) => e.kind === "native-completed").length, 0);
	endOwnedTurn(f);
	for (let i = 0; i < 5; i++) await flush();
	assert.equal(
		f.reports.filter((e) => e.kind === "native-completed").length,
		1,
		"the turn is reported while the receiver waits in its claim",
	);
	f.bridge.stop();
	await run;
});

test("C31: a turn-wait hold keeps the barrier: the receiver waits for that turn, then claims normally", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const reason = "turn-wait: mid-turn steering is off for this seat (pij steer on)";
	const claims = steering(f, true, (count, duringTurn) =>
		count === 2 && duringTurn ? { claims: [], hold: { kind: "turn-wait", reason } } : undefined,
	);
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	await flush();
	assert.deepEqual(claims, [false, true]);
	assert.ok(f.reports.some((e) => e.kind === "turn-wait" && e.reason === reason));
	await flush();
	assert.equal(claims.length, 2, "no claim while the turn runs");
	endOwnedTurn(f);
	for (let i = 0; i < 5; i++) await flush();
	assert.deepEqual(claims, [false, true, false], "after the turn ends, an ordinary claim");
	f.bridge.stop();
	await run;
});

/**
 * Steer `count` more messages into the turn the fixture's first message
 * starts: each later claim, made during that turn, returns the next one. Each
 * send gets its own native id and is consumed at once unless `consume` says
 * otherwise; acks echo their job id. Returns the run-state question counter.
 */
function steeredTurn(f, count, consume = () => true) {
	const messages = Array.from({ length: count }, (_, index) => ({
		...claim,
		job_id: claim.job_id + index + 1,
		message: { ...claim.message, msg_id: `steer-${index + 1}`, body: `steer ${index + 1}` },
	}));
	let next = 0;
	const claims = steering(f, true, (_count, duringTurn) =>
		duringTurn && next < messages.length ? { claims: [messages[next++]], hold: null } : undefined,
	);
	const request = f.client.request.bind(f.client);
	f.client.request = async (path, body, signal) => {
		if (path !== "/v1/inbox/ack") return request(path, body, signal);
		f.trace.push("ack");
		return body.job_id;
	};
	let sends = 0;
	f.native.send = async (input) => {
		f.trace.push("send");
		assert.equal(input.mode, "immediate");
		const nativeId = sends++ === 0 ? "native-message-137" : `native-steer-${sends}`;
		if (consume(sends, nativeId))
			f.history.push({
				type: "user.message",
				id: `user-${nativeId}-${sends}`,
				data: { messageId: nativeId },
			});
		return nativeId;
	};
	const asks = { processing: 0, queue: 0 };
	const { metadata, queue } = f.native.rpc;
	f.native.rpc.metadata = {
		isProcessing: async () => {
			asks.processing++;
			return metadata.isProcessing();
		},
	};
	f.native.rpc.queue = {
		pendingItems: async () => {
			asks.queue++;
			return queue.pendingItems();
		},
	};
	return { claims, asks, messages };
}

test("C31: many messages steered into one running turn share one turn watcher and are each reported once", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	const steers = 6;
	const { asks } = steeredTurn(f, steers);
	f.runState.processing = true;
	const run = f.bridge.run();
	for (let i = 0; i < 40; i++) await flush();
	assert.equal(f.trace.filter((x) => x === "ack").length, steers + 1, "every message acked");
	assert.equal(
		f.reports.filter((e) => e.kind === "completion-wait").length,
		1,
		"one turn watcher, not one per steered message",
	);
	const asked = asks.processing;
	for (let i = 0; i < 40; i++) await flush();
	assert.equal(asks.processing, asked, "no run-state questions while the turn runs untriggered");
	endOwnedTurn(f);
	for (let i = 0; i < 20; i++) await flush();
	const completed = f.reports.filter((e) => e.kind === "native-completed");
	assert.deepEqual(
		completed.map((e) => e.msgId).sort(),
		[claim.message.msg_id, ...Array.from({ length: steers }, (_, i) => `steer-${i + 1}`)].sort(),
		"each message reported once",
	);
	assert.ok(asks.processing - asked <= 2, `one question for the turn's end, not ${steers + 1}`);
	f.bridge.stop();
	await run;
});

test("C31: a steer cleared by a root abort before consumption is resent once, and receiving resumes", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	// The steer (second send) is accepted but never consumed; its resend is.
	const { claims, messages } = steeredTurn(f, 2, (send) => send !== 2);
	f.runState.processing = true;
	const run = f.bridge.run();
	for (let i = 0; i < 20; i++) await flush();
	assert.equal(f.trace.filter((x) => x === "send").length, 2, "the steer was accepted");
	assert.equal(f.trace.filter((x) => x === "ack").length, 1, "only the first is acked so far");
	f.runState.steeringMessages = ["[pij from pending steer"];
	await flush();
	// Copilot aborts the run: the steer is cleared from its queue, and the only
	// end is the root abort (no turn_end, no idle).
	f.runState.steeringMessages = [];
	f.endRun({ type: "abort", id: "root-abort", data: { reason: "user_initiated" } });
	for (let i = 0; i < 40; i++) await flush();
	const sends = f.trace.filter((x) => x === "send").length;
	assert.equal(sends, 4, "steer 1 resent exactly once, then steer 2 delivered");
	assert.equal(
		f.reports.filter((e) => e.kind === "native-requeued" && e.msgId === messages[0].message.msg_id)
			.length,
		1,
	);
	assert.equal(f.trace.filter((x) => x === "ack").length, 3, "no loss and no duplicate ack");
	assert.ok(claims.length >= 3, "receiving resumed after the recovery");
	f.bridge.stop();
	await run;
});

for (const type of ["session.idle", "session.error"]) {
	test(`native-event diagnostics report the completion's pre-state for a healthy ${type}`, async (t) => {
		const f = fixture();
		const run = f.bridge.run();
		t.after(async () => {
			f.bridge.stop();
			await run;
		});
		await f.accepted.promise;
		const root = nativeUser(f, "native-message-137", "diagnostic-user", "diagnostic-interaction");
		f.event({
			type: "assistant.message",
			id: "diagnostic-assistant",
			parentId: root,
			data: { interactionId: "diagnostic-interaction", content: "private model text" },
		});
		nativeTerminal(f, "diagnostic-assistant", type);
		const events = f.reports.filter((event) => event.kind === "native-event");
		assert.equal(events.length, 3);
		assert.deepEqual(events[2], {
			kind: "native-event",
			seat: registration.id,
			nativeSession: registration.harness_session,
			type,
			eventId: "terminal-diagnostic-assistant",
			nativeMessageId: null,
			parentId: "diagnostic-assistant",
			agentId: null,
			interactionId: null,
			completionNativeId: "native-message-137",
			completionLive: true,
			consumed: true,
			// The trigger only asks; completion follows the run-state answer.
			terminal: null,
			grade: "native-event-not-pij-ack",
		});
		assert.equal(events[0].interactionId, "diagnostic-interaction");
		assert.equal(events[1].consumed, true);
		await flush();
		assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 1);
		assert.equal(f.trace.filter((event) => event === "claim").length, 2);
	});
}

test("native-event diagnostics report an idle during a running turn without declaring a stall", async (t) => {
	const f = fixture();
	const run = f.bridge.run();
	t.after(async () => {
		f.bridge.stop();
		await run;
	});
	await f.accepted.promise;
	f.runState.processing = true;
	const root = nativeUser(f, "native-message-137", "diagnostic-user", "owned-interaction");
	nativeTerminal(f, "missing-parent", "session.idle", {
		data: { interactionId: "foreign-interaction" },
	});
	const idle = f.reports.filter((event) => event.kind === "native-event").at(-1);
	assert.deepEqual(idle, {
		kind: "native-event",
		seat: registration.id,
		nativeSession: registration.harness_session,
		type: "session.idle",
		eventId: "terminal-missing-parent",
		nativeMessageId: null,
		parentId: "missing-parent",
		agentId: null,
		interactionId: "foreign-interaction",
		completionNativeId: "native-message-137",
		completionLive: true,
		consumed: true,
		terminal: null,
		grade: "native-event-not-pij-ack",
	});
	nativeTerminal(f, root, "session.idle", { agentId: "subagent" });
	const subagent = f.reports.filter((event) => event.kind === "native-event").at(-1);
	assert.equal(subagent.agentId, "subagent");
	assert.equal(subagent.terminal, null);
	await flush();
	assert.equal(f.reports.filter((event) => event.kind === "native-event").length, 3);
	assert.equal(
		f.reports.some((event) =>
			["native-completed", "receive-held", "reconnecting"].includes(event.kind),
		),
		false,
	);
	assert.equal(f.trace.filter((event) => event === "claim").length, 1);
	assert.equal((await f.bridge.send({ to: "pij-peer", message: "still working" })).ok, true);
});

test("native-event diagnostics expose only scalar IDs and never callback or buffered bodies", async (t) => {
	const f = fixture();
	const sending = deferred();
	f.native.send = () => {
		sending.resolve();
		return new Promise(() => {});
	};
	const run = f.bridge.run();
	t.after(async () => {
		f.bridge.stop();
		await run;
	});
	// Before there is a completion, absent metadata is explicit rather than fabricated.
	f.event({ type: "session.idle", id: "before-send", data: {} });
	const before = f.reports.find((event) => event.kind === "native-event");
	assert.equal(before.completionNativeId, null);
	assert.equal(before.completionLive, false);
	assert.equal(before.consumed, false);
	assert.equal(before.terminal, null);
	await sending.promise;
	const secret = "NEVER_LOG_BODY_ARGS_OR_CREDENTIALS";
	for (const type of ["user.message", "assistant.message", "session.idle", "session.error"]) {
		f.event({
			type,
			id: `event-${type}`,
			parentId: "previous",
			agentId: "subagent",
			prompt: secret,
			credentials: secret,
			data: {
				messageId: "unbound-native",
				interactionId: "unbound-interaction",
				content: secret,
				body: secret,
				arguments: { key: secret },
				token: secret,
			},
		});
	}
	// Neither malformed ID objects nor unlogged callback types may leak arbitrary payloads.
	const malformed = { key: secret };
	f.event({
		type: "assistant.message",
		id: malformed,
		parentId: malformed,
		agentId: malformed,
		data: { messageId: malformed, interactionId: malformed },
	});
	f.event({ type: "assistant.message_delta", id: "delta", data: { content: secret } });
	f.event({ type: "tool.execution_complete", id: "tool", data: { arguments: secret } });
	const events = f.reports.filter((event) => event.kind === "native-event");
	assert.equal(events.length, 6);
	assert.equal(JSON.stringify(events).includes(secret), false);
	for (const event of events.slice(1)) {
		assert.equal(event.completionNativeId, null);
		assert.equal(event.completionLive, true);
		assert.equal(event.consumed, false);
		assert.equal(event.terminal, null);
		assert.deepEqual(
			Object.keys(event).sort(),
			[
				"kind",
				"seat",
				"nativeSession",
				"type",
				"eventId",
				"nativeMessageId",
				"parentId",
				"agentId",
				"interactionId",
				"completionNativeId",
				"completionLive",
				"consumed",
				"terminal",
				"grade",
			].sort(),
		);
	}
	for (const key of ["eventId", "nativeMessageId", "parentId", "agentId", "interactionId"])
		assert.equal(events.at(-1)[key], null);
	assert.equal(f.trace.includes("ack"), false);
});

test("post-ack barrier blocks next claim until current native completion, not outgoing", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	assert.equal(f.trace.includes("ack"), true);
	assert.equal(
		(await f.bridge.send({ to: "pij-peer", message: "explicit while working" })).ok,
		true,
	);
	nativeTerminal(f, "old-turn");
	const user = nativeUser(f, "native-message-137");
	nativeTerminal(f, "old-turn");
	nativeTerminal(f, user, "session.idle", { agentId: "subagent" });
	f.event({
		type: "assistant.message",
		id: "assistant-current",
		parentId: user,
		data: { content: "not idle" },
	});
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	f.endRun();
	nativeTerminal(f, "assistant-current");
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	f.bridge.stop();
	await run;
});

for (const type of ["session.idle", "session.error"]) {
	test(`post-ack barrier retains ${type} before native send resolves`, async (t) => {
		const f = fixture();
		t.after(() => f.bridge.stop());
		const sending = deferred();
		const acceptance = deferred();
		f.native.send = () => {
			f.trace.push("send");
			const user = nativeUser(f, "early-native");
			nativeTerminal(f, user, type);
			sending.resolve();
			return acceptance.promise;
		};
		const run = f.bridge.run();
		await sending.promise;
		assert.equal(f.trace.includes("ack"), false);
		acceptance.resolve("early-native");
		await f.accepted.promise;
		await flush();
		assert.equal(f.trace.filter((x) => x === "claim").length, 2);
		assert.ok(f.reports.some((e) => e.kind === "native-completed" && e.type === type));
		f.bridge.stop();
		await run;
	});
}

test("post-ack barrier captures idle during acknowledgement but cannot overtake ack", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const acknowledging = deferred();
	const ack = deferred();
	const request = f.client.request;
	f.client.request = (p, b, s) => {
		if (p === "/v1/inbox/ack") {
			acknowledging.resolve();
			return ack.promise;
		}
		return request(p, b, s);
	};
	const run = f.bridge.run();
	await acknowledging.promise;
	nativeTerminal(f, nativeUser(f, "native-message-137"));
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	ack.resolve(claim.job_id);
	await f.accepted.promise;
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	f.bridge.stop();
	await run;
});

test("post-ack barrier cannot release a later send from earlier generation events", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const request = f.client.request;
	let claims = 0;
	let sends = 0;
	f.client.request = (p, b, s) => {
		if (p.startsWith("/v1/inbox?") && ++claims <= 2)
			return [{ ...claim, job_id: claims, message: { ...claim.message, msg_id: `pij-${claims}` } }];
		if (p === "/v1/inbox/ack") return b.job_id;
		if (p.startsWith("/v1/inbox?"))
			return new Promise((resolve) =>
				s.addEventListener("abort", () => resolve([]), { once: true }),
			);
		return request(p, b, s);
	};
	f.native.send = async () => {
		const nativeId = `native-${++sends}`;
		f.history.push({
			type: "user.message",
			id: `user-${nativeId}`,
			data: { messageId: nativeId, interactionId: `interaction-${sends}` },
		});
		return nativeId;
	};
	const run = f.bridge.run();
	await f.accepted.promise;
	nativeTerminal(f, nativeUser(f, "native-1", "user-native-1", "interaction-1"));
	await flush();
	assert.equal(sends, 2);
	assert.equal(claims, 2);
	// The second message's run is in flight while the first one's stragglers arrive.
	f.runState.processing = true;
	const currentUser = nativeUser(f, "native-2", "user-native-2", "interaction-2");
	nativeTerminal(f, "user-native-1");
	f.event({
		type: "user.message",
		id: "user-native-1",
		parentId: currentUser,
		data: { messageId: "native-1", interactionId: "interaction-1" },
	});
	nativeTerminal(f, "user-native-1");
	f.event({
		type: "assistant.message",
		id: "old-interaction",
		parentId: "omitted-old-parent",
		data: { interactionId: "interaction-1", turnId: "0" },
	});
	nativeTerminal(f, "old-interaction");
	await flush();
	assert.equal(claims, 2);
	f.event({
		type: "assistant.message",
		id: "current-interaction",
		parentId: "omitted-current-parent",
		data: { interactionId: "interaction-2", turnId: "0" },
	});
	f.endRun();
	nativeTerminal(f, "current-interaction");
	await flush();
	assert.equal(claims, 3);
	f.bridge.stop();
	await run;
});

test("post-ack barrier completes the owned final turn before a following foreground user", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	const user = nativeUser(f, "native-message-137", "owned-user", "owned-interaction");
	f.event({ type: "assistant.message", id: "owned-answer", parentId: user, data: {} });
	f.event({ type: "assistant.turn_end", id: "owned-end", parentId: "owned-answer", data: {} });
	f.event({
		type: "user.message",
		id: "next-user",
		parentId: "owned-end",
		data: { messageId: "next-native", interactionId: "next-interaction" },
	});
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	assert.equal(
		f.reports.filter((event) => event.kind === "native-completed" && event.eventId === "owned-end")
			.length,
		1,
	);
	nativeTerminal(f, "next-user");
	await flush();
	assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 1);
	f.bridge.stop();
	await run;
});

/**
 * Plan 169 R3: the live root stream of a recorded `hydrafusion-max` cascade
 * (Copilot 1.0.97-1, ids shortened). Phase output streams as ephemeral,
 * uncommitted root messages; the persisted-only `session.usage_record` never
 * reaches the live stream, so parents named `gap-*` are never observed; the
 * repair phase and its commit carry a new interactionId.
 */
function hydraFusionCascade(f, { user = "fused-user" } = {}) {
	const fusion = (extra = {}) => ({ fusionId: "fusion-1", pattern: "cascade", ...extra });
	const phaseMessage = (id, parentId, interactionId, tools) =>
		f.event({
			type: "assistant.message",
			id,
			parentId,
			ephemeral: true,
			data: {
				interactionId,
				toolRequests: Array.from({ length: tools }, (_, i) => ({ toolCallId: `${id}-${i}` })),
				fusion: fusion({ phaseKind: "primary" }),
			},
		});
	const before = () => {
		f.event({ type: "session.fusion_route_started", id: "route", ephemeral: true, data: {} });
		f.event({ type: "session.fusion_resolved", id: "resolved", parentId: "route", data: fusion() });
		nativeUser(f, "native-message-137", user, "primary-interaction");
		phaseMessage("primary-tools", "gap-1", "primary-interaction", 1);
		phaseMessage("primary-draft", "gap-2", "primary-interaction", 0);
		f.event({
			type: "assistant.fusion_phase_completed",
			id: "primary-done",
			parentId: "gap-3",
			data: fusion({ phaseKind: "primary", conversationScope: "root" }),
		});
		f.event({
			type: "assistant.fusion_phase_completed",
			id: "judge-done",
			parentId: "gap-4",
			data: fusion({ phaseKind: "judge", conversationScope: "review", verdict: "reject" }),
		});
		phaseMessage("repair-tools", "gap-5", "repair-interaction", 1);
		phaseMessage("repair-draft", "gap-6", "repair-interaction", 0);
	};
	const commit = () => {
		f.event({
			type: "assistant.fusion_phase_completed",
			id: "repair-done",
			parentId: "gap-7",
			data: fusion({ phaseKind: "repair", conversationScope: "root" }),
		});
		f.event({
			type: "session.fusion_commit_started",
			id: "commit",
			parentId: "repair-done",
			data: fusion(),
		});
		f.event({
			type: "assistant.turn_start",
			id: "commit-start-1",
			parentId: "commit",
			data: { interactionId: "repair-interaction" },
		});
		f.event({
			type: "assistant.message",
			id: "commit-tools",
			parentId: "commit-start-1",
			data: {
				interactionId: "repair-interaction",
				toolRequests: [{ toolCallId: "commit-tool" }],
				fusion: fusion({ commitId: "fusion-1:commit" }),
			},
		});
		f.event({
			type: "tool.execution_complete",
			id: "commit-tool-done",
			parentId: "commit-tools",
			data: { interactionId: "repair-interaction" },
		});
		f.event({
			type: "assistant.turn_end",
			id: "commit-end-1",
			parentId: "commit-tool-done",
			data: {},
		});
		f.event({
			type: "assistant.turn_start",
			id: "commit-start-2",
			parentId: "commit-end-1",
			data: { interactionId: "repair-interaction" },
		});
		f.event({
			type: "assistant.message",
			id: "commit-final",
			parentId: "commit-start-2",
			data: {
				interactionId: "repair-interaction",
				toolRequests: [],
				fusion: fusion({ commitId: "fusion-1:commit" }),
			},
		});
		f.event({ type: "assistant.turn_end", id: "commit-end-2", parentId: "commit-final", data: {} });
		f.event({
			type: "session.fusion_completed",
			id: "fusion-done",
			parentId: "checkpoint",
			data: fusion({ commitId: "fusion-1:commit", outcome: "completed" }),
		});
		// Copilot stops processing only after the fused run's last event (canary 2026-10-13).
		f.endRun({ type: "session.idle", id: "idle", parentId: "gap-8", ephemeral: true, data: {} });
	};
	return { before, commit };
}

test("hydrafusion cascade: the committed repair turn completes owned work, never a phase", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	const cascade = hydraFusionCascade(f);
	cascade.before();
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1, "no completion between phases");
	cascade.commit();
	await flush();
	assert.equal(
		f.trace.filter((x) => x === "claim").length,
		2,
		"the next message waits only for the run to end",
	);
	assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 1);
	f.bridge.stop();
	await run;
});

test("hydrafusion: uncommitted phase output never ends the turn", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	hydraFusionCascade(f).before();
	f.event({ type: "assistant.turn_end", id: "phase-end", parentId: "primary-draft", data: {} });
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 0);
	f.bridge.stop();
	await run;
});

test("hydrafusion: another fusion's completion never completes owned work", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	hydraFusionCascade(f).before();
	f.event({
		type: "session.fusion_completed",
		id: "other-done",
		data: { fusionId: "fusion-other", outcome: "completed" },
	});
	f.event({
		type: "session.fusion_completed",
		id: "sub-done",
		agentId: "sub-agent",
		data: { fusionId: "fusion-1", outcome: "completed" },
	});
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	f.bridge.stop();
	await run;
});

/**
 * #46 review: an owned fused turn that stops before any commit. The terminal's
 * parent is a persisted-only event; an ephemeral idle is never readable from
 * history, so a later backfill of that parent cannot replay it.
 */
for (const [terminal, data] of [
	["session.idle", { aborted: true }],
	["abort", { reason: "user_initiated" }],
	["session.error", { errorType: "model_call" }],
]) {
	test(`hydrafusion: ${terminal} ends an owned fused turn across a parent gap`, async (t) => {
		const f = fixture();
		t.after(() => f.bridge.stop());
		const run = f.bridge.run();
		await f.accepted.promise;
		hydraFusionCascade(f).before();
		f.event({
			type: terminal,
			id: "terminal-with-gap",
			parentId: "persisted-only-checkpoint",
			ephemeral: terminal === "session.idle",
			data,
		});
		await flush();
		f.history.push({
			type: "session.usage_checkpoint",
			id: "persisted-only-checkpoint",
			parentId: "repair-draft",
			data: {},
		});
		for (let attempt = 0; attempt < 4; attempt++) await f.bridge.readEvents(f.bridge.completion);
		assert.deepEqual(
			f.reports.filter((event) => event.kind === "native-completed").map((event) => event.type),
			[terminal],
		);
		assert.equal(f.trace.filter((x) => x === "claim").length, 2);
		f.bridge.stop();
		await run;
	});
}

test("hydrafusion: idle before the owned prompt, or from a sub-agent, never ends it", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	// A previous fused turn routed and completed before this prompt was dequeued.
	f.event({ type: "session.fusion_resolved", id: "old-resolved", data: { fusionId: "fusion-0" } });
	f.event({ type: "session.fusion_completed", id: "old-done", data: { fusionId: "fusion-0" } });
	f.event({ type: "session.idle", id: "old-idle", parentId: "old-gap", data: {} });
	nativeUser(f, "native-message-137", "plain-user", "plain-interaction");
	f.event({ type: "session.idle", id: "sub-idle", parentId: "gap", agentId: "sub", data: {} });
	f.event({ type: "session.idle", id: "gap-idle", parentId: "unrelated-gap", data: {} });
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 0);
	f.bridge.stop();
	await run;
});

// #46 review r2: a history page requested before the owned prompt resolves after
// its live callbacks and replays the previous turn's terminal first.
for (const type of ["abort", "session.error"]) {
	test(`hydrafusion: a late history page's prior ${type} never ends the live fused turn`, async (t) => {
		const f = fixture();
		t.after(() => f.bridge.stop());
		const page = deferred();
		const read = f.native.rpc.eventLog.read;
		f.native.send = async () => {
			f.trace.push("send");
			return "native-message-137";
		};
		f.native.rpc.eventLog.read = async (request) =>
			request.direction === "backward" || !f.trace.includes("send") ? read(request) : page.promise;
		const run = f.bridge.run();
		await flush();
		const resolved = {
			type: "session.fusion_resolved",
			id: "current-resolved",
			data: { fusionId: "current-fusion" },
		};
		const user = {
			type: "user.message",
			id: "current-user",
			data: { messageId: "native-message-137", interactionId: "current-interaction" },
		};
		f.event(resolved);
		f.event(user);
		await f.accepted.promise;
		f.runState.processing = true;
		page.resolve({
			events: [
				{ type, id: "previous-terminal", parentId: "previous-user", data: {} },
				resolved,
				user,
			],
			cursor: "3",
			hasMore: false,
			cursorStatus: "ok",
		});
		await flush();
		await flush();
		assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 0);
		assert.equal(f.trace.filter((x) => x === "claim").length, 1);
		f.bridge.stop();
		await run;
	});
}

test("hydrafusion: a durable abort after the owned prompt in history ends the turn across a gap", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	hydraFusionCascade(f).before();
	// Seen only through history, after the prompt the send recorded there.
	f.history.push({ type: "abort", id: "durable-abort", parentId: "persisted-only", data: {} });
	for (let attempt = 0; attempt < 4; attempt++) await f.bridge.readEvents(f.bridge.completion);
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "native-completed").map((event) => event.eventId),
		["durable-abort"],
	);
	f.bridge.stop();
	await run;
});

// #46 review r2: a routed fusion id lives for one turn. An earlier fusion that
// stopped at abort/idle, or a late history page's old route, must not lend its
// id to the next plain (failed-route fallback) prompt.
for (const stop of ["abort", "session.idle", "session.error"]) {
	test(`hydrafusion: a fusion stopped by ${stop} never lends its id to the next plain prompt`, async (t) => {
		const f = fixture();
		t.after(() => f.bridge.stop());
		const run = f.bridge.run();
		await f.accepted.promise;
		f.runState.processing = true;
		f.event({ type: "session.fusion_resolved", id: "prior-resolved", data: { fusionId: "prior" } });
		f.event({ type: stop, id: "prior-stop", parentId: "prior-gap", data: {} });
		f.event({ type: "session.fusion_route_failed", id: "route-failed", data: {} });
		nativeUser(f, "native-message-137", "plain-user", "plain-interaction");
		f.event({ type: "session.idle", id: "unrelated-idle", parentId: "foreign", data: {} });
		await flush();
		assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 0);
		f.bridge.stop();
		await run;
	});
}

test("hydrafusion: a late history page's old route is never adopted by a live plain prompt", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	f.history.push({
		type: "session.fusion_resolved",
		id: "old-resolved",
		data: { fusionId: "old" },
	});
	await f.bridge.readEvents(f.bridge.completion);
	nativeUser(f, "native-message-137", "plain-user", "plain-interaction");
	f.event({ type: "session.idle", id: "unrelated-idle", parentId: "foreign", data: {} });
	await flush();
	assert.equal(f.reports.filter((event) => event.kind === "native-completed").length, 0);
	f.bridge.stop();
	await run;
});
// #46 review r3 (pij-psychiatric-chameleon): the channels race, so neither may
// decide alone which turn an event belongs to.
test("hydrafusion: a prompt seen only in history still owns the live fused output and idle", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	f.native.send = async () => {
		f.trace.push("send");
		f.history.push(
			{ type: "session.fusion_resolved", id: "history-route", data: { fusionId: "current" } },
			{
				type: "user.message",
				id: "history-user",
				data: { messageId: "native-message-137", interactionId: "current-interaction" },
			},
		);
		return "native-message-137";
	};
	const run = f.bridge.run();
	await f.accepted.promise;
	f.event({
		type: "assistant.message",
		id: "live-phase",
		parentId: "usage-gap",
		ephemeral: true,
		data: {
			interactionId: "current-interaction",
			toolRequests: [],
			fusion: { fusionId: "current" },
		},
	});
	f.event({ type: "session.idle", id: "live-idle", parentId: "gap", ephemeral: true, data: {} });
	for (let i = 0; i < 4; i++) await f.bridge.readEvents(f.bridge.completion);
	await flush();
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "native-completed").map((event) => event.eventId),
		["live-idle"],
	);
	f.bridge.stop();
	await run;
});

test("hydrafusion: a bounded history window's fused output orders its abort after a live prompt", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	f.native.send = async () => {
		f.trace.push("send");
		return "native-message-137";
	};
	const run = f.bridge.run();
	await flush();
	f.event({ type: "session.fusion_resolved", id: "live-route", data: { fusionId: "current" } });
	nativeUser(f, "native-message-137", "live-user", "current-interaction");
	await f.accepted.promise;
	// The prompt itself is outside the backward window.
	const window = [
		{
			type: "assistant.message",
			id: "history-phase",
			parentId: "usage-gap",
			data: {
				interactionId: "current-interaction",
				toolRequests: [],
				fusion: { fusionId: "current" },
			},
		},
		{ type: "abort", id: "history-abort", parentId: "another-gap", data: {} },
	];
	f.native.rpc.eventLog.tail = async () => ({ cursor: "after-abort" });
	const read = f.native.rpc.eventLog.read;
	f.native.rpc.eventLog.read = async (request) =>
		request.direction === "backward"
			? { events: window, cursor: "before-window", cursorStatus: "ok", hasMore: true }
			: read(request);
	// The bounded window has no anchor, so the probe still reports its gap; the
	// abort it delivered is enough to ask, and the run has ended.
	await f.bridge.probeReceiver(f.bridge.completion).catch((error) => {
		assert.equal(error.holdKind, "receiver-gap");
	});
	await flush();
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "native-completed").map((event) => event.eventId),
		["history-abort"],
	);
	f.bridge.stop();
	await run;
});

test("hydrafusion: a route seen only in history is adopted when the live prompt is replayed there", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	f.native.send = async () => {
		f.trace.push("send");
		return "native-message-137";
	};
	const run = f.bridge.run();
	await flush();
	f.history.push({
		type: "session.fusion_resolved",
		id: "history-route",
		data: { fusionId: "current" },
	});
	await f.bridge.readEvents(f.bridge.completion);
	const user = {
		type: "user.message",
		id: "same-user",
		data: { messageId: "native-message-137", interactionId: "primary-interaction" },
	};
	f.event(user);
	await f.accepted.promise;
	f.history.push(user);
	await f.bridge.readEvents(f.bridge.completion);
	// The repair commit changes interaction and follows a persisted-only parent.
	f.event({
		type: "assistant.message",
		id: "repair-commit",
		parentId: "repair-gap",
		data: {
			interactionId: "repair-interaction",
			toolRequests: [],
			fusion: { fusionId: "current", commitId: "current:commit" },
		},
	});
	f.event({ type: "assistant.turn_end", id: "repair-end", parentId: "repair-commit", data: {} });
	await flush();
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "native-completed").map((event) => event.eventId),
		["repair-end"],
	);
	f.bridge.stop();
	await run;
});

test("hydrafusion: a failed route's concrete fallback completes by the ordinary rule", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.event({ type: "session.fusion_route_started", id: "routing", data: {} });
	f.event({
		type: "session.fusion_route_failed",
		id: "routing-failed",
		data: { fallbackModel: "m" },
	});
	nativeUser(f, "native-message-137", "fallback-user", "fallback-interaction");
	f.event({
		type: "assistant.message",
		id: "fallback-final",
		parentId: "missing",
		data: { interactionId: "fallback-interaction", toolRequests: [] },
	});
	f.event({ type: "assistant.turn_end", id: "fallback-end", parentId: "fallback-final", data: {} });
	await flush();
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "native-completed").map((event) => event.eventId),
		["fallback-end"],
	);
	f.bridge.stop();
	await run;
});

test("hydrafusion: a critique (draft, critic, revision) waits for the revision's commit", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	f.runState.processing = true;
	const fusion = (extra = {}) => ({ fusionId: "critique", ...extra });
	f.event({
		type: "session.fusion_resolved",
		id: "resolved",
		data: fusion({ pattern: "critique" }),
	});
	nativeUser(f, "native-message-137", "critique-user", "draft-interaction");
	for (const [kind, scope] of [
		["draft", "root"],
		["critic", "review"],
		["revision", "root"],
	]) {
		f.event({
			type: "assistant.message",
			id: `${kind}-message`,
			parentId: "gap",
			ephemeral: true,
			data: {
				interactionId: `${kind}-interaction`,
				toolRequests: [],
				fusion: fusion({ phaseKind: kind, conversationScope: scope }),
			},
		});
		f.event({
			type: "assistant.turn_end",
			id: `${kind}-end`,
			parentId: `${kind}-message`,
			data: {},
		});
	}
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	f.event({
		type: "assistant.message",
		id: "revision-commit",
		parentId: "gap",
		data: {
			interactionId: "revision-interaction",
			toolRequests: [],
			fusion: fusion({ commitId: "critique:commit" }),
		},
	});
	f.endRun();
	f.event({
		type: "assistant.turn_end",
		id: "revision-commit-end",
		parentId: "revision-commit",
		data: {},
	});
	await flush();
	assert.deepEqual(
		f.reports.filter((event) => event.kind === "native-completed").map((event) => event.eventId),
		["revision-commit-end"],
	);
	f.bridge.stop();
	await run;
});

/**
 * #46: recorded turn shapes (ids shortened, `g*` parents are persisted-only
 * events never seen live), each with `end`, the event at which Copilot stops
 * processing. The run-state oracle answers `processing` from the latest event
 * that has occurred, the way `metadata.isProcessing()` reflects the runtime.
 */
const PERMUTATION_TURNS = (() => {
	const fused = (extra = {}) => ({ fusionId: "F", ...extra });
	const prompt = {
		type: "user.message",
		id: "P",
		data: { messageId: "native-1", interactionId: "I" },
	};
	const route = { type: "session.fusion_resolved", id: "R", data: fused() };
	const phase = (id, parentId, interactionId) => ({
		type: "assistant.message",
		id,
		parentId,
		ephemeral: true,
		data: { interactionId, toolRequests: [], fusion: fused() },
	});
	const commit = (interactionId) => ({
		type: "assistant.message",
		id: "C",
		parentId: "g-commit",
		data: { interactionId, toolRequests: [], fusion: fused({ commitId: "F:commit" }) },
	});
	const commitEnd = { type: "assistant.turn_end", id: "CE", parentId: "C", data: {} };
	const completed = {
		type: "session.fusion_completed",
		id: "FC",
		parentId: "g-done",
		data: fused(),
	};
	return {
		single: {
			events: [route, prompt, phase("PH", "g1", "I"), commit("I"), commitEnd, completed],
			end: "FC",
		},
		"cascade with repair": {
			events: [
				route,
				prompt,
				phase("PH1", "g1", "I"),
				phase("PH2", "g2", "J"),
				commit("J"),
				commitEnd,
				completed,
			],
			end: "FC",
		},
		"abort behind a missing parent": {
			events: [
				route,
				prompt,
				phase("PH", "g1", "I"),
				{ type: "assistant.turn_end", id: "PE", parentId: "PH", data: {} },
				{ type: "abort", id: "A", parentId: "g2", data: { reason: "user_initiated" } },
			],
			end: "A",
		},
		"route_failed fallback": {
			events: [
				{ type: "session.fusion_route_started", id: "RS", ephemeral: true, data: {} },
				{ type: "session.fusion_route_failed", id: "RF", data: {} },
				prompt,
				{
					type: "assistant.message",
					id: "M",
					parentId: "g1",
					data: { interactionId: "I", toolRequests: [] },
				},
				{ type: "assistant.turn_end", id: "T", parentId: "M", data: {} },
				{ type: "session.idle", id: "IDLE", parentId: "T", ephemeral: true, data: {} },
			],
			end: "IDLE",
		},
		"prior turn's fusion and abort": {
			events: [
				{ type: "session.fusion_resolved", id: "R0", data: { fusionId: "F0" } },
				{ type: "abort", id: "A0", parentId: "g0", data: { reason: "user_initiated" } },
				route,
				prompt,
				commit("J"),
				commitEnd,
				completed,
			],
			end: "FC",
		},
		"plain turn": {
			events: [
				prompt,
				{ type: "assistant.turn_start", id: "TS", parentId: "P", data: { interactionId: "I" } },
				{
					type: "assistant.message",
					id: "M",
					parentId: "TS",
					data: { interactionId: "I", toolRequests: [] },
				},
				{ type: "assistant.turn_end", id: "T", parentId: "M", data: {} },
				{ type: "session.idle", id: "IDLE", parentId: "T", ephemeral: true, data: {} },
			],
			end: "IDLE",
		},
		// The owned plain prompt never ends on its own; a later unrelated fused turn
		// runs, and the session only stops processing at that turn's idle.
		"unfinished plain prompt, then a later unrelated fusion": {
			events: [
				prompt,
				{ type: "session.fusion_resolved", id: "XR", data: { fusionId: "X" } },
				{ type: "user.message", id: "XU", data: { messageId: "other", interactionId: "K" } },
				{
					type: "assistant.message",
					id: "XPH",
					parentId: "gx1",
					data: { interactionId: "K", toolRequests: [], fusion: { fusionId: "X" } },
				},
				{
					type: "assistant.message",
					id: "XC",
					parentId: "gx2",
					data: {
						interactionId: "K",
						toolRequests: [],
						fusion: { fusionId: "X", commitId: "X:commit" },
					},
				},
				{ type: "session.fusion_completed", id: "XFC", parentId: "gx3", data: { fusionId: "X" } },
				{ type: "session.idle", id: "XIDLE", parentId: "gx4", ephemeral: true, data: {} },
			],
			end: "XIDLE",
		},
		// The owned fused turn never ends on its own; a later plain turn runs, and
		// the session only stops processing at that turn's idle.
		"unfinished fusion, then a later plain turn": {
			events: [
				route,
				prompt,
				phase("PH", "g1", "I"),
				{ type: "user.message", id: "XU", data: { messageId: "other", interactionId: "K" } },
				{
					type: "assistant.message",
					id: "XM",
					parentId: "XU",
					data: { interactionId: "K", toolRequests: [] },
				},
				{ type: "assistant.turn_end", id: "XT", parentId: "XM", data: {} },
				{ type: "session.idle", id: "XIDLE", parentId: "gx4", ephemeral: true, data: {} },
			],
			end: "XIDLE",
		},
	};
})();

/**
 * Every split of `count` events across live, history or both, in every
 * interleaving that keeps each channel's order. `visit(path)` gets
 * `[index, live]` deliveries.
 */
function forEachDelivery(count, visit) {
	for (let code = 0; code < 3 ** count; code++) {
		const live = [];
		const history = [];
		let rest = code;
		for (let i = 0; i < count; i++) {
			const split = rest % 3;
			rest = (rest - split) / 3;
			if (split !== 1) live.push(i);
			if (split !== 0) history.push(i);
		}
		const path = [];
		const walk = (a, b) => {
			if (a === live.length && b === history.length) return visit(path);
			if (a < live.length) {
				path.push([live[a], true]);
				walk(a + 1, b);
				path.pop();
			}
			if (b < history.length) {
				path.push([history[b], false]);
				walk(a, b + 1);
				path.pop();
			}
		};
		walk(0, 0);
	}
}

// Safety: never complete while the run is processing. Liveness: complete once
// it is not, after a trigger or the bounded re-ask. Any split, any interleaving,
// duplicates included: which channel delivered what no longer decides anything.
for (const [name, { events, end }] of Object.entries(PERMUTATION_TURNS)) {
	test(`run-state permutations: ${name} completes only after its run stops processing`, () => {
		const endIndex = events.findIndex((event) => event.id === end);
		const failures = [];
		forEachDelivery(events.length, (path) => {
			const completion = new NativeCompletion({ msg_id: "pij-1", from: "pij-peer" }, "0");
			completion.bind("native-1");
			let occurred = -1;
			const ask = (now) => {
				if (completion.needsAsk(now))
					completion.settle(
						{ processing: occurred < endIndex, items: [], steeringMessages: [] },
						now,
					);
			};
			const trace = () => path.map(([i, live]) => `${live ? "L" : "H"}:${events[i].id}`).join(" ");
			for (const [step, [index]] of path.entries()) {
				occurred = Math.max(occurred, index);
				completion.observe(events[index]);
				ask(step);
				if (completion.terminal && occurred < endIndex) {
					failures.push(`completed while processing: ${trace()}`);
					return;
				}
			}
			// No further trigger: the bounded re-ask still finds the ended run.
			ask(Number.MAX_SAFE_INTEGER);
			if (!completion.terminal) failures.push(`never ended: ${trace()}`);
		});
		assert.deepEqual(failures.slice(0, 5), []);
	});
}

test("post-ack barrier keeps accepted duplicate pending without completion evidence", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	f.records.set(claim.message.msg_id, {
		state: "accepted",
		message: claim.message,
		nativeId: "previous-native",
	});
	f.history.push({
		type: "user.message",
		id: "recovered-user",
		data: { messageId: "previous-native" },
	});
	const run = f.bridge.run();
	await f.accepted.promise;
	await flush();
	assert.equal(f.trace.includes("ack"), true);
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	assert.ok(f.reports.some((e) => e.kind === "completion-wait"));
	assert.equal(
		f.reports.some((e) => e.kind === "native-completed"),
		false,
	);
	assert.equal((await f.bridge.send({ to: "pij-peer", message: "receive is waiting" })).ok, true);
	f.bridge.stop();
	await run;
	assert.equal(f.trace.filter((x) => x === "unsubscribe").length, 1);
});

test("post-ack barrier survives failed ack before reclaiming accepted duplicate", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	const request = f.client.request;
	let claims = 0;
	let acks = 0;
	f.client.request = (p, b, s) => {
		if (p.startsWith("/v1/inbox?")) {
			claims++;
			return [claim];
		}
		if (p === "/v1/inbox/ack" && acks++ === 0)
			throw Object.assign(new Error("lost ack response"), { retryable: true });
		if (p === "/v1/inbox/ack" && acks > 2) f.bridge.stop();
		return request(p, b, s);
	};
	const run = f.bridge.run();
	await flush();
	assert.equal(claims, 1);
	assert.equal(acks, 1);
	nativeTerminal(f, nativeUser(f, "native-message-137"));
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.equal(claims, 2);
	assert.equal(f.trace.filter((x) => x === "send").length, 1);
	assert.equal(f.reports.filter((e) => e.kind === "native-completed").length, 1);
});

test("post-ack barrier shutdown disposes subscription and ignores late completion", async () => {
	const f = fixture();
	const run = f.bridge.run();
	await f.accepted.promise;
	await flush();
	f.event({ type: "session.shutdown", data: {} });
	await run;
	nativeTerminal(f, nativeUser(f, "native-message-137"));
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 1);
	assert.equal(f.trace.filter((x) => x === "unsubscribe").length, 1);
	assert.equal(
		f.reports.some((e) => e.kind === "native-completed"),
		false,
	);
});

test("post-ack barrier follows real native PoC ancestry with sibling ephemeral idles", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	// Native PoC target-events.jsonl:36-54, supplied by PM. Opaque IDs remapped;
	// only the terminal's ancestor chain and sibling assistant.idle retained, no bodies.
	const events = [
		{
			type: "user.message",
			id: "poc-36",
			parentId: "prior-context",
			data: { messageId: "native-poc-second", turnId: "0" },
		},
		{ type: "system.message", id: "poc-37", parentId: "poc-36", data: {} },
		{ type: "assistant.turn_start", id: "poc-39", parentId: "poc-37", data: { turnId: "0" } },
		{ type: "assistant.message", id: "poc-48", parentId: "poc-39", data: {} },
		{ type: "assistant.turn_end", id: "poc-51", parentId: "poc-48", data: { turnId: "0" } },
		{ type: "assistant.idle", id: "poc-53", parentId: "poc-51", ephemeral: true, data: {} },
		{ type: "session.idle", id: "poc-54", parentId: "poc-51", ephemeral: true, data: {} },
	];
	f.native.send = async () => "native-poc-second";
	const run = f.bridge.run();
	await flush();
	f.event(events[0]);
	await f.accepted.promise;
	for (const event of events.slice(1, -1)) f.event(event);
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	f.event(events.at(-1));
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	assert.ok(f.reports.some((e) => e.kind === "native-completed" && e.eventId === "poc-51"));
	f.bridge.stop();
	await run;
});

test("post-ack interaction anchor repairs the direct product permission gap without inferring idle", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const run = f.bridge.run();
	await f.accepted.promise;
	// PM pm-native-product-recipient.jsonl seq6-44, opaque IDs remapped.
	// permission.requested is absent; external_tool.requested IS visible to the product.
	nativeUser(f, "native-message-137", "product-6", "product-interaction");
	const events = [
		{ type: "system.message", id: "product-7", parentId: "product-6", data: {} },
		{
			type: "assistant.turn_start",
			id: "product-9",
			parentId: "product-7",
			data: { interactionId: "product-interaction", turnId: "0" },
		},
		{
			type: "assistant.message",
			id: "product-18",
			parentId: "product-9",
			data: {
				interactionId: "product-interaction",
				toolRequests: [{ toolCallId: "product-tool" }],
			},
		},
		{ type: "tool.execution_start", id: "product-19", parentId: "product-18", data: {} },
		{ type: "permission.completed", id: "product-20", parentId: "omitted-permission", data: {} },
		{ type: "external_tool.requested", id: "product-21", parentId: "product-20", data: {} },
		{ type: "external_tool.completed", id: "product-22", parentId: "product-21", data: {} },
		{
			type: "tool.execution_complete",
			id: "product-24",
			parentId: "product-22",
			data: { interactionId: "product-interaction", turnId: "0" },
		},
		{ type: "assistant.turn_end", id: "product-27", parentId: "product-24", data: { turnId: "0" } },
		{
			type: "assistant.turn_start",
			id: "product-29",
			parentId: "product-27",
			data: { interactionId: "product-interaction", turnId: "1" },
		},
		{
			type: "assistant.message",
			id: "product-38",
			parentId: "product-29",
			data: { interactionId: "product-interaction" },
		},
		{ type: "assistant.turn_end", id: "product-41", parentId: "product-38", data: { turnId: "1" } },
		{ type: "assistant.idle", id: "product-43", parentId: "product-41", ephemeral: true, data: {} },
	];
	// The run spans both turns; Copilot stops processing at the second turn's end.
	f.runState.processing = true;
	for (const event of events) {
		if (event.id === "product-41") f.runState.processing = false;
		f.event(event);
	}
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	assert.equal(f.trace.filter((x) => x === "ack").length, 1);
	assert.equal(
		(await f.bridge.send({ to: "pij-peer", message: "explicit while waiting" })).ok,
		true,
	);
	f.event({
		type: "session.idle",
		id: "product-44",
		parentId: "product-41",
		ephemeral: true,
		data: { mode: "interactive" },
	});
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	// Completed once, when the run ended, never at the later session.idle.
	const completed = f.reports.filter((e) => e.kind === "native-completed");
	assert.equal(completed.length, 1);
	assert.notEqual(completed[0].eventId, "product-44");
	f.bridge.stop();
	await run;
});

test("post-ack interaction anchor retains correlation before send acceptance", async (t) => {
	const f = fixture();
	t.after(() => f.bridge.stop());
	const sending = deferred();
	const acceptance = deferred();
	f.native.send = () => {
		nativeUser(f, "early-native", "early-user", "early-interaction");
		f.event({
			type: "tool.execution_complete",
			id: "early-tool",
			parentId: "omitted-permission",
			data: { interactionId: "early-interaction" },
		});
		nativeTerminal(f, "early-tool");
		sending.resolve();
		return acceptance.promise;
	};
	const run = f.bridge.run();
	await sending.promise;
	assert.equal(f.trace.includes("ack"), false);
	acceptance.resolve("early-native");
	await f.accepted.promise;
	await flush();
	assert.equal(f.trace.filter((x) => x === "claim").length, 2);
	assert.equal(f.reports.filter((e) => e.kind === "native-completed").length, 1);
	f.bridge.stop();
	await run;
});

test("claim page preserves typed target and transient hold metadata without changing request data", async () => {
	const target =
		"native-target-session:original-native; resume that native session or use a new seat and intentionally reissue the message";
	for (const [meta, hold] of [
		[undefined, null],
		[null, null],
		["observation-only note", null],
		...["native-pane-changed", "human-consent"].map((reason) => [
			`native-consumer-held:${reason}`,
			{ kind: "consent", reason },
		]),
		[`native-consumer-held:${target}`, { kind: "native-target", reason: target }],
		// Plan 214 (C31): steering off answers a claim during a turn with turn-wait.
		[
			"native-consumer-held:turn-wait: mid-turn steering is off for this seat (pij steer on)",
			{
				kind: "turn-wait",
				reason: "turn-wait: mid-turn steering is off for this seat (pij steer on)",
			},
		],
	]) {
		const client = new DaemonClient({
			addr: "127.0.0.1:13700",
			stateDir: "/isolated",
			readKey: async () => "key",
			fetch: async () =>
				new Response(JSON.stringify({ ok: true, command: "pij inbox", v: 2, data: [], meta })),
		});
		assert.deepEqual(await client.claimInbox(tuple), { claims: [], steer: false, hold });
		assert.deepEqual(await client.request("/v1/seats"), []);
	}
	// The seat's switch rides the claim's details; a claim during a turn says so.
	const urls = [];
	const steering = new DaemonClient({
		addr: "127.0.0.1:13700",
		stateDir: "/isolated",
		readKey: async () => "key",
		fetch: async (url) => {
			urls.push(String(url));
			return new Response(
				JSON.stringify({ ok: true, v: 2, data: [], details: { mid_turn_steer: true } }),
			);
		},
	});
	assert.deepEqual(await steering.claimInbox(tuple, undefined, true), {
		claims: [],
		steer: true,
		hold: null,
	});
	assert.match(urls[0], /[?&]during_turn=true(&|$)/);
	await steering.claimInbox(tuple);
	assert.doesNotMatch(urls[1], /during_turn/);
});

test("malformed claim hold metadata is not silently downgraded to an empty inbox", async () => {
	const client = new DaemonClient({
		addr: "127.0.0.1:13700",
		stateDir: "/isolated",
		readKey: async () => "key",
		fetch: async () =>
			new Response(
				JSON.stringify({
					ok: true,
					v: 2,
					data: [],
					meta: { reason: "native-target-session:original-native" },
				}),
			),
	});
	await assert.rejects(client.claimInbox(tuple), /Malformed native inbox hold metadata/);
});

test("only the exact native-unavailable inbox refusal is retryable", async () => {
	const inbox = `/v1/inbox?${new URLSearchParams(tuple)}`;
	const typing = `/v1/inbox/typing?${new URLSearchParams(tuple)}`;
	for (const [label, path, status, envelope, expected] of [
		["claim", inbox, 400, unavailableRefusal, true],
		["ack", "/v1/inbox/ack", 400, unavailableRefusal, true],
		["typing snapshot", typing, 400, unavailableRefusal, true],
		[
			"typing foreign refusal",
			typing,
			400,
			{ ...unavailableRefusal, meta: "native incarnation mismatch" },
			false,
		],
		[
			"typing wrong command",
			typing,
			400,
			{ ...unavailableRefusal, command: "pij register" },
			false,
		],
		["typing wrong version", typing, 400, { ...unavailableRefusal, v: 1 }, false],
		["unrelated endpoint", "/v1/register", 400, unavailableRefusal, false],
		["different status", inbox, 409, unavailableRefusal, false],
		["skew", inbox, 400, { ...unavailableRefusal, v: 1 }, false],
		["wrong category", inbox, 400, { ...unavailableRefusal, error: "adapter" }, false],
		["wrong command", inbox, 400, { ...unavailableRefusal, command: "pij register" }, false],
		["not refusal", inbox, 400, { ...unavailableRefusal, ok: true }, false],
		["missing category", inbox, 400, { ...unavailableRefusal, error: undefined }, false],
		[
			"wrong adapter",
			inbox,
			400,
			{
				...unavailableRefusal,
				meta: unavailableRefusal.meta.replace("daemon/native-inbox", "unrelated"),
			},
			false,
		],
		[
			"stale tuple",
			inbox,
			400,
			{
				...unavailableRefusal,
				meta: "daemon/native-inbox: native incarnation mismatch: native_session, pid and proc_start must match the current Copilot seat",
			},
			false,
		],
		[
			"missing or non-Copilot shared legacy diagnostic",
			inbox,
			400,
			{
				...unavailableRefusal,
				meta: "daemon/native-inbox: native incarnation no longer belongs to a current Copilot seat",
			},
			false,
		],
		[
			"quoted marker",
			inbox,
			400,
			{ ...unavailableRefusal, meta: `stale tuple; previously ${unavailableRefusal.meta}` },
			false,
		],
		[
			"malformed metadata",
			inbox,
			400,
			{ ...unavailableRefusal, meta: { reason: unavailableRefusal.meta } },
			false,
		],
	]) {
		const client = new DaemonClient({
			addr: "127.0.0.1:13700",
			stateDir: "/isolated",
			readKey: async () => "fixture-key",
			fetch: async () => new Response(JSON.stringify(envelope), { status }),
		});
		await assert.rejects(client.request(path), (error) => {
			assert.equal(error.retryable, expected, label);
			return true;
		});
	}
});

test("native-unavailable retries re-register with bounded backoff and stop cleanly", async () => {
	let registrations = 0;
	let claims = 0;
	const waits = [];
	const client = new DaemonClient({
		addr: "127.0.0.1:13700",
		stateDir: "/isolated",
		readKey: async () => "fixture-key",
		fetch: async (url) => {
			if (new URL(url).pathname === "/v1/register") {
				registrations++;
				return new Response(JSON.stringify({ ok: true, v: 2, data: descriptor }));
			}
			assert.equal(new URL(url).pathname, "/v1/inbox");
			claims++;
			return new Response(JSON.stringify(unavailableRefusal), { status: 400 });
		},
	});
	const f = fixture({
		client,
		delay: async (ms) => {
			waits.push(ms);
			if (waits.length === 8) f.bridge.stop();
		},
	});
	await f.bridge.run();
	assert.deepEqual(waits, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
	assert.equal(registrations, 8);
	assert.equal(claims, 8);
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.reports.filter((event) => event.kind === "reconnecting").length, 1);
	assert.equal(f.trace.at(-1), "unsubscribe");
});

for (const compatibility of [undefined, true]) {
	test(`self-reported Hold with a valid native tuple delivers once without a status veto (compatibility=${compatibility})`, async (t) => {
		const snapshot = {
			state: "unavailable",
			native_consumer: claim.native_consumer,
			typing_grace_ms: 60000,
			observed_at_ms: 100000,
			reason: "native-typing-sensor-unavailable",
			...(compatibility === undefined ? {} : { semantic_hold: compatibility }),
		};
		const { client, requests } = await deadlineHttpFixture(t, ({ url, body }, response) => {
			let data;
			if (url.pathname === "/v1/register") data = { ...descriptor, semantic_state: "hold" };
			else if (url.pathname === "/v1/inbox") data = [claim];
			else if (url.pathname === "/v1/inbox/typing") data = snapshot;
			else if (url.pathname === "/v1/inbox/ack") {
				assert.deepEqual(body, { ...tuple, job_id: claim.job_id });
				data = claim.job_id;
			} else assert.fail(`Unexpected native request ${url.pathname}`);
			response.end(JSON.stringify({ ok: true, v: 2, data }));
		});
		const f = fixture({ client });
		t.after(() => f.bridge.stop());
		const run = f.bridge.run();
		await Promise.race([f.accepted.promise, run]);
		f.bridge.stop();
		await run;
		assert.equal(f.trace.filter((step) => step === "send").length, 1);
		assert.equal(requests.filter(({ url }) => url.pathname === "/v1/inbox/ack").length, 1);
		assert.equal(f.records.get(claim.message.msg_id)?.state, "accepted");
		assert.equal(
			f.reports.some(({ kind }) => ["consent-held", "receive-held"].includes(kind)),
			false,
		);
		assert.equal(
			requests.some(({ url }) => ["/v1/hold", "/v1/release"].includes(url.pathname)),
			false,
		);
	});
}

test("native identity preflight binds exact tuple and current bearer key over real HTTP", async (t) => {
	let snapshot = observedTyping({ retry_after_ms: 60000 });
	const { client, requests } = await deadlineHttpFixture(t, (_entry, response) => {
		response.end(JSON.stringify({ ok: true, command: "pij inbox", v: 2, data: snapshot }));
	});
	assert.deepEqual(await client.nativeSnapshot(tuple), snapshot);
	client.readKey = async () => "rotated-native-key";
	snapshot = unavailableTyping();
	assert.deepEqual(await client.nativeSnapshot(tuple), snapshot);
	assert.deepEqual(
		requests.map(({ authorization }) => authorization),
		["Bearer deadline-key", "Bearer rotated-native-key"],
	);
	for (const request of requests) {
		assert.equal(request.method, "GET");
		assert.equal(request.url.pathname, "/v1/inbox/typing");
		assert.deepEqual(
			[...request.url.searchParams].sort(),
			Object.entries(tuple)
				.map(([key, value]) => [key, String(value)])
				.sort(),
		);
		assert.equal(request.body, undefined);
	}
});

test("native identity preflight rejects missing or mismatched proof over HTTP", async (t) => {
	let snapshot;
	const { client } = await deadlineHttpFixture(t, (_entry, response) => {
		response.end(JSON.stringify({ ok: true, command: "pij inbox", v: 2, data: snapshot }));
	});
	for (const invalid of [
		null,
		[],
		observedTyping({ native_consumer: undefined }),
		observedTyping({ native_consumer: { ...claim.native_consumer, native_session: "other" } }),
		observedTyping({ native_consumer: { ...claim.native_consumer, pid: 138 } }),
		observedTyping({ native_consumer: { ...claim.native_consumer, proc_start: 1 } }),
		observedTyping({ native_consumer: { ...claim.native_consumer, pid: "137" } }),
	]) {
		snapshot = invalid;
		await assert.rejects(client.nativeSnapshot(tuple), { retryable: false });
	}
});

test("native identity preflight ignores informational typing metadata", async (t) => {
	let snapshot;
	const { client } = await deadlineHttpFixture(t, (_entry, response) => {
		response.end(JSON.stringify({ ok: true, command: "pij inbox", v: 2, data: snapshot }));
	});
	for (const observation of [
		observedTyping({ retry_after_ms: 60000 }),
		unavailableTyping(),
		observedTyping({
			state: "unknown",
			typing_grace_ms: -1,
			observed_at_ms: null,
			retry_after_ms: "busy",
			source: "pane-output",
		}),
		{ native_consumer: claim.native_consumer },
	]) {
		snapshot = observation;
		assert.deepEqual(await client.nativeSnapshot(tuple), snapshot);
	}
});

test("new native send waits for incarnation verification before creating durable intent", async (t) => {
	const snapshot = deferred();
	const f = fixture();
	t.after(() => f.bridge.stop());
	let reads = 0;
	f.client.nativeSnapshot = (consumer, signal) => {
		reads++;
		assert.deepEqual(consumer, tuple);
		assert.equal(signal.aborted, false);
		return snapshot.promise;
	};
	const run = f.bridge.run();
	await flush();
	assert.equal(reads, 1);
	assert.equal(f.trace.filter((step) => step === "claim").length, 1);
	assert.equal(f.records.size, 0);
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.includes("ack"), false);
	snapshot.resolve(unavailableTyping());
	await f.accepted.promise;
	f.bridge.stop();
	await run;
	assert.equal(f.trace.filter((step) => step === "send").length, 1);
});

// Native session sends do not touch the composer, so typing never defers delivery.
for (const [label, snapshot] of [
	["recent human typing", observedTyping({ retry_after_ms: 60000 })],
	["unavailable typing sensor", unavailableTyping()],
]) {
	test(`native delivery proceeds during ${label} without submitting the human draft`, async (t) => {
		const draft = "UNSUBMITTED human draft 日本語  ";
		const composer = Object.freeze({ text: draft });
		const f = fixture({ delay: async () => f.bridge.stop() });
		t.after(() => f.bridge.stop());
		f.client.nativeSnapshot = async () => snapshot;
		const send = f.native.send;
		f.native.send = async (input) => {
			assert.deepEqual(input, {
				prompt: `[pij from ${JSON.stringify(claim.message.from)}; msg_id=${JSON.stringify(claim.message.msg_id)}]\n${claim.message.body}`,
				mode: "immediate",
			});
			assert.equal(input.prompt.includes(draft), false);
			assert.equal(composer.text, draft);
			return send(input);
		};
		const run = f.bridge.run();
		await flush();
		assert.equal(f.trace.filter((step) => step === "send").length, 1);
		assert.equal(f.trace.includes("ack"), true);
		assert.equal(f.trace.includes("hold"), false);
		assert.equal(f.trace.includes("release"), false);
		assert.equal(composer.text, draft);
		assert.equal(
			f.reports.some(({ kind }) =>
				["consent-held", "typing-sensor-wait", "receive-held"].includes(kind),
			),
			false,
		);
		f.bridge.stop();
		await run;
	});
}

// Plan 137: removing typing checks does not authorize another native target or bypass consent.
for (const hold of [
	{ kind: "consent", reason: "human-consent" },
	{ kind: "native-target", reason: "native-target-session:original-native" },
]) {
	test(`native delivery retains ${hold.reason} while the human is typing`, async (t) => {
		const f = fixture({ delay: async () => f.bridge.stop() });
		t.after(() => f.bridge.stop());
		f.client.nativeSnapshot = async () => observedTyping({ retry_after_ms: 60000 });
		f.client.claimInbox = async () => ({ claims: [], hold });
		await f.bridge.run();
		assert.equal(f.trace.includes("send"), false);
		assert.equal(f.trace.includes("ack"), false);
		assert.equal(f.trace.includes("release"), false);
		assert.equal(f.records.size, 0);
		assert.ok(
			f.reports.some((event) =>
				hold.kind === "native-target"
					? event.kind === "receive-held" && event.holdKind === "native-target"
					: event.kind === "consent-held" && event.reason === hold.reason,
			),
		);
	});
}

test("shutdown during native preflight cancels old-context work without intent send or ACK", async (t) => {
	const blocked = deferred();
	let observedSignal;
	const f = fixture();
	t.after(() => f.bridge.stop());
	f.client.nativeSnapshot = (_consumer, signal) => {
		observedSignal = signal;
		return blocked.promise;
	};
	const run = f.bridge.run();
	await flush();
	assert.ok(observedSignal);
	assert.equal(f.trace.includes("send"), false);
	f.event({ type: "session.shutdown", data: {} });
	assert.equal(observedSignal.aborted, true);
	await run;
	blocked.resolve(observedTyping());
	await flush();
	assert.equal(f.records.size, 0);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.trace.filter((step) => step === "claim").length, 1);
	assert.equal(f.trace.filter((step) => step === "unsubscribe").length, 1);
});

test("native identity HTTP wait is externally abortable and its deadline is not inbox renewal", async (t) => {
	const controller = new AbortController();
	const reason = new DOMException("Native consumer stopped", "AbortError");
	const { client, requests } = await deadlineHttpFixture(t, () => controller.abort(reason));
	await assert.rejects(
		client.nativeSnapshot(tuple, controller.signal),
		(error) => error === reason,
	);
	assert.equal(requests.length, 1);
	const stalled = await deadlineHttpFixture(t, () => undefined);
	await assert.rejects(stalled.client.nativeSnapshot(tuple), { retryable: true });
});

for (const snapshot of [
	observedTyping({ native_consumer: undefined }),
	unavailableTyping({ native_consumer: { ...claim.native_consumer, pid: 138 } }),
]) {
	test("invalid native proof holds receiving without hiding outgoing", async (t) => {
		const { client, requests } = await deadlineHttpFixture(t, ({ url, body }, response) => {
			let data;
			if (url.pathname === "/v1/register") data = descriptor;
			else if (url.pathname === "/v1/inbox") data = [claim];
			else if (url.pathname === "/v1/inbox/typing") data = snapshot;
			else if (url.pathname === "/v1/send") data = { msg_id: body.msg_id };
			else assert.fail(`Unexpected held-native request ${url.pathname}`);
			response.end(JSON.stringify({ ok: true, v: 2, data }));
		});
		const f = fixture({ client });
		t.after(() => f.bridge.stop());
		await f.bridge.run();
		assert.equal(f.records.size, 0);
		assert.equal(f.trace.includes("send"), false);
		assert.equal(
			requests.some(({ url }) => url.pathname === "/v1/inbox/ack"),
			false,
		);
		assert.ok(f.reports.some(({ kind }) => kind === "receive-held"));
		assert.equal(
			(await f.bridge.send({ to: "pij-peer", message: "outgoing while held" })).ok,
			true,
		);
	});
}

test("incremental history: expired cursor cannot acknowledge or retry from fallback events", async (t) => {
	const f = discardedQueueFixture();
	t.after(() => f.bridge.stop());
	const request = f.client.request;
	f.client.request = async (...args) => {
		const result = await request(...args);
		if (args[0] === "/v1/inbox/ack") f.bridge.stop();
		return result;
	};
	const read = f.native.rpc.eventLog.read;
	f.native.rpc.eventLog.read = async (input) =>
		input.direction === "backward"
			? read(input)
			: {
					events: [
						{ type: "session.idle", id: "fallback-boundary", data: {} },
						{ type: "user.message", id: "fallback-user", data: { messageId: "queued-native-1" } },
					],
					cursor: "rebased",
					hasMore: false,
					cursorStatus: "expired",
				};
	await f.bridge.run();
	assert.equal(f.state.sends, 1);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.trace.includes("retry-intent"), false);
	assert.ok(f.reports.some(({ kind }) => kind === "receive-held"));
	f.bridge.stop();
});

test("incremental history: accepted recovery spans pages without skipping consumption ancestry", async (t) => {
	const f = fixture({ delay: () => flush() });
	t.after(() => f.bridge.stop());
	f.records.set(claim.message.msg_id, {
		state: "accepted",
		message: claim.message,
		nativeId: "paged-native",
	});
	f.history.push(
		...Array.from({ length: 127 }, (_, i) => ({
			type: "session.idle",
			id: `historic-boundary-${i}`,
			data: {},
		})),
		{ type: "user.message", id: "paged-user", data: { messageId: "paged-native" } },
		{ type: "assistant.message", id: "paged-answer", parentId: "paged-user", data: {} },
		{ type: "assistant.turn_end", id: "paged-end", parentId: "paged-answer", data: {} },
	);
	const run = f.bridge.run();
	await f.accepted.promise;
	for (let i = 0; i < 10 && !f.reports.some(({ kind }) => kind === "native-completed"); i++)
		await flush();
	assert.equal(f.trace.includes("send"), false);
	assert.equal(f.trace.filter((entry) => entry === "ack").length, 1);
	assert.equal(f.trace.filter((entry) => entry === "claim").length, 2);
	assert.ok(
		f.reports.some(({ kind, eventId }) => kind === "native-completed" && eventId === "paged-end"),
	);
	f.bridge.stop();
	await run;
});

async function receiverLeaseScenario(t, replies) {
	const waits = [];
	let attempts = 0;
	const f = fixture({
		async heartbeatDelay(ms, signal) {
			waits.push(ms);
			await flush();
			if (waits.length === replies.length) f.bridge.stop();
			signal.throwIfAborted();
		},
	});
	t.after(() => f.bridge.stop());
	const request = f.client.request;
	f.client.request = async (path, body, signal) => {
		if (path !== "/v1/inbox/heartbeat") return request(path, body, signal);
		const reply = replies[attempts++];
		if (reply instanceof Error) throw reply;
		return reply;
	};
	await f.bridge.keepReceiverAlive();
	return {
		attempts,
		waits,
		registrations: f.trace.filter((entry) => entry === "register").length,
		unavailable: f.reports.filter(({ kind }) => kind === "receiver-lease-unavailable"),
	};
}

for (const [name, change] of [
	["non-live state", { state: "expired" }],
	["malformed lease duration", { lease_ms: "60000" }],
	["malformed renewal delay", { renew_after_ms: "20000" }],
	["renewal at lease expiry", { renew_after_ms: 60000 }],
]) {
	test(`receiver lease: ${name} enters failure backoff instead of renewing`, async (t) => {
		const result = await receiverLeaseScenario(t, [
			{ state: "live", lease_ms: 60000, renew_after_ms: 20000, ...change },
		]);
		assert.equal(result.attempts, 1);
		assert.deepEqual(result.waits, [250]);
		assert.equal(result.unavailable.length, 1);
	});
}

test("receiver lease: repeated failures emit one unavailable episode", async (t) => {
	const result = await receiverLeaseScenario(t, [
		new Error("connection refused"),
		new Error("request timed out"),
		new Error("connection reset"),
	]);
	assert.equal(result.attempts, 3);
	assert.equal(result.unavailable.length, 1);
});

test("receiver lease: failed renewals back off exponentially with a ceiling", async (t) => {
	const result = await receiverLeaseScenario(
		t,
		Array.from({ length: 8 }, () => new Error("connection refused")),
	);
	assert.equal(result.attempts, 8);
	assert.deepEqual(result.waits, [250, 500, 1000, 2000, 4000, 5000, 5000, 5000]);
});

test("receiver lease: recovery resets backoff and allows a new failure episode", async (t) => {
	const lease = { state: "live", lease_ms: 60000, renew_after_ms: 20000 };
	const result = await receiverLeaseScenario(t, [
		new Error("connection refused"),
		new Error("connection refused"),
		lease,
		new Error("connection reset"),
		new Error("connection reset"),
		lease,
	]);
	assert.equal(result.attempts, 6);
	assert.deepEqual(result.waits, [250, 500, 20000, 250, 500, 20000]);
	assert.equal(result.unavailable.length, 2);
	assert.equal(result.registrations, 4, "every failed renewal re-registers before the next");
});

test("receiver lease: a stale answer re-registers and resumes renewal instead of holding", async (t) => {
	const lease = { state: "live", lease_ms: 60000, renew_after_ms: 20000 };
	const result = await receiverLeaseScenario(t, [
		{ state: "stale", reason: "native-receiver-stale", lease_ms: 60000, renew_after_ms: 20000 },
		lease,
	]);
	assert.equal(result.attempts, 2);
	assert.deepEqual(result.waits, [250, 20000]);
	assert.equal(result.registrations, 1);
	assert.equal(result.unavailable.length, 1);
});

test("receiver lease: stop ignores a late renewal response without rescheduling", async (t) => {
	const response = deferred();
	const waits = [];
	const f = fixture({
		async heartbeatDelay(ms, signal) {
			waits.push(ms);
			signal.throwIfAborted();
		},
	});
	t.after(() => f.bridge.stop());
	f.client.request = () => response.promise;
	const heartbeat = f.bridge.keepReceiverAlive();
	f.bridge.stop();
	response.resolve({ state: "live", lease_ms: 60000, renew_after_ms: 20000 });
	await heartbeat;
	assert.deepEqual(waits, []);
	assert.equal(f.reports.filter(({ kind }) => kind === "receiver-lease-unavailable").length, 0);
});

test("receiver lease: receive-held tears down renewal before a late timer fires", async (t) => {
	const tick = deferred();
	let heartbeatSignal;
	let renewals = 0;
	const f = fixture({
		async heartbeatDelay(_ms, signal) {
			heartbeatSignal = signal;
			await tick.promise;
		},
	});
	t.after(() => {
		f.bridge.stop();
		tick.resolve();
	});
	const request = f.client.request;
	f.client.request = (path, body, signal) => {
		if (path === "/v1/inbox/heartbeat" && ++renewals > 1) f.bridge.stop();
		return request(path, body, signal);
	};
	const read = f.native.rpc.eventLog.read;
	f.native.rpc.eventLog.read = async (input) =>
		input.direction === "backward"
			? read(input)
			: {
					events: [
						{ type: "user.message", id: "stale-user", data: { messageId: "native-message-137" } },
					],
					cursor: "expired",
					hasMore: false,
					cursorStatus: "expired",
				};
	await f.bridge.run();
	const abortedAtHold = heartbeatSignal?.aborted;
	tick.resolve();
	await f.bridge.heartbeat;
	assert.equal(abortedAtHold, true);
	assert.equal(renewals, 1);
	assert.equal(f.reports.filter(({ kind }) => kind === "receive-held").length, 1);
	assert.equal(f.trace.filter((entry) => entry === "send").length, 1);
	assert.equal(f.trace.includes("ack"), false);
	assert.equal(f.trace.includes("retry-intent"), false);
});

for (const blockedBy of ["busy completion", "human consent"]) {
	test(`receiver lease: renews for twenty minutes independently of ${blockedBy}`, async (t) => {
		const ticks = [];
		let renewals = 0;
		let receiveWaits = 0;
		const f = fixture({
			async delay(_ms, signal) {
				receiveWaits++;
				await new Promise((resolve) => signal.addEventListener("abort", resolve, { once: true }));
			},
			async heartbeatDelay(ms, signal) {
				const tick = deferred();
				ticks.push({ ms, ...tick });
				signal.addEventListener("abort", tick.resolve, { once: true });
				try {
					await tick.promise;
					signal.throwIfAborted();
				} finally {
					signal.removeEventListener("abort", tick.resolve);
				}
			},
		});
		t.after(() => f.bridge.stop());
		const request = f.client.request;
		f.client.request = (path, body, signal) => {
			if (path === "/v1/inbox/heartbeat") renewals++;
			return request(path, body, signal);
		};
		if (blockedBy === "human consent")
			f.client.claimInbox = async () => {
				f.trace.push("claim");
				return { claims: [], hold: { kind: "consent", reason: "human-consent" } };
			};
		const run = f.bridge.run();
		await flush();
		assert.equal(receiveWaits, 1, "receiving is blocked before the renewal clock advances");
		for (let step = 0; step < 60; step++) {
			assert.equal(renewals, step + 1);
			assert.equal(ticks.length, step + 1);
			assert.equal(ticks[step].ms, 20000);
			ticks[step].resolve();
			await flush();
		}
		assert.equal(renewals, 61, "the initial lease and all sixty renewals succeeded");
		assert.equal(receiveWaits, 1, "renewal did not depend on advancing the receive loop");
		assert.equal(f.trace.filter((entry) => entry === "claim").length, 1);
		assert.equal(
			f.trace.filter((entry) => entry === "ack").length,
			blockedBy === "busy completion" ? 1 : 0,
		);
		assert.equal(
			f.trace.filter((entry) => entry === "send").length,
			blockedBy === "busy completion" ? 1 : 0,
		);
		assert.equal(
			f.reports.filter(({ kind }) => ["receive-held", "receiver-lease-unavailable"].includes(kind))
				.length,
			0,
		);
		f.bridge.stop();
		await Promise.all([run, f.bridge.heartbeat]);
	});
}

for (const guard of [
	"events not an array",
	"more than 128 events",
	"non-string cursor",
	"nonboolean hasMore",
	"nonadvancing hasMore",
]) {
	test(`incremental history: ${guard} holds without ACK, reinjection or cursor rewind`, async (t) => {
		const f = fixture({ delay: () => flush() });
		t.after(() => f.bridge.stop());
		f.records.set(claim.message.msg_id, {
			state: "accepted",
			message: claim.message,
			nativeId: "guarded-native",
		});
		const proof = [
			{ type: "user.message", id: "guarded-user", data: { messageId: "guarded-native" } },
			{ type: "session.idle", id: "guarded-idle", parentId: "guarded-user", data: {} },
		];
		const malformed = { events: proof, cursor: "501", hasMore: false, cursorStatus: "ok" };
		if (guard === "events not an array") {
			// Strings are iterable: deleting Array.isArray must not pass via an incidental TypeError.
			malformed.events = "not-an-array";
			malformed.cursor = "0";
		} else if (guard === "more than 128 events") {
			malformed.events = [
				...Array.from({ length: 127 }, (_, i) => ({
					type: "tool.execution_complete",
					id: `unrelated-${i}`,
					data: {},
				})),
				...proof,
			];
		} else if (guard === "non-string cursor") {
			malformed.cursor = undefined;
		} else if (guard === "nonboolean hasMore") {
			malformed.hasMore = "false";
		} else {
			malformed.cursor = "500";
			malformed.hasMore = true;
		}
		const cursors = [];
		f.native.rpc.eventLog.tail = async () => ({ cursor: "tail" });
		const read = f.native.rpc.eventLog.read;
		f.native.rpc.eventLog.read = async (input) => {
			if (input.direction === "backward") return read(input);
			const { cursor } = input;
			cursors.push(cursor);
			if (cursors.length === 1)
				return { events: [], cursor: "500", hasMore: true, cursorStatus: "ok" };
			if (cursors.length === 2) return malformed;
			// A removed guard gets one observable bad read, never an unbounded replay loop.
			f.bridge.stop();
			return { events: [], cursor: "501", hasMore: false, cursorStatus: "ok" };
		};
		let claims = 0;
		f.client.claimInbox = async () => {
			if (claims++ === 0) return { claims: [claim], hold: null };
			f.bridge.stop();
			return { claims: [], hold: null };
		};
		await f.bridge.run();
		assert.deepEqual(cursors, [undefined, "500"]);
		assert.equal(f.reports.filter(({ kind }) => kind === "receive-held").length, 1);
		assert.equal(f.trace.includes("ack"), false);
		assert.equal(f.trace.includes("send"), false);
		assert.equal(f.trace.includes("retry-intent"), false);
	});
}

const prompt = (at, extra = {}) => ({
	type: "user.message",
	id: `user-${at}`,
	timestamp: new Date(at).toISOString(),
	data: {},
	...extra,
});

test("precedence: newest main-agent prompt from backward history; sub-agent prompts never count", async () => {
	const pages = [
		{
			events: [prompt(9_000, { agentId: "sub-agent" }), { type: "assistant.message", id: "a" }],
			cursor: "older",
			hasMore: true,
			cursorStatus: "ok",
		},
		{ events: [prompt(3_000), prompt(7_000)], cursor: "oldest", hasMore: true, cursorStatus: "ok" },
	];
	const reads = [];
	const precedence = new NativePrecedence({ loadedAt: 1_000 });
	await precedence.scan({
		async read(request) {
			reads.push(request);
			return pages.shift();
		},
	});
	assert.deepEqual(precedence.snapshot(), { last_user_message_at: 7_000, loaded_at: 1_000 });
	assert.equal(reads.length, 2, "stops at the first page holding a main-agent prompt");
	assert.deepEqual(reads[0].types, ["user.message"]);
	assert.equal(reads[0].direction, "backward");
	assert.equal(reads[1].cursor, "older");
	await precedence.scan({ read: () => assert.fail("a completed scan never rereads") });
	precedence.observe(prompt(6_000));
	assert.equal(precedence.lastUserMessageAt, 7_000, "an older prompt never lowers the rank");
	precedence.observe(prompt(8_000));
	assert.equal(precedence.lastUserMessageAt, 8_000);
});

test("precedence: a blank session reports null, and an unreadable history stays retryable", async () => {
	const blank = new NativePrecedence({ loadedAt: 2_000 });
	await blank.scan({
		read: async () => ({ events: [], cursor: "end", hasMore: false, cursorStatus: "ok" }),
	});
	assert.deepEqual(blank.snapshot(), { last_user_message_at: null, loaded_at: 2_000 });
	const failing = new NativePrecedence({ loadedAt: 2_000 });
	await assert.rejects(
		failing.scan({
			read: async () => {
				throw new Error("SDK unavailable");
			},
		}),
		(error) => error instanceof NativeError && error.retryable,
	);
	assert.equal(failing.scanned, false);
});

test("registration and heartbeat carry the live precedence; a reregister never moves loaded_at", async () => {
	const precedence = new NativePrecedence({ loadedAt: 1_234 });
	const f = fixture({ precedence, heartbeatDelay: () => new Promise(() => {}) });
	const bodies = [];
	const request = f.client.request.bind(f.client);
	f.client.request = async (path, body, signal) => {
		if (path === "/v1/register" || path === "/v1/inbox/heartbeat") bodies.push({ path, body });
		return request(path, body, signal);
	};
	void f.bridge.run();
	await f.accepted.promise;
	f.bridge.stop();
	const register = bodies.find((row) => row.path === "/v1/register");
	assert.deepEqual(register.body.native_precedence, {
		last_user_message_at: null,
		loaded_at: 1_234,
	});
	const heartbeat = bodies.find((row) => row.path === "/v1/inbox/heartbeat");
	assert.deepEqual(heartbeat.body.native_precedence, register.body.native_precedence);
	// The delivered prompt is this session's own activity from here on.
	precedence.observe(prompt(50_000));
	await f.bridge.register().catch(() => undefined);
	assert.equal(precedence.snapshot().loaded_at, 1_234);
});

test("standby: a newer same-process holder is a quiet wait that this session's own prompt ends", async () => {
	const precedence = new NativePrecedence({ loadedAt: 1_000 });
	const waits = [];
	const logs = [];
	const captured = [];
	const reporter = createNativeReporter({
		log: async (message) => logs.push(message),
		capture: (event) => captured.push(event),
	});
	let held = true;
	const acknowledged = deferred();
	const f = fixture({
		precedence,
		report: (event) => {
			reporter(event);
			if (event.kind === "inbox-acknowledged") acknowledged.resolve();
		},
		delay: (ms, signal) => {
			waits.push(ms);
			if (ms !== STANDBY_RETRY_MS) return flush();
			return new Promise((_resolve, reject) =>
				signal.addEventListener("abort", () => reject(signal.reason), { once: true }),
			);
		},
		heartbeatDelay: () => new Promise(() => {}),
	});
	const request = f.client.request.bind(f.client);
	const registers = [];
	const attempts = [];
	f.client.request = async (path, body, signal) => {
		if (path === "/v1/register") {
			registers.push(body.native_precedence);
			attempts.push(body.attempt);
			if (held) throw new NativeError("held", true, "Pij HTTP 409", "native-holder");
		}
		return request(path, body, signal);
	};
	void f.bridge.run();
	while (!waits.includes(STANDBY_RETRY_MS)) await flush();
	await flush();
	assert.equal(registers.length, 1, "standing by does not hammer registration");
	assert.deepEqual(logs, [], "standby never reaches the native timeline");
	assert.deepEqual(
		captured.filter((event) => event.kind === "standby").length,
		1,
		"standby is logged once for diagnosis",
	);
	// The human types in this session: its own prompt is now the newest activity.
	held = false;
	precedence.observe(prompt(90_000));
	await acknowledged.promise;
	f.bridge.stop();
	assert.deepEqual(registers.at(-1), { last_user_message_at: 90_000, loaded_at: 1_000 });
	// Plan 211 (review of #148, F002): the first registration is explicit and
	// the one after the standby is a lease retry, though none succeeded before.
	assert.deepEqual([attempts[0], attempts.at(-1)], ["explicit", "lease-retry"]);
	assert.deepEqual(logs, []);
	assert.ok(captured.some((event) => event.kind === "standby-ended"));
});

test("a native-holder 409 is a typed retryable hold", async () => {
	const client = new DaemonClient({
		addr: "127.0.0.1:13700",
		stateDir: "/isolated",
		readKey: async () => "fixture-key",
		fetch: async () =>
			new Response(
				JSON.stringify({
					ok: false,
					v: 2,
					command: "pij register",
					error: "refused",
					details: { retryable: true, hold: "native-holder" },
					meta: "native Copilot registration held",
				}),
				{ status: 409 },
			),
	});
	await assert.rejects(client.request("/v1/register", registration), (error) => {
		assert.equal(error.retryable, true);
		assert.equal(error.holdKind, "native-holder");
		return true;
	});
});

function recordingReporter() {
	const logs = [];
	const captured = [];
	const report = createNativeReporter({
		log: async (message) => logs.push(message),
		capture: (event) => captured.push(event),
	});
	return { logs, captured, report };
}

test("R8: a shown unavailable banner is followed by exactly one reconnected line", async () => {
	for (const recovery of ["connection-ready", "registered"]) {
		const { logs, report } = recordingReporter();
		await report({ kind: "registration-wait", diagnostic: "daemon down", retryMs: 250 });
		await report({ kind: "registration-wait", diagnostic: "daemon down", retryMs: 500 });
		await report({ kind: recovery });
		await report({ kind: "connection-ready" });
		await report({ kind: "registered" });
		assert.equal(logs.length, 2, recovery);
		assert.match(logs[0], /^\[pij native\] unavailable: registration-wait;/);
		assert.equal(logs[1], "[pij native] reconnected", recovery);
	}
});

test("R8: recovery without a shown banner, or after a quiet holder standby, shows nothing", async () => {
	const { logs, report } = recordingReporter();
	await report({ kind: "registered" });
	await report({ kind: "connection-ready" });
	await report({ kind: "standby", retryMs: STANDBY_RETRY_MS });
	await report({ kind: "standby", retryMs: STANDBY_RETRY_MS });
	await report({ kind: "connection-ready" });
	assert.deepEqual(logs, []);
});

// Plan 168 review F3-F5: the reviewer's observable smoke, kept as permanent tests.
const reviewRegistration = {
	id: "review-holder",
	harness: "copilot",
	harness_session: "own-session",
	pid: 1,
	proc_start: 10,
};
const reviewSeat = {
	id: reviewRegistration.id,
	harness: "copilot",
	session: reviewRegistration.harness_session,
	proc: { pid: 1, proc_start: 10 },
	native_extension_delivery: true,
};
const historicalPrompt = prompt(Date.parse("2026-10-12T00:00:00.000Z"));
const settle = (promise, ms = 200) =>
	Promise.race([
		promise.then(
			() => "resolved",
			() => "rejected",
		),
		new Promise((resolve) => setTimeout(() => resolve("still-pending"), ms)),
	]);

test("F3: a failed filtered history read falls back to plain history, never to a false null", async () => {
	const precedence = new NativePrecedence({ loadedAt: 2_000 });
	const reports = [];
	let bridge;
	bridge = new NativeBridge({
		registration: reviewRegistration,
		precedence,
		report: () => {},
		journal: {},
		native: {
			rpc: {
				eventLog: {
					read: async (options) => {
						if (options.types) throw new Error("transient filtered-history failure");
						return { events: [historicalPrompt], hasMore: false, cursorStatus: "ok", cursor: "h" };
					},
				},
			},
		},
		client: {
			request: async (path, body) => {
				reports.push({ path, report: body.native_precedence });
				if (path === "/v1/inbox/heartbeat") {
					bridge.heartbeatController.abort();
					return { state: "live", lease_ms: 60000, renew_after_ms: 20000 };
				}
				return reviewSeat;
			},
		},
	});
	await bridge.register();
	await bridge.keepReceiverAlive();
	bridge.stop();
	const expected = {
		last_user_message_at: Date.parse(historicalPrompt.timestamp),
		loaded_at: 2_000,
	};
	assert.deepEqual(
		reports.map((row) => row.path),
		["/v1/register", "/v1/inbox/heartbeat"],
	);
	for (const row of reports) assert.deepEqual(row.report, expected, row.path);
});

test("F3/F4: an unreadable history is reported as explicitly unknown, never omitted or null", async () => {
	const precedence = new NativePrecedence({ loadedAt: 2_000, deadlineMs: 20 });
	const bodies = [];
	const bridge = new NativeBridge({
		registration: reviewRegistration,
		precedence,
		report: () => {},
		journal: {},
		native: { rpc: { eventLog: { read: () => new Promise(() => {}) } } },
		client: {
			request: async (_path, body) => {
				bodies.push(body);
				return reviewSeat;
			},
		},
	});
	assert.equal(
		await settle(bridge.register(), 1_000),
		"resolved",
		"a hung scan never blocks registration",
	);
	bridge.stop();
	assert.equal(bodies.length, 1);
	assert.deepEqual(
		bodies[0].native_precedence,
		{ last_user_message_at: null, loaded_at: 2_000, history_unknown: true },
		"omission is reserved for old extensions (legacy supersede)",
	);
	assert.equal(precedence.scanned, false, "the next registration rescans");
	// Self-healing: the first live prompt replaces the marker with a real value.
	precedence.observe(historicalPrompt);
	assert.deepEqual(precedence.snapshot(), {
		last_user_message_at: Date.parse(historicalPrompt.timestamp),
		loaded_at: 2_000,
	});
});

test("F4: stop() ends a registration whose history scan is hung", async () => {
	let issued = false;
	const bridge = new NativeBridge({
		registration: reviewRegistration,
		precedence: new NativePrecedence({ loadedAt: 2_000 }),
		report: () => {},
		journal: {},
		native: { rpc: { eventLog: { read: () => new Promise(() => {}) } } },
		client: {
			request: async () => {
				issued = true;
				return reviewSeat;
			},
		},
	});
	const registration = bridge.register();
	bridge.stop();
	assert.equal(await settle(registration, 50), "rejected");
	assert.equal(issued, false, "a stopped bridge never registers");
});

test("F5: a prompt that lands while the refused report is in flight retries at once", async () => {
	const precedence = new NativePrecedence({ loadedAt: 2_000 });
	await precedence.scan({
		read: async () => ({ events: [], cursor: "end", hasMore: false, cursorStatus: "ok" }),
	});
	// The refused request carried the current generation...
	precedence.refused(precedence.generation);
	// ...and this session's own prompt landed while it was in flight.
	precedence.observe(historicalPrompt);
	const scheduled = [];
	const controller = new AbortController();
	const waited = precedence.standby((ms) => {
		scheduled.push(ms);
		return new Promise(() => {});
	}, controller.signal);
	assert.equal(await settle(waited, 50), "resolved");
	controller.abort();
	assert.deepEqual(scheduled, [], "no 30s standby after a prompt the refused report never carried");
	// Once a refused request carried that prompt, standby waits again.
	precedence.refused(precedence.generation);
	const again = precedence.standby((ms) => {
		scheduled.push(ms);
		return new Promise(() => {});
	}, new AbortController().signal);
	assert.equal(await settle(again, 20), "still-pending");
	assert.deepEqual(scheduled, [STANDBY_RETRY_MS]);
});

/** What one standby waits for: the delays it schedules, and whether it returned at once. */
async function standbyWait(precedence) {
	const scheduled = [];
	const controller = new AbortController();
	const waited = precedence.standby(
		(ms, signal) =>
			new Promise((_, reject) => {
				scheduled.push(ms);
				signal.addEventListener("abort", () => reject(signal.reason), { once: true });
			}),
		controller.signal,
	);
	const state = await settle(waited, 20);
	controller.abort();
	await waited.catch(() => undefined);
	return { scheduled, state };
}

test("F162: three holder refusals in a row stop the 30s retry until something changes", async () => {
	const precedence = new NativePrecedence({ loadedAt: 2_000 });
	await precedence.scan({
		read: async () => ({ events: [], cursor: "end", hasMore: false, cursorStatus: "ok" }),
	});
	const refuse = () => precedence.refused(precedence.generation);
	for (let refusal = 1; refusal < STANDBY_REFUSAL_LIMIT; refusal++) {
		refuse();
		assert.deepEqual(
			await standbyWait(precedence),
			{ scheduled: [STANDBY_RETRY_MS], state: "still-pending" },
			`refusal ${refusal} retries in 30s`,
		);
	}
	refuse();
	assert.deepEqual(
		await standbyWait(precedence),
		{ scheduled: [STANDBY_STOPPED_RETRY_MS], state: "still-pending" },
		"stopped: only the slow check, which the daemon answers without reading a process",
	);
	refuse();
	assert.equal(precedence.standbyRetryMs(), STANDBY_STOPPED_RETRY_MS, "more refusals stay stopped");

	// A resume of this session is a change: it retries at once and re-arms the count.
	precedence.observeLive({ type: "session.resume", timestamp: new Date(3_000).toISOString() });
	assert.deepEqual(await standbyWait(precedence), { scheduled: [], state: "resolved" });
	refuse();
	assert.deepEqual((await standbyWait(precedence)).scheduled, [STANDBY_RETRY_MS], "re-armed");

	// So is this session's own prompt.
	for (let refusal = 1; refusal < STANDBY_REFUSAL_LIMIT; refusal++) refuse();
	assert.equal(precedence.standbyRetryMs(), STANDBY_STOPPED_RETRY_MS);
	precedence.observeLive(prompt(4_000));
	assert.deepEqual(await standbyWait(precedence), { scheduled: [], state: "resolved" });
	assert.equal(precedence.standbyRetryMs(), STANDBY_RETRY_MS);

	// And a registration that went through clears it.
	for (let refusal = 0; refusal < STANDBY_REFUSAL_LIMIT; refusal++) refuse();
	precedence.accepted();
	assert.equal(precedence.standbyRetryMs(), STANDBY_RETRY_MS);
});

test("F162: a stopped standby wakes on a live resume; history replays never re-arm it", async () => {
	const precedence = new NativePrecedence({ loadedAt: 2_000 });
	const replayed = { type: "session.resume", timestamp: new Date(1_500).toISOString() };
	await precedence.scan({
		read: async () => ({ events: [replayed], cursor: "end", hasMore: false, cursorStatus: "ok" }),
	});
	for (let refusal = 0; refusal < STANDBY_REFUSAL_LIMIT; refusal++)
		precedence.refused(precedence.generation);
	precedence.observe(replayed);
	assert.equal(
		precedence.standbyRetryMs(),
		STANDBY_STOPPED_RETRY_MS,
		"a replayed resume is history",
	);
	const scheduled = [];
	const waiting = precedence.standby((ms) => {
		scheduled.push(ms);
		return new Promise(() => {});
	}, new AbortController().signal);
	assert.equal(await settle(waiting, 20), "still-pending");
	precedence.observeLive({ type: "session.resume", timestamp: new Date(3_000).toISOString() });
	assert.equal(await settle(waiting, 50), "resolved", "the resume ends the wait at once");
	assert.deepEqual(scheduled, [STANDBY_STOPPED_RETRY_MS]);
});

test("F5: a concurrent heartbeat carrying the newer prompt cannot swallow the refused register's wake", async () => {
	// Reviewer witness (pij-smiling-gull, reviewer-f5-overlap.mjs), kept permanent.
	const at = (ms) => prompt(ms);
	const precedence = new NativePrecedence({ loadedAt: 2_000 });
	precedence.observe(at(100));
	let refuse;
	let started;
	const inFlight = new Promise((resolve) => {
		started = resolve;
	});
	const waits = [];
	const bridge = new NativeBridge({
		registration: {
			id: "old-chat",
			harness: "copilot",
			harness_session: "old",
			pid: 1,
			proc_start: 10,
		},
		precedence,
		native: {
			rpc: {
				eventLog: {
					read: async () => ({
						events: [at(100)],
						hasMore: false,
						cursorStatus: "ok",
						cursor: "h",
					}),
				},
			},
		},
		report: () => {},
		journal: {},
		heartbeatDelay: (_ms, signal) =>
			new Promise((_resolve, reject) =>
				signal.addEventListener("abort", () => reject(signal.reason), { once: true }),
			),
		client: {
			request: (path) => {
				if (path === "/v1/register") {
					started();
					return new Promise((_resolve, reject) => {
						refuse = () => reject(new NativeError("held", true, "HTTP 409", "native-holder"));
					});
				}
				const error = new NativeError("native receiver withdrawn", true);
				error.revoked = true;
				return Promise.reject(error);
			},
		},
	});
	const consumer = bridge
		.register()
		.catch(async (error) => {
			assert.equal(error.holdKind, "native-holder");
			await bridge.standby(bridge.controller.signal, (ms, signal) => {
				waits.push(ms);
				return new Promise((_resolve, reject) =>
					signal.addEventListener("abort", () => reject(signal.reason), { once: true }),
				);
			});
		})
		.catch(() => {});
	await inFlight;
	precedence.observe(at(300));
	// An unrelated heartbeat carries the newer prompt while the register is in flight.
	const heartbeat = bridge.keepReceiverAlive();
	refuse();
	await flush();
	await flush();
	bridge.stop();
	await Promise.all([consumer, heartbeat]);
	assert.deepEqual(waits, [], "a prompt newer than the refused register retries at once");
});
