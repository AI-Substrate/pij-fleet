// How long a run's seats waited for a shared thing, and how long they held it, from pij's own baton records.
import { spawnSync } from "node:child_process";

const PAGE = 5000;

/** Every baton event a seat caused. Undefined when pij can't say. */
function batonEvents(seat) {
	const found = [];
	for (let since = 0; ; ) {
		const { stdout, status } = spawnSync(
			"pij",
			["spine", "events", "--peer", seat, "--since", `${since}`, "--limit", `${PAGE}`, "--json"],
			{ encoding: "utf8", maxBuffer: 1 << 28, timeout: 30_000 },
		);
		if (status !== 0) return undefined;
		const { events, more, cursor } = JSON.parse(stdout).data;
		found.push(...events.filter(({ kind }) => kind.startsWith("baton.")));
		if (!more || cursor <= since) return found;
		since = cursor;
	}
}

/**
 * The turns a seat asked for, oldest first. A grant is written under the seat that gave it, so a turn is known
 * in full once its holder returns it; until then, or when somebody else took it back, its times stay unknown.
 */
export function turnsOf(seat) {
	const events = batonEvents(seat)?.map(({ at, kind, payload }) => ({
		at,
		kind,
		record: JSON.parse(payload).record,
	}));
	if (!events) return undefined;
	const returned = new Map(
		events
			.filter(({ kind, record }) => kind === "baton.returned" && record.request_id)
			.map(({ at, record }) => [record.request_id, { at, from: record.acquired_at }]),
	);
	return events
		.filter(({ kind }) => kind === "baton.requested")
		.map(({ at, record }) => {
			const end = returned.get(record.id);
			return {
				baton: record.baton,
				seat,
				asked: at,
				waited_s: end && Math.round((end.from - at) / 100) / 10,
				held_s: end && Math.round((end.at - end.from) / 100) / 10,
			};
		});
}
