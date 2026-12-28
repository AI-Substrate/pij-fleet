"""One independent mass-loss monitoring pass, with injected operating surfaces."""

from mass_loss_detector import Decision


def run_pass(
    *, monitor, observer, health, hold, heartbeat, transports, now_ms, boot_id, dry_run,
    local_notice=lambda: None, log=lambda _: None, reboot_id=None,
):
    result = "ok"
    try:
        hold_result = hold(now_ms)
        hold_until, hold_error = hold_result[:2]
        hold_start = hold_result[2] if len(hold_result) > 2 else now_ms
        if hold_until is not None and (hold_until - hold_start > 900_000 or hold_start > now_ms):
            hold_until, hold_error = None, True
        held = hold_until is not None and hold_until > now_ms
        monitor.fault("hold", hold_error, now_ms)
        if hold_error:
            result = "degraded"
        sample = observer()
        decision = monitor.check(
            now_ms=now_ms,
            alive=sample.alive,
            absent=sample.absent,
            deaths=sample.deaths,
            leads=sample.leads,
            designated=sample.designated,
            complete=sample.complete,
            hold_until_ms=hold_until,
            hold_start_ms=hold_start,
            boot_id=reboot_id or boot_id,
            tmux_missing=sample.tmux_missing,
            unknown=sample.unknown,
            identities=sample.identities,
        )
        monitor.observer_probe(True, now_ms)
        monitor.fault("tmux", sample.tmux_missing and not held, now_ms, outcome=False)
        log(f"decision={decision.value}")
        if decision == Decision.UNCERTAIN:
            result = "degraded"
        if sample.tmux_missing and not held:
            result = "error"
        if not held:
            daemon_down = not health()
            monitor.daemon_probe(not daemon_down, now_ms)
            if daemon_down and result == "ok":
                result = "degraded"
        else:
            monitor.daemon_probe(False, now_ms, held=True)
    except Exception:
        result = "error"
        log("decision=uncertain")
        monitor.observer_probe(False, now_ms)
    if not dry_run:
        monitor.outbox.flush(now_ms, transports, dry_run=False)
        try:
            monitor.outbox.notify_unconfirmed(local_notice)
        except Exception:
            result = "degraded"
        pending = monitor.db.execute(
            "SELECT 1 FROM mass_loss_alerts WHERE state IN ('pending','inflight','rejected','exhausted') LIMIT 1"
        ).fetchone()
        overdue = monitor.db.execute(
            "SELECT 1 FROM mass_loss_alerts GROUP BY incident,stage "
            "HAVING MIN(created_at_ms)<=? "
            "AND SUM(CASE WHEN state='accepted' OR (stage!='test' AND state='handled') "
            "THEN 1 ELSE 0 END)=0 LIMIT 1",
            (now_ms - 7_200_000,),
        ).fetchone()
        if not overdue:
            overdue = monitor.db.execute(
                "SELECT 1 FROM mass_loss_test_unconfirmed WHERE since_ms<=?",
                (now_ms - 7_200_000,),
            ).fetchone()
        if overdue:
            result = "error"
        elif pending and result == "ok":
            result = "degraded"
    if dry_run and result == "ok":
        result = "degraded"
    heartbeat(boot_id, now_ms, result)
    return result
