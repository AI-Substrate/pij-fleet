import hashlib
import json
import subprocess
import tempfile
import unittest
from pathlib import Path

from mass_loss_live import Live, load_desk, read_extras
from mass_loss_recovery import Refused


class LiveTests(unittest.TestCase):
    def live(self, returncode=0, stdout="", stderr=""):
        self.commands = []

        def runner(command, **_):
            self.commands.append(command)
            return subprocess.CompletedProcess(command, returncode, stdout, stderr)

        return Live((None, None), pij_db=None, pij_dir=None, tmux="/x/tmux", pij_rs="/x/pij-rs",
                    healthy=lambda: True, runner=runner, extras_file=None)

    def test_revive_keeps_recorded_conversation_and_model(self):
        self.live().revive("pij-a", "work", "lead")
        self.assertEqual(self.commands, [
            ["/x/pij-rs", "revive", "pij-a", "--session", "work", "--name", "lead", "--json"]])

    def test_revive_separates_daemon_refusal_from_unknown_outcome(self):
        refusal = json.dumps({"ok": False, "details": {"code": "E-RS-REVIVE-LIVE", "seat": "pij-a"}})
        with self.assertRaisesRegex(Refused, "E-RS-REVIVE-LIVE"):
            self.live(1, stdout=refusal).revive("pij-a", "work", None)
        unknown = (
            {"stderr": "launched, then: E-RS-REVIVE-LIVE seat is running"},
            {"stdout": refusal, "stderr": "warning"},
            {"stdout": refusal + "\nmore output"},
            {"stdout": refusal.replace("pij-a", "pij-other")},
            {"stdout": refusal.replace("-LIVE", "-LATER")},
        )
        for output in unknown:
            with self.assertRaises(RuntimeError):
                self.live(1, **output).revive("pij-a", "work", None)

    def test_tmux_is_never_started_and_unknown_state_is_not_absent(self):
        self.assertFalse(self.live(1, stderr="no server running on /tmp/x").tmux_running())
        self.assertEqual(self.commands[0][:2], ["/x/tmux", "-N"])
        with self.assertRaises(RuntimeError):
            self.live(1, stderr="server exited unexpectedly").tmux_running()

    def test_extra_list_is_empty_without_a_file_and_must_be_private(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "return-extras"
            self.assertEqual(read_extras(path), [])
            path.write_text("# chosen by hand\npij-a  # note\n\npij-b\n")
            path.chmod(0o600)
            self.assertEqual(read_extras(path), ["pij-a", "pij-b"])
            path.chmod(0o644)
            with self.assertRaisesRegex(ValueError, "private"):
                read_extras(path)

    def test_only_the_pinned_desk_bytes_run(self):
        with tempfile.TemporaryDirectory() as directory:
            digest = hashlib.sha256(b"VALUE = 1\n").hexdigest()
            (Path(directory) / "desk_recovery.py").write_bytes(b"VALUE = 1\n")
            (Path(directory) / "desk_launch.py").write_bytes(b"raise SystemExit('ran unpinned code')\n")
            with self.assertRaisesRegex(ValueError, "desk_launch.py"):
                load_desk(directory, {"desk_recovery": digest, "desk_launch": digest})


if __name__ == "__main__":
    unittest.main()
