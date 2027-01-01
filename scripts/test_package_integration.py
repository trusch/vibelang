"""Independent real-artifact gates, invoked by qualify-packages.py before success.

No fixtures substitute for archives or an installed CLI. A missing prerequisite
is a failure. The frozen verifier owns execution, including the live registry
phase; after that phase the mock endpoint is deliberately no longer available.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import selectors
import subprocess
import sys
import tarfile
import time
import tomllib
import unittest
import urllib.error
import urllib.request

OLD_SHA = "a1f2e90ec5c8f8cc4b4388d755bb6f1864e96174"  # v0.4.0 source fixture
NAMES = {"vibelang-" + suffix for suffix in
         ("api-manifest", "cli", "core", "dsp", "http", "keys", "lsp", "rhai", "sfz", "std")}
LOOPER = "processors/loopers/looper_audio.vibe"
CONTEXT = None


def digest(data):
    return hashlib.sha256(data).hexdigest()


def git(*args):
    return subprocess.check_output(["git", "-C", str(CONTEXT.candidate), *args])


def source_tree(sha, directory):
    paths = git("ls-tree", "-r", "--name-only", "-z", sha, "--", directory).split(b"\0")
    paths = [p.decode() for p in paths if p]
    objects = [f"{sha}:{p}" for p in paths]
    result = subprocess.run(["git", "-C", str(CONTEXT.candidate), "cat-file", "--batch"],
                            input=("\n".join(objects) + "\n").encode(), capture_output=True,
                            check=True)
    data = result.stdout
    offset = 0
    files = {}
    for path in paths:
        end = data.index(b"\n", offset)
        _, kind, size = data[offset:end].split()
        if kind != b"blob":
            raise AssertionError(f"non-file source input: {path}")
        size = int(size)
        files[path[len(directory) + 1:]] = data[end + 1:end + 1 + size]
        offset = end + size + 2
    if offset != len(data):
        raise AssertionError("incomplete Git object inventory")
    return files


def archive_files(name):
    prefix = f"{name}-{CONTEXT.version}"
    archive = CONTEXT.stage / "archives" / f"{prefix}.crate"
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        files = {}
        seen = set()
        for member in members:
            path = PurePosixPath(member.name)
            if (member.name in seen or path.is_absolute() or ".." in path.parts
                    or path.parts[0] != prefix
                    or not (member.isfile() or member.isdir())):
                raise AssertionError(f"invalid archive member: {member.name}")
            seen.add(member.name)
            if member.isfile():
                relative = path.relative_to(prefix).as_posix()
                files[relative] = tar.extractfile(member).read()
    return files


def workspace_dependencies():
    root = tomllib.loads(git("show", f"{CONTEXT.sha}:Cargo.toml").decode())
    return root.get("workspace", {}).get("dependencies", {})


def inherit_workspace(alias, spec, inherited):
    # Cargo's `{ workspace = true }`: take the workspace entry, add member features,
    # and let the member set `optional`.
    if not spec.pop("workspace", False):
        return spec
    if alias not in inherited:
        raise AssertionError(f"{alias}: workspace = true without [workspace.dependencies] entry")
    base = inherited[alias]
    merged = {"version": base} if isinstance(base, str) else dict(base)
    merged["features"] = list(merged.get("features", [])) + list(spec.pop("features", []))
    merged.update(spec)
    return merged


def dependency_semantics(manifest, inherited=None):
    result = {}
    sections = [(None, manifest)] + list(manifest.get("target", {}).items())
    for target, section in sections:
        for table in ("dependencies", "dev-dependencies", "build-dependencies"):
            for alias, spec in section.get(table, {}).items():
                spec = {"version": spec} if isinstance(spec, str) else dict(spec)
                spec = inherit_workspace(alias, spec, inherited or {})
                spec.pop("path", None)
                spec.setdefault("optional", False)
                spec.setdefault("default-features", True)
                spec.setdefault("features", [])
                spec["features"] = sorted(spec["features"])
                result[target, table, alias] = spec
    return result


class ArchiveIntegration(unittest.TestCase):
    def test_all_native_archives_match_frozen_git_inputs_and_pristine_extraction(self):
        self.assertEqual({p.name for p in (CONTEXT.stage / "archives").iterdir()},
                         {f"{name}-{CONTEXT.version}.crate" for name in NAMES})
        for name in sorted(NAMES):
            with self.subTest(crate=name):
                files = archive_files(name)
                source = source_tree(CONTEXT.sha, f"crates/{name}")
                required = {p: b for p, b in source.items() if p.startswith(
                    ("src/", "tests/", "examples/", "stdlib/", "ugen_manifests/", "api/"))
                    or p in ("build.rs", "README.md")
                    or PurePosixPath(p).name.startswith(("LICENSE", "NOTICE", "COPYING"))}
                self.assertTrue(any(p.startswith("src/") for p in required))
                for path, expected in required.items():
                    self.assertEqual(files.get(path), expected, f"{name}/{path}")
                self.assertEqual(files["Cargo.toml.orig"], source["Cargo.toml"])
                vcs = json.loads(files[".cargo_vcs_info.json"])
                self.assertEqual(vcs["git"]["sha1"], CONTEXT.sha)
                self.assertFalse(vcs["git"].get("dirty", False))
                self.assertEqual(vcs["path_in_vcs"], f"crates/{name}")
                extracted = CONTEXT.stage / "extracted" / f"{name}-{CONTEXT.version}"
                self.assertEqual({p.relative_to(extracted).as_posix(): p.read_bytes()
                                  for p in extracted.rglob("*") if p.is_file()}, files)

    def test_normalized_graph_retains_all_dependency_kinds_features_and_targets(self):
        for name in sorted(NAMES):
            with self.subTest(crate=name):
                files = archive_files(name)
                original = tomllib.loads(files["Cargo.toml.orig"].decode())
                normalized = tomllib.loads(files["Cargo.toml"].decode())
                self.assertEqual(normalized["package"]["name"], name)
                self.assertEqual(normalized["package"]["version"], CONTEXT.version)
                self.assertFalse({"patch", "replace", "workspace"} & normalized.keys())
                self.assertEqual(dependency_semantics(normalized),
                                 dependency_semantics(original, workspace_dependencies()))
                self.assertEqual(normalized.get("features", {}), original.get("features", {}))
                for spec in dependency_semantics(normalized).values():
                    self.assertFalse({"path", "git", "registry", "workspace"} & spec.keys())
                for (_, _, alias), spec in dependency_semantics(normalized).items():
                    if spec.get("package", alias).startswith("vibelang-"):
                        self.assertEqual(spec["version"], CONTEXT.version)
        std = tomllib.loads(archive_files("vibelang-std")["Cargo.toml"].decode())
        # Stage 4 is linear (RELEASING.md): stdlib has no internal edge of any kind,
        # and Rhai reaches stdlib through its dev and wasm32 edges.
        self.assertEqual([key for key, spec in dependency_semantics(std).items()
                          if spec.get("package", key[2]).startswith("vibelang-")], [])
        rhai = tomllib.loads(archive_files("vibelang-rhai")["Cargo.toml"].decode())
        self.assertIn(('cfg(target_arch = "wasm32")', "dependencies", "vibelang-std"),
                      dependency_semantics(rhai))
        self.assertIn((None, "dev-dependencies", "vibelang-std"), dependency_semantics(rhai))

    def test_schema_archive_contains_exact_candidate_runtime_metadata(self):
        files = archive_files("vibelang-api-manifest")
        for artifact in ("public-api-manifest-v1.json", "public-api-manifest-v2.json", "effective-metadata-v1.json"):
            self.assertEqual(files["api/" + artifact], git("show", f"{CONTEXT.sha}:api/{artifact}"))

    def test_dsp_lsp_manifests_stdlib_and_test_targets_are_actual_archive_inputs(self):
        dsp = archive_files("vibelang-dsp")
        lsp = archive_files("vibelang-lsp")
        std = archive_files("vibelang-std")
        self.assertIn("build.rs", dsp)
        for files, prefix in ((dsp, "ugen_manifests/"), (lsp, "src/data/ugen_manifests/")):
            manifests = [p for p in files if p.startswith(prefix) and p.endswith(".json")]
            self.assertTrue(manifests)
            for path in manifests:
                json.loads(files[path])
        self.assertIn("stdlib/" + LOOPER, std)
        self.assertIn("stdlib/index.vibe", std)
        self.assertTrue(any(p.startswith("tests/") and p.endswith(".rs") for p in std))
        self.assertIn("README.md", std)
        self.assertTrue(all(not p.startswith(("target/", "pkg/", "node_modules/"))
                            for name in NAMES for p in archive_files(name)))

    def test_packaged_locks_keep_frozen_third_party_resolutions_and_internal_versions(self):
        frozen = tomllib.loads(git("show", f"{CONTEXT.sha}:Cargo.lock").decode())
        resolutions = {(p["name"], p["version"], p.get("source"), p.get("checksum"))
                       for p in frozen["package"] if not p["name"].startswith("vibelang-")}
        for name in sorted(NAMES):
            with self.subTest(crate=name):
                lock = tomllib.loads(archive_files(name)["Cargo.lock"].decode())
                self.assertTrue(lock["package"])
                self.assertTrue(any(p["name"] == name and p["version"] == CONTEXT.version
                                    for p in lock["package"]))
                for package in lock["package"]:
                    if package["name"].startswith("vibelang-"):
                        self.assertEqual(package["version"], CONTEXT.version)
                    else:
                        self.assertIn((package["name"], package["version"], package.get("source"),
                                       package.get("checksum")), resolutions)


class RegistryIntegration(unittest.TestCase):
    def fetch(self, path):
        with urllib.request.urlopen(CONTEXT.registry + path, timeout=30) as response:
            return response.read()

    def test_live_internal_records_and_downloads_match_exact_archives(self):
        for name in sorted(NAMES):
            with self.subTest(crate=name):
                records = self.fetch(f"{name[:2]}/{name[2:4]}/{name}").splitlines()
                self.assertEqual(len(records), 1)
                record = json.loads(records[0])
                archive = (CONTEXT.stage / "archives" / f"{name}-{CONTEXT.version}.crate").read_bytes()
                self.assertEqual((record["name"], record["vers"], record["yanked"]),
                                 (name, CONTEXT.version, False))
                self.assertEqual(record["cksum"], digest(archive))
                self.assertEqual(self.fetch(f"download/{name}/{CONTEXT.version}"), archive)
                manifest = tomllib.loads(archive_files(name)["Cargo.toml"].decode())
                expected = dependency_semantics(manifest)
                actual = {}
                kinds = {"normal": "dependencies", "dev": "dev-dependencies", "build": "build-dependencies"}
                for dep in record["deps"]:
                    key = (dep["target"], kinds[dep["kind"]], dep["name"])
                    self.assertNotIn(key, actual)
                    self.assertIsNone(dep["registry"])
                    spec = {"version": dep["req"], "optional": dep["optional"],
                            "default-features": dep["default_features"], "features": sorted(dep["features"])}
                    if "package" in dep:
                        spec["package"] = dep["package"]
                    actual[key] = spec
                self.assertEqual(actual, expected)
                self.assertEqual(record.get("features2", {}), manifest.get("features", {}))

    def test_mock_has_no_unstaged_internal_version_or_unknown_internal_fallback(self):
        next_major = int(CONTEXT.version.split(".", 1)[0]) + 1
        unstaged_version = f"{next_major}.0.0"
        for path in ("download/vibelang-std/0.4.0", f"download/vibelang-std/{unstaged_version}",
                     "vi/be/vibelang-not-staged", f"download/vibelang-not-staged/{CONTEXT.version}"):
            with self.subTest(path=path), self.assertRaises(urllib.error.HTTPError) as error:
                self.fetch(path)
            self.assertEqual(error.exception.code, 404)

    def test_sparse_config_is_explicit_loopback_simulation(self):
        self.assertEqual(json.loads(self.fetch("config.json"))["dl"],
                         CONTEXT.registry + "download/{crate}/{version}")
        config = tomllib.loads((CONTEXT.stage / "registry-config.toml").read_text())
        self.assertEqual(config["source"]["crates-io"]["replace-with"], "qualification")
        self.assertEqual(config["source"]["qualification"]["registry"], "sparse+" + CONTEXT.registry)


class InstalledIntegration(unittest.TestCase):
    def setUp(self):
        self.case = CONTEXT.stage / "independent" / self._testMethodName
        self.case.mkdir()
        self.install = self.case / "data/vibelang/stdlib"
        self.install.mkdir(parents=True)
        self.embedded = {p.removeprefix("stdlib/"): b for p, b in archive_files("vibelang-std").items()
                         if p.startswith("stdlib/")}
        self.users = {"user/session.vibe": b"// user\n\x00\xff", "processors/user/custom.vibe": b"user processor"}
        self.assertFalse(self.users.keys() & self.embedded.keys())
        for path, data in self.users.items():
            self.write(path, data)
        self.env = {**os.environ, "XDG_DATA_HOME": str(self.case / "data"),
                    "XDG_CONFIG_HOME": str(self.case / "config"), "XDG_CACHE_HOME": str(self.case / "cache")}
        self.binary = CONTEXT.stage / "install/bin/vibe"
        self.assertTrue(self.binary.is_file())

    def write(self, path, contents):
        file = self.install / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_bytes(contents)

    def assert_users(self):
        for path, data in self.users.items():
            self.assertEqual((self.install / path).read_bytes(), data)

    def assert_bundled(self):
        for path, data in self.embedded.items():
            self.assertEqual((self.install / path).read_bytes(), data, path)
        self.assertEqual((self.install / ".version").read_bytes(), CONTEXT.version.encode())
        self.assert_users()

    def snapshot(self):
        return {p.relative_to(self.install).as_posix(): {"sha256": digest(p.read_bytes()),
                "mtime_ns": p.stat().st_mtime_ns, "inode": p.stat().st_ino}
                for p in self.install.rglob("*") if p.is_file()}

    def lsp(self, label):
        sent = (self.case / f"{label}.stdin").open("wb")
        received = (self.case / f"{label}.stdout").open("wb")
        errors = (self.case / f"{label}.stderr").open("wb")
        proc = None
        selector = selectors.DefaultSelector()
        pending = b""

        def send(message):
            body = json.dumps(message).encode()
            frame = f"Content-Length: {len(body)}\r\n\r\n".encode() + body
            sent.write(frame)
            sent.flush()
            proc.stdin.write(frame)
            proc.stdin.flush()

        def reply(request_id):
            nonlocal pending
            deadline = time.monotonic() + 60
            while True:
                if b"\r\n\r\n" in pending:
                    head, body = pending.split(b"\r\n\r\n", 1)
                    lengths = [int(line.split(b":", 1)[1]) for line in head.split(b"\r\n")
                               if line.lower().startswith(b"content-length:")]
                    self.assertEqual(len(lengths), 1)
                    size = lengths[0]
                    self.assertGreaterEqual(size, 0)
                    if len(body) >= size:
                        message = json.loads(body[:size])
                        pending = body[size:]
                        if message.get("id") == request_id:
                            self.assertNotIn("error", message)
                            self.assertEqual(message["jsonrpc"], "2.0")
                            return message["result"]
                        continue
                remaining = deadline - time.monotonic()
                self.assertGreater(remaining, 0, "installed LSP timed out")
                self.assertTrue(selector.select(remaining), "installed LSP timed out")
                chunk = os.read(proc.stdout.fileno(), 65536)
                self.assertTrue(chunk, "installed LSP closed before reply")
                received.write(chunk)
                pending += chunk

        try:
            proc = subprocess.Popen([str(self.binary), "lsp"], stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=errors, cwd=self.case, env=self.env)
            selector.register(proc.stdout, selectors.EVENT_READ)
            send({"jsonrpc": "2.0", "id": 10, "method": "initialize", "params": {"capabilities": {}}})
            self.assertIn("capabilities", reply(10))
            send({"jsonrpc": "2.0", "method": "initialized", "params": {}})
            send({"jsonrpc": "2.0", "id": 11, "method": "shutdown"})
            self.assertIsNone(reply(11))
            send({"jsonrpc": "2.0", "method": "exit"})
            proc.stdin.close()
            proc.wait(timeout=60)
            self.assertEqual(proc.returncode, 0)
        finally:
            if proc is not None:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                (self.case / f"{label}.exit-code").write_text(str(proc.returncode))
                if proc.stdout:
                    received.write(proc.stdout.read())
                    proc.stdout.close()
                if proc.stdin and not proc.stdin.closed:
                    proc.stdin.close()
            selector.close()
            sent.close()
            received.close()
            errors.close()
            (self.case / f"{label}.readback.json").write_text(json.dumps(self.snapshot(), indent=2))
        return (self.case / f"{label}.stderr").read_bytes()

    def test_installed_version_and_cargo_receipt_require_successful_pristine_install(self):
        result = subprocess.run([str(self.binary), "--version"], cwd=self.case, env=self.env,
                                capture_output=True, timeout=60)
        for suffix, data in (("stdout", result.stdout), ("stderr", result.stderr),
                             ("exit-code", str(result.returncode).encode())):
            (self.case / f"version.{suffix}").write_bytes(data)
        self.assertEqual(result.returncode, 0)
        self.assertEqual(result.stdout.strip(), f"vibe {CONTEXT.version}".encode())
        receipt = tomllib.loads((CONTEXT.stage / "install/.crates.toml").read_text())["v1"]
        matching = [v for k, v in receipt.items() if k.startswith(f"vibelang-cli {CONTEXT.version} ")]
        self.assertEqual(len(matching), 1)
        self.assertIn("vibe", matching[0])
        status = json.loads((CONTEXT.stage / "logs/clean-cli-install.status.json").read_text())
        self.assertEqual(status["exit_code"], 0)
        self.assertFalse(status.get("guard_failure", False))
        self.assertEqual(status["command"], ["cargo", "--config", str(CONTEXT.stage / "registry-config.toml"),
            "install", "--path", str(CONTEXT.stage / "extracted" / f"vibelang-cli-{CONTEXT.version}"), "--root",
            str(CONTEXT.stage / "install"), "--locked", "--profile", "release", "-j", "2",
            "--no-default-features", "--features", "api,lsp,extensions"])
        for name in sorted(NAMES):
            extracted = CONTEXT.stage / "extracted" / f"{name}-{CONTEXT.version}"
            for path, data in archive_files(name).items():
                self.assertEqual((extracted / path).read_bytes(), data, f"{name}/{path}")

    def test_real_0_4_tag_content_refreshes_every_bundle_and_preserves_nonbundled_files(self):
        original = tomllib.loads(git("show", f"{OLD_SHA}:crates/vibelang-std/Cargo.toml").decode())
        self.assertEqual(original["package"]["version"], "0.4.0")
        old = source_tree(OLD_SHA, "crates/vibelang-std/stdlib")
        self.assertIn("index.vibe", old)
        self.assertNotIn(LOOPER, old)
        self.assertTrue(any(old.get(p) != b for p, b in self.embedded.items()))
        for path, data in old.items():
            self.write(path, data)
        self.write(".version", b"0.4.0\n")
        (self.case / "old-source.json").write_text(json.dumps({"sha": OLD_SHA,
            "files": {p: digest(b) for p, b in old.items()}}, indent=2))
        stderr = self.lsp("upgrade")
        self.assertIn(f"Updating stdlib to version {CONTEXT.version}".encode(), stderr)
        self.assertIn(b"Stdlib extracted successfully", stderr)
        self.assertNotIn(b"Warning: Failed to extract stdlib", stderr)
        self.assert_bundled()
        for path, data in old.items():
            if path not in self.embedded:
                self.assertEqual((self.install / path).read_bytes(), data)

    def test_matching_version_is_byte_and_metadata_idempotent_with_missing_module(self):
        self.lsp("seed-current-revision")
        self.assert_bundled()
        (self.install / LOOPER).unlink()
        self.write(".version", f" {CONTEXT.version}\n".encode())
        self.write("index.vibe", b"// local bundled edit\n")
        before = self.snapshot()
        stderr = self.lsp("same-version")
        self.assertEqual(self.snapshot(), before)
        self.assertFalse((self.install / LOOPER).exists())
        self.assertNotIn(b"Updating stdlib", stderr)
        self.assertNotIn(b"Extracting stdlib", stderr)
        self.assertNotIn(b"Stdlib extracted successfully", stderr)
        self.assert_users()

    def test_missing_version_marker_refreshes_bundled_edits(self):
        self.write("index.vibe", b"// unversioned user edit\n")
        self.lsp("missing-marker")
        self.assert_bundled()

    def test_missing_index_refreshes_despite_current_version(self):
        self.lsp("seed-current-revision")
        self.assert_bundled()
        (self.install / "index.vibe").unlink()
        self.write(LOOPER, b"// bundled edit\n")
        self.lsp("missing-index")
        self.assert_bundled()

    def test_directory_collision_warns_retains_old_marker_and_retries_in_new_process(self):
        self.write("index.vibe", b"// old\n")
        self.write(".version", b"0.4.0")
        blocker = "processors/loopers"
        self.write(blocker, b"user file blocking bundled directory")
        stderr = self.lsp("extraction-failure")
        self.assertIn(b"Warning: Failed to extract stdlib:", stderr)
        self.assertIn(b"manually specify stdlib path", stderr)
        self.assertNotIn(b"Stdlib extracted successfully", stderr)
        self.assertEqual((self.install / ".version").read_bytes(), b"0.4.0")
        self.assertEqual((self.install / blocker).read_bytes(), b"user file blocking bundled directory")
        self.assert_users()
        self.assertFalse((self.install / LOOPER).exists())
        (self.install / blocker).unlink()
        self.lsp("retry")
        self.assert_bundled()

    def test_marker_write_failure_is_warning_even_after_all_bundle_bytes_are_written(self):
        (self.install / ".version").mkdir()
        self.write(".version/user-marker", b"retain marker directory content")
        stderr = self.lsp("marker-failure")
        self.assertIn(b"Warning: Failed to extract stdlib:", stderr)
        self.assertNotIn(b"Stdlib extracted successfully", stderr)
        self.assertEqual((self.install / ".version/user-marker").read_bytes(),
                         b"retain marker directory content")
        for path, data in self.embedded.items():
            self.assertEqual((self.install / path).read_bytes(), data)
        self.assert_users()


def main():
    global CONTEXT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--phase", choices=("archives", "registry", "installed"), required=True)
    parser.add_argument("--registry")
    CONTEXT = parser.parse_args()
    if os.environ.get("VIBELANG_PACKAGE_VERIFIER_SHA") != CONTEXT.sha:
        raise RuntimeError("only the admitted frozen verifier may execute this gate")
    if git("rev-parse", "HEAD").decode().strip() != CONTEXT.sha or git("status", "--porcelain"):
        raise RuntimeError("candidate must remain clean at the admitted exact commit")
    manifest = tomllib.loads(git("show", f"{CONTEXT.sha}:crates/vibelang-cli/Cargo.toml").decode())
    CONTEXT.version = manifest["package"]["version"]
    if not CONTEXT.stage.is_dir() or (CONTEXT.stage / "qualification.json").exists():
        raise RuntimeError("gate requires a real in-progress package stage without success marker")
    if CONTEXT.phase == "registry" and not (CONTEXT.registry or "").startswith("http://127.0.0.1:"):
        raise RuntimeError("registry phase requires the live loopback mock")
    independent = CONTEXT.stage / "independent"
    independent.mkdir(exist_ok=True)
    report_path = independent / f"{CONTEXT.phase}.result.json"
    if report_path.exists():
        raise RuntimeError("preserve prior gate evidence; admit a fresh package stage for a rerun")
    classes = {"archives": ArchiveIntegration, "registry": RegistryIntegration,
               "installed": InstalledIntegration}
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(classes[CONTEXT.phase])
    expected = suite.countTestCases()
    result = unittest.TextTestRunner(verbosity=2, failfast=True).run(suite)
    report = {"sha": CONTEXT.sha, "phase": CONTEXT.phase, "expected_tests": expected, "tests_run": result.testsRun,
              "failures": len(result.failures), "errors": len(result.errors), "skipped": len(result.skipped),
              "success": expected > 0 and result.testsRun == expected and result.wasSuccessful() and not result.skipped,
              "registry_scope": "mock future availability only"}
    report_path.write_text(json.dumps(report, indent=2))
    return 0 if report["success"] else 1


if __name__ == "__main__":
    sys.exit(main())
