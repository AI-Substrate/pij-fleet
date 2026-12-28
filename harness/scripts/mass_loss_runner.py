"""One independent mass-loss monitoring pass, with injected operating surfaces."""

from mass_loss_detector import Decision
def run_pass(
    *, monitor, observer, health, hold, heartbeat, transports, now_ms, boot_id, dry_run,
    local_notice=lambda: None, log=lambda _: None,
):
    result = "ok"
    try:
        hold_until, hold_error = hold(now_ms)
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
            complete=sample.complete,
            hold_until_ms=hold_until,
        )
        monitor.fault("observer", False, now_ms)
        log(f"decision={decision.value}")
        if decision == Decision.UNCERTAIN:
            result = "degraded"
        if decision != Decision.HOLD:
            daemon_down = not health()
            monitor.fault("daemon", daemon_down, now_ms)
            if daemon_down:
                result = "degraded"
    except Exception:
        result = "error"
        log("decision=uncertain")
        monitor.fault("observer", True, now_ms)
    if not dry_run:
        monitor.outbox.flush(now_ms, transports, dry_run=False)
        try:
            monitor.outbox.notify_unconfirmed(local_notice)
        except Exception:
            result = "degraded"
        pending = monitor.db.execute(
            "SELECT 1 FROM mass_loss_alerts WHERE state IN ('pending','rejected','exhausted') LIMIT 1"
        ).fetchone()
        if pending and result == "ok":
            result = "degraded"
    if dry_run and result == "ok":
        result = "degraded"
    heartbeat(boot_id, now_ms, result)
    return result
