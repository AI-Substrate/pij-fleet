"""Pure detection rules for a future, independently supervised fleet watcher."""

from dataclasses import dataclass
from enum import Enum
from typing import Protocol


class Decision(Enum):
    CLEAR = "clear"
    MASS_LOSS = "mass-loss"
    HOLD = "hold"
    UNCERTAIN = "uncertain"


@dataclass(frozen=True)
class Death:
    seat: str
    at_ms: int
    reason: str


@dataclass(frozen=True)
class Detection:
    decision: Decision
    seats: tuple[str, ...] = ()
    alert: bool = False


@dataclass(frozen=True)
class Lead:
    seat: str
    project: str
    harness: str
    session: str
    model: str
    pid: int | None = None
    proc_start: int | None = None
    tmux_session: str | None = None
    window: str | None = None
    parent: str | None = None
    extra: bool = False


@dataclass(frozen=True)
class LeadSnapshot:
    at_ms: int
    leads: tuple[Lead, ...]


@dataclass(frozen=True)
class AbsenceObservation:
    at_ms: int
    absent: dict[str, tuple[int, int, str]]
    complete: bool


class Notifier(Protocol):
    def send(self, detection: Detection) -> None: ...


def refresh_leads(
    previous: LeadSnapshot | None,
    observed: tuple[Lead, ...],
    *,
    now_ms: int,
    evidence_complete: bool,
    intentionally_retired: frozenset[str] = frozenset(),
) -> LeadSnapshot:
    """Keep the last-good lead set when evidence is incomplete or conflicting."""
    if not evidence_complete or not observed:
        raise ValueError("incomplete lead evidence")
    if any(not all((lead.seat, lead.project, lead.harness, lead.session, lead.model)) for lead in observed):
        raise ValueError("incomplete lead identity")
    identities = [lead.seat for lead in observed]
    if len(identities) != len(set(identities)):
        raise ValueError("duplicate lead identity")
    if previous is not None:
        if now_ms < previous.at_ms:
            raise ValueError("clock moved backwards")
        missing = {lead.seat for lead in previous.leads} - set(identities)
        if missing - intentionally_retired:
            raise ValueError("previous lead missing from observation")
    return LeadSnapshot(now_ms, tuple(sorted(observed, key=lambda lead: lead.seat)))


def notify(detection: Detection, notifier: Notifier, *, dry_run: bool) -> None:
    if detection.alert and not dry_run:
        notifier.send(detection)


def confirmed_absences(
    first: AbsenceObservation, second: AbsenceObservation
) -> tuple[Death, ...]:
    if not first.complete or not second.complete or second.at_ms <= first.at_ms:
        raise ValueError("two complete ordered observations are required")
    return tuple(
        Death(seat, second.at_ms, "observed-dead")
        for seat in sorted(first.absent.keys() & second.absent.keys())
        if first.absent[seat] == second.absent[seat]
    )


def detect(
    *,
    now_ms: int,
    baseline: frozenset[str] | None,
    deaths: tuple[Death, ...],
    evidence_complete: bool,
    hold_until_ms: int | None = None,
) -> Detection:
    """Count distinct baseline seats with confirmed observed-dead tombstones.

    The baseline must predate the entire five-minute window, not be rebuilt
    from a potentially already depleted inventory.
    """
    if hold_until_ms is not None and hold_until_ms > now_ms:
        return Detection(Decision.HOLD)
    if not evidence_complete or not baseline:
        return Detection(Decision.UNCERTAIN, alert=True)
    if any(not event.seat or event.at_ms > now_ms for event in deaths):
        return Detection(Decision.UNCERTAIN, alert=True)

    eligible = [
        event
        for event in deaths
        if event.reason == "observed-dead" and event.seat in baseline
    ]
    recent = sorted(
        (event.at_ms, event.seat)
        for event in eligible
        if now_ms - 300_000 < event.at_ms <= now_ms
    )
    one_minute_peak = 0
    counts = {}
    left = 0
    for right, (at_ms, seat) in enumerate(recent):
        counts[seat] = counts.get(seat, 0) + 1
        while at_ms - recent[left][0] >= 60_000:
            expired = recent[left][1]
            counts[expired] -= 1
            if not counts[expired]:
                del counts[expired]
            left += 1
        one_minute_peak = max(one_minute_peak, len(counts))
    five_minutes = {
        event.seat for event in eligible if now_ms - 300_000 < event.at_ms <= now_ms
    }
    if one_minute_peak >= 10 or (
        len(five_minutes) >= 5 and len(five_minutes) * 5 >= len(baseline)
    ):
        return Detection(Decision.MASS_LOSS, tuple(sorted(five_minutes)), True)
    return Detection(Decision.CLEAR)
