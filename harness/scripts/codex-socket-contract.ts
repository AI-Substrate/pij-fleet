// Real installed Codex, private daemon and tmux, loopback-only model fixture.
import assert from "node:assert/strict";
import { lstat, readFile, realpath, rename, writeFile } from "node:fs/promises";
import { createServer, type ServerResponse } from "node:http";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { PrivateGovernanceFixture } from "../driver/governance-fixture.js";
import { scaled } from "../driver/time-scale.js";

const fixture = await PrivateGovernanceFixture.open(process.cwd(), process.argv[2]);
const pending = new Set<ServerResponse>();
let hold = true;
function finish(res: ServerResponse) {
	res.end(
		'data: {"type":"response.completed","response":{"id":"local","status":"completed","output":[]}}\n\n',
	);
}
const model = createServer((req, res) => {
	req.resume();
	res.writeHead(200, { "Content-Type": "text/event-stream" });
	res.write('data: {"type":"response.created","response":{"id":"local"}}\n\n');
	if (hold) {
		pending.add(res);
		res.once("close", () => pending.delete(res));
	} else finish(res);
});
async function native(...args: string[]) {
	const r = await fixture.native(args);
	assert.equal(r.status, 0, r.stderr + r.stdout);
	const { data } = JSON.parse(r.stdout);
	assert(data && typeof data === "object");
	return data;
}
let pane: string | undefined;
try {
	await new Promise<void>((resolve) => model.listen(0, "127.0.0.1", resolve));
	const addr = model.address();
	assert(addr && typeof addr === "object");
	assert(fixture.env.CODEX_HOME);
	const config = join(fixture.env.CODEX_HOME, "config.toml");
	async function until(check: () => boolean, what: string) {
		const deadline = Date.now() + scaled(15000);
		while (!check()) {
			if (Date.now() > deadline) {
				if (pane)
					console.log(await fixture.run("tmux", ["capture-pane", "-p", "-S", "-", "-t", pane]));
				throw new Error(`Codex contract timed out: ${what}\n${fixture.daemonLog.slice(-1600)}`);
			}
			await delay(100);
		}
	}
	await until(() => fixture.daemonLog.includes("pij-rs codex:"), "Codex setup");
	const installed = await readFile(config, "utf8");
	await writeFile(
		config,
		`model_provider="contract"
[model_providers.contract]
name="contract"
base_url="http://127.0.0.1:${addr.port}/v1"
wire_api="responses"
${installed}
`,
	);
	const parent = await native("adopt", fixture.parentPane, "--harness", "omp", "--role", "prime");
	const seat = await native("spawn", "--harness", "codex", "--parent", parent.id, "--no-wait");
	pane = seat.pane;
	const db = new DatabaseSync(join(fixture.state, "pij.sqlite"), { readOnly: true });
	await until(
		() => Boolean(db.prepare("SELECT pid FROM seats WHERE id=?").get(seat.id)?.pid),
		"bind",
	);
	assert.equal(
		db.prepare("SELECT codex_socket FROM seats WHERE id=?").get(seat.id)?.codex_socket,
		seat.codex_socket,
	);
	async function deliver(body: string, origin: string) {
		const sent = await native("send", seat.id, body);
		const row = () =>
			db.prepare("SELECT origin FROM delivered_messages WHERE msg_id=?").get(sent.msg_id);
		await until(() => Boolean(row()), body);
		assert.equal(row()?.origin, origin, fixture.daemonLog.slice(-1600));
		console.log(body, origin);
	}
	await deliver("idle", "codex-socket");
	await until(() => pending.size > 0, "loopback model request");
	assert.match(fixture.daemonLog, /accepted turn\/start/);
	await deliver("mid-turn", "codex-socket");
	assert.match(fixture.daemonLog, /accepted turn\/steer/);
	hold = false;
	for (const response of pending) finish(response);
	await until(() => pending.size === 0, "turn completed");
	await rename(seat.codex_socket, `${seat.codex_socket}.offline`);
	await deliver("fallback", "typed-to-pane");
	assert.match(fixture.daemonLog, /falling back to tmux/);
	await rename(`${seat.codex_socket}.offline`, seat.codex_socket);
	const listener = await realpath(seat.codex_socket);
	assert.equal((await fixture.run("tmux", ["kill-pane", "-t", seat.pane])).status, 0);
	pane = undefined;
	await delay(scaled(2500));
	await assert.rejects(lstat(seat.codex_socket), { code: "ENOENT" });
	await assert.rejects(lstat(listener), { code: "ENOENT" });
	console.log("shutdown removed the launch path and listener");
	// Keep a failed resume's error in scrollback until the timeout can print it.
	assert.equal((await fixture.run("tmux", ["set-option", "-g", "remain-on-exit", "on"])).status, 0);
	const revived = await native("revive", seat.id);
	pane = revived.pane;
	assert.notEqual(revived.codex_socket, seat.codex_socket);
	await until(
		() =>
			Boolean(
				db
					.prepare("SELECT pid FROM seats WHERE id=? AND codex_socket=?")
					.get(seat.id, revived.codex_socket)?.pid,
			),
		"rebind",
	);
	await deliver("revived", "codex-socket");
	db.close();
} finally {
	if (pane) await fixture.run("tmux", ["kill-pane", "-t", pane]);
	model.closeAllConnections();
	model.close();
	await delay(1000);
	await fixture.close();
}
