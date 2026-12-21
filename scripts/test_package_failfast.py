"""Fault regressions for harness control flow; these never qualify package artifacts.

Admission and Cargo are replaced only here. The failing child is a real Python
process, so full output and exit-code preservation cross the process boundary.
Run only as the frozen verifier, with TMPDIR in its admitted persistent storage.
"""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import qualify_packages as qualification


class PackagePrerequisiteFailures(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="vibelang-package-fault-", dir=os.environ["TMPDIR"]))
        print(f"Retained package fault evidence: {self.root}", flush=True)
        self.candidate = self.root / "candidate"
        self.candidate.mkdir()
        manifest = self.candidate / "crates/vibelang-cli/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text('[package]\nname = "vibelang-cli"\nversion = "0.5.1"\n')
        self.stage = self.root / "vibelang-release-package-stage-fault"
        self.target = self.root / "vibelang-release-verification-target-c9491591"
        self.calls = []
        self.check_output = qualification.subprocess.check_output

    def invoke(self, run, actual_sha="frozen"):
        read_text = Path.read_text

        def admission_file(path, *args, **kwargs):
            if str(path) == "/proc/self/cgroup":
                return "0::/package-fault-test"
            if str(path) == "/sys/fs/cgroup/package-fault-test/cpu.max":
                return "300000 100000"
            return read_text(path, *args, **kwargs)

        def git_output(command, **kwargs):
            if command == ["git", "-C", str(self.candidate), "rev-parse", "HEAD"]:
                return actual_sha + "\n"
            if command == ["git", "-C", str(self.candidate), "status", "--porcelain"]:
                return b""
            raise AssertionError(f"unexpected process: {command}")

        argv = ["qualify-packages.py", "--candidate", str(self.candidate), "--sha", "frozen",
                "--stage", str(self.stage), "--target", str(self.target)]
        with patch.object(sys, "argv", argv), patch.dict(
                os.environ, {"VIBELANG_PACKAGE_VERIFIER_SHA": "frozen"}), patch.object(
                qualification.os, "getpriority", return_value=10), patch.object(
                Path, "read_text", admission_file), patch.object(
                qualification.subprocess, "check_output", side_effect=git_output), patch.object(
                qualification, "guard"), patch.object(qualification, "run_logged", side_effect=run), \
                patch.object(qualification.http.server, "ThreadingHTTPServer",
                             side_effect=AssertionError("registry started after failed prerequisite")):
            qualification.main()

    def test_bootstrap_failure_retains_complete_real_child_log_and_original_exit(self):
        run_logged = qualification.run_logged
        message = "dependency prerequisite unavailable\n" + "retained diagnostic\n" * 500
        child = [sys.executable, "-c", "import sys; sys.stdout.write(" + repr(message)
                 + "); sys.stdout.flush(); sys.stderr.write('last error\\n'); sys.exit(29)"]

        def failed_bootstrap(label, command, cwd, env, stage, target):
            self.calls.append(label)
            self.assertEqual(command, ["cargo", "package", "--workspace", "--exclude", "vibelang-wasm", "--exclude", "xtask",
                                       "--no-verify", "--locked", "-j", "2"])
            # Restore check_output for the Python child's own library calls.
            with patch.object(qualification.subprocess, "check_output", self.check_output):
                run_logged(label, child, cwd, env, stage, target)

        with self.assertRaises(SystemExit) as failure:
            self.invoke(failed_bootstrap)
        self.assertEqual(failure.exception.code, 29)
        self.assertEqual(self.calls, ["package-bootstrap"])
        self.assertEqual((self.stage / "logs/package-bootstrap.log").read_bytes(),
                         (message + "last error\n").encode())
        status = json.loads((self.stage / "logs/package-bootstrap.status.json").read_text())
        self.assertEqual(status["exit_code"], 29)
        self.assertEqual(status["command"], child)
        self.assertEqual(status["cwd"], str(self.candidate))
        self.assertFalse((self.stage / "qualification.json").exists())
        self.assertFalse((self.stage / "install").exists())

    def test_missing_archive_after_bootstrap_stops_before_registry_or_install(self):
        def bootstrap_only(label, command, cwd, env, stage, target):
            self.calls.append(label)
            self.assertEqual(label, "package-bootstrap")

        with self.assertRaises(FileNotFoundError):
            self.invoke(bootstrap_only)
        self.assertEqual(self.calls, ["package-bootstrap"])
        self.assertFalse((self.stage / "qualification.json").exists())
        self.assertFalse((self.stage / "registry-config.toml").exists())
        self.assertFalse((self.stage / "install").exists())

    def test_oversized_candidate_archive_stops_before_copying_or_starting_registry(self):
        def oversized_archive(label, command, cwd, env, stage, target):
            self.calls.append(label)
            archive = target / "package/vibelang-api-manifest-0.5.1.crate"
            archive.parent.mkdir()
            with archive.open("wb") as file:
                file.truncate(10 * 1024 ** 2 + 1)

        with self.assertRaisesRegex(RuntimeError, r"vibelang-api-manifest-0\.5\.1\.crate:.*10 MiB"):
            self.invoke(oversized_archive)
        self.assertEqual(self.calls, ["package-bootstrap"])
        self.assertEqual(list((self.stage / "archives").iterdir()), [])
        self.assertFalse((self.stage / "qualification.json").exists())
        self.assertFalse((self.stage / "registry-config.toml").exists())

    def test_wrong_frozen_sha_fails_before_stage_or_any_build_command(self):
        def forbidden(*args):
            self.fail("build command executed after failed SHA admission")

        with self.assertRaisesRegex(RuntimeError, "candidate SHA changed"):
            self.invoke(forbidden, actual_sha="another-commit")
        self.assertFalse(self.stage.exists())
        self.assertFalse(self.target.exists())


if __name__ == "__main__":
    unittest.main()
