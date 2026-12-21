"""Focused harness regressions; synthetic fixtures never qualify a real package."""
import io
import json
from pathlib import Path
import tarfile
import tempfile
import unittest
from unittest.mock import Mock, patch

import qualify_packages as qualification

TEST_VERSION = "0.5.1"


class PackageHarnessTests(unittest.TestCase):
    def manifest(self):
        return {"package": {"name": "vibelang-std", "version": TEST_VERSION},
                "dependencies": {"include_dir": "0.7"},
                "dev-dependencies": {"vibelang-rhai": TEST_VERSION},
                "target": {'cfg(target_arch = "wasm32")': {
                    "dependencies": {"alias": {"package": "getrandom", "version": "0.3",
                                               "default-features": False, "features": ["wasm_js"]}}}},
                "features": {"optional": ["dep:include_dir", "include_dir?/feature"]}}

    def test_index_retains_dev_target_rename_and_feature_semantics(self):
        record = qualification.index_record(self.manifest(), "checksum")
        self.assertEqual(record["cksum"], "checksum")
        self.assertEqual(record["vers"], TEST_VERSION)
        self.assertEqual(record["features2"]["optional"], ["dep:include_dir", "include_dir?/feature"])
        dev = next(d for d in record["deps"] if d["kind"] == "dev")
        self.assertEqual((dev["name"], dev["req"]), ("vibelang-rhai", TEST_VERSION))
        target = next(d for d in record["deps"] if d["target"])
        self.assertEqual(target["package"], "getrandom")
        self.assertFalse(target["default_features"])

    def test_dependency_failure_preserves_full_log_status_and_process_exit(self):
        with tempfile.TemporaryDirectory() as directory:
            stage = Path(directory)
            (stage / "logs").mkdir()
            process = Mock(returncode=101)
            process.poll.return_value = 101

            def failed_command(command, cwd, env, stdout, stderr, start_new_session):
                stdout.write(b"full original dependency resolution failure\n")
                return process

            with patch.object(qualification, "guard"), patch.object(
                    qualification.subprocess, "Popen", side_effect=failed_command):
                with self.assertRaises(SystemExit) as failure:
                    qualification.run_logged("dependency", ["cargo", "package", "--locked"],
                                             stage, {}, stage, stage)
            self.assertEqual(failure.exception.code, 101)
            self.assertEqual((stage / "logs/dependency.log").read_bytes(),
                             b"full original dependency resolution failure\n")
            status = json.loads((stage / "logs/dependency.status.json").read_text())
            self.assertEqual(status["exit_code"], 101)
            self.assertEqual(status["command"], ["cargo", "package", "--locked"])

    def cpu_quota(self, files):
        read_text = Path.read_text

        def cgroup_file(path, *args, **kwargs):
            if str(path).startswith("/sys/fs/cgroup"):
                if str(path) in files:
                    return files[str(path)]
                raise FileNotFoundError(path)
            return read_text(path, *args, **kwargs)

        with patch.object(Path, "read_text", cgroup_file):
            return qualification.cpu_quota_bounded("0::/app.slice/app-build.slice/bigbuild-job.scope\n")

    def test_cpu_admission_accepts_bigbuild_slice_quota_and_rejects_unbounded_tree(self):
        slice_max = "/sys/fs/cgroup/app.slice/app-build.slice/cpu.max"
        scope_max = "/sys/fs/cgroup/app.slice/app-build.slice/bigbuild-job.scope/cpu.max"
        # bigbuild: the scope has no cpu controller, the slice carries the shared 600% quota.
        self.assertTrue(self.cpu_quota({slice_max: "600000 100000\n"}))
        self.assertTrue(self.cpu_quota({scope_max: "300000 100000\n",
                                        slice_max: "max 100000\n"}))
        self.assertFalse(self.cpu_quota({scope_max: "max 100000\n", slice_max: "max 100000\n",
                                         "/sys/fs/cgroup/app.slice/cpu.max": "max 100000\n"}))
        self.assertFalse(self.cpu_quota({}))

    def test_index_rejects_source_override(self):
        manifest = self.manifest()
        manifest["dependencies"]["vibelang-dsp"] = {"version": TEST_VERSION, "path": "../dsp"}
        with self.assertRaisesRegex(RuntimeError, "nonregistry"):
            qualification.index_record(manifest, "checksum")

    def archive(self, root, overrides=None):
        source = root / "candidate/crates/vibelang-std/src/lib.rs"
        source.parent.mkdir(parents=True)
        source.write_bytes(b"pub fn shipped() {}\n")
        files = {"src/lib.rs": source.read_bytes(),
                 "Cargo.toml": f'[package]\nname="vibelang-std"\nversion="{TEST_VERSION}"\n'.encode(),
                 "Cargo.toml.orig": b"original", "Cargo.lock": b"lock",
                 ".cargo_vcs_info.json": json.dumps({"git": {"sha1": "frozen", "dirty": False}}).encode()}
        files.update(overrides or {})
        prefix = f"vibelang-std-{TEST_VERSION}"
        archive = root / f"{prefix}.crate"
        with tarfile.open(archive, "w:gz") as tar:
            for name, data in files.items():
                info = tarfile.TarInfo(f"{prefix}/{name}")
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        return archive

    def inspect(self, root, overrides=None):
        archive = self.archive(root, overrides)
        with patch.object(qualification.subprocess, "check_output",
                          return_value="crates/vibelang-std/src/lib.rs\0"):
            return qualification.inspect_archive(archive, root / "candidate", "frozen", root / "out",
                                                 TEST_VERSION)

    def test_archive_accepts_identical_required_input(self):
        with tempfile.TemporaryDirectory() as directory:
            _, files, required = self.inspect(Path(directory))
            self.assertEqual(required, ["src/lib.rs"])
            self.assertEqual(files["src/lib.rs"], b"pub fn shipped() {}\n")

    def test_archive_rejects_changed_shipped_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "bytes differ"):
                self.inspect(Path(directory), {"src/lib.rs": b"different"})

    def test_archive_rejects_dirty_provenance(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "provenance"):
                self.inspect(Path(directory), {".cargo_vcs_info.json": json.dumps({
                    "git": {"sha1": "frozen", "dirty": True}}).encode()})

    def test_archive_rejects_traversal(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "unsafe"):
                self.inspect(Path(directory), {"../escape": b"unsafe"})

    def test_archive_rejects_workspace_patch(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "workspace overrides"):
                self.inspect(Path(directory), {"Cargo.toml": (
                    f'[package]\nname="vibelang-std"\nversion="{TEST_VERSION}"\n[patch.crates-io]\n').encode()})

    def test_archive_rejects_stale_package_version(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "archive identity mismatch"):
                self.inspect(Path(directory), {"Cargo.toml": b'[package]\nname="vibelang-std"\nversion="0.5.0"\n'})

    def test_archive_rejects_stale_internal_edge(self):
        with tempfile.TemporaryDirectory() as directory:
            with self.assertRaisesRegex(RuntimeError, "stale internal archive edge: vibelang-dsp"):
                self.inspect(Path(directory), {"Cargo.toml": (
                    f'[package]\nname="vibelang-std"\nversion="{TEST_VERSION}"\n'
                    '[dependencies]\nvibelang-dsp="0.5.0"\n').encode()})


if __name__ == "__main__":
    unittest.main()
