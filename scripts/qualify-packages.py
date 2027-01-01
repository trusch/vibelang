#!/usr/bin/env python3
"""Nonpublishing archive/install qualification; execution belongs to the sole verifier."""
import argparse
import hashlib
import http.server
import json
import os
from pathlib import Path
import signal
import select
import subprocess
import sys
import tarfile
import threading
import time
import tomllib
import urllib.error
import urllib.request

CRATES = ["api-manifest", "dsp", "keys", "std", "sfz", "core", "rhai", "http", "lsp", "cli"]
MAX_COMPRESSED_BYTES = 10 * 1024 ** 2  # crates.io default
GIB = 1024 ** 3
# bigbuild pauses its job at 92C; this is the last-resort abort above that pause.
THERMAL_ABORT_C = 95


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def index_path(name):
    if len(name) == 1:
        return f"1/{name}"
    if len(name) == 2:
        return f"2/{name}"
    if len(name) == 3:
        return f"3/{name[0]}/{name}"
    return f"{name[:2]}/{name[2:4]}/{name}"


def dependencies(manifest):
    for target, section in [(None, manifest), *manifest.get("target", {}).items()]:
        for kind, table in [("normal", "dependencies"), ("dev", "dev-dependencies"),
                            ("build", "build-dependencies")]:
            for name, spec in section.get(table, {}).items():
                if isinstance(spec, str):
                    spec = {"version": spec}
                yield name, spec, kind, target


def index_record(manifest, checksum):
    deps = []
    for name, spec, kind, target in dependencies(manifest):
        require("path" not in spec and "git" not in spec, "nonregistry archive edge")
        require("registry" not in spec, "unexpected alternate registry edge")
        deps.append({"name": name, "req": spec["version"], "kind": kind,
                     "target": target, "optional": spec.get("optional", False),
                     "default_features": spec.get("default-features", True),
                     "features": spec.get("features", []), "registry": None,
                     **({"package": spec["package"]} if "package" in spec else {})})
    return {"name": manifest["package"]["name"], "vers": manifest["package"]["version"], "deps": deps,
            "cksum": checksum, "features": {}, "features2": manifest.get("features", {}),
            "v": 2, "yanked": False,
            **({"links": manifest["package"]["links"]} if "links" in manifest["package"] else {}),
            **({"rust_version": manifest["package"]["rust-version"]}
               if "rust-version" in manifest["package"] else {})}


def inspect_archive(archive, candidate, commit, destination, version):
    name = archive.name.removesuffix(f"-{version}.crate")
    prefix = f"{name}-{version}"
    with tarfile.open(archive, "r:gz") as tar:
        members = tar.getmembers()
        require(sum(m.size for m in members) < 512 * 1024 ** 2, "archive exceeds 512 MiB")
        require(len({m.name for m in members}) == len(members), "duplicate archive paths")
        for m in members:
            require((m.isfile() or m.isdir()) and
                    (m.name.startswith(prefix + "/") or (m.isdir() and m.name == prefix))
                    and ".." not in Path(m.name).parts, f"unsafe archive member: {m.name}")
        files = {m.name[len(prefix) + 1:]: tar.extractfile(m).read()
                 for m in members if m.isfile()}
        manifest = tomllib.loads(files["Cargo.toml"].decode())
        require(manifest["package"]["name"] == name and
                manifest["package"]["version"] == version, "archive identity mismatch")
        require(not any(k in manifest for k in ["patch", "replace", "workspace"]),
                "archive has workspace overrides")
        require("Cargo.lock" in files and "Cargo.toml.orig" in files, "missing package lock/original")
        vcs = json.loads(files[".cargo_vcs_info.json"])
        require(vcs["git"]["sha1"] == commit and not vcs["git"].get("dirty", False),
                "archive provenance mismatch")
        for dep, spec, _, _ in dependencies(manifest):
            if dep.startswith("vibelang-"):
                require(spec["version"] == version, f"stale internal archive edge: {dep}")
        crate_root = candidate / "crates" / name
        tracked = subprocess.check_output(["git", "-C", str(candidate), "ls-files", "-z",
                                           "--", str(crate_root)], text=True).split("\0")
        required = []
        for path in filter(None, tracked):
            relative = Path(path).relative_to(Path("crates") / name).as_posix()
            if relative.startswith(("src/", "tests/", "examples/", "stdlib/", "ugen_manifests/", "api/")) \
                    or relative in ["build.rs", "README.md"] \
                    or Path(relative).name.startswith(("LICENSE", "COPYING", "NOTICE")):
                require(relative in files, f"missing actual archive input: {name}/{relative}")
                require(files[relative] == (crate_root / relative).read_bytes(),
                        f"archive bytes differ: {name}/{relative}")
                required.append(relative)
        require(any(p.startswith("src/") for p in required), "no tracked archive source inputs found")
        if name == "vibelang-api-manifest":
            for artifact in ("public-api-manifest-v1.json", "public-api-manifest-v2.json", "effective-metadata-v1.json"):
                require(files.get("api/" + artifact) == (candidate / "api" / artifact).read_bytes(),
                        f"packaged API differs from candidate: {artifact}")
        require("pkg/vibelang_wasm.js" not in files, "stale generated WASM packaged")
        tar.extractall(destination, filter="data")
    return manifest, files, required


class Registry(http.server.BaseHTTPRequestHandler):
    """A loopback mock of a future crates.io, not a production source mirror."""
    archives = {}
    records = {}
    cache = None

    def log_message(self, fmt, *args):
        print("registry:", fmt % args, flush=True)

    def do_GET(self):
        path = self.path.lstrip("/")
        if path == "config.json":
            port = self.server.server_address[1]
            data = json.dumps({"dl": f"http://127.0.0.1:{port}/download/{{crate}}/{{version}}"}).encode()
        elif path in self.records:
            data = (json.dumps(self.records[path]) + "\n").encode()
        elif path.startswith("download/"):
            parts = path.split("/")
            if len(parts) != 3:
                self.send_error(404)
                return
            _, name, version = parts
            if (name, version) in self.archives:
                data = self.archives[name, version].read_bytes()
            elif name.startswith("vibelang-"):
                self.send_error(404, "unstaged internal version")
                return
            else:
                self.send_response(302)
                self.send_header("Location", f"https://static.crates.io/crates/{name}/{name}-{version}.crate")
                self.end_headers()
                return
        else:
            name = path.split("/")[-1]
            if name.startswith("vibelang-") or path != index_path(name) or not all(
                    c in "abcdefghijklmnopqrstuvwxyz0123456789_-" for c in name):
                self.send_error(404)
                return
            cache = self.cache / path
            try:
                if cache.exists():
                    data = cache.read_bytes()
                else:
                    with urllib.request.urlopen("https://index.crates.io/" + path, timeout=30) as r:
                        data = r.read(16 * 1024 ** 2 + 1)
                    require(len(data) <= 16 * 1024 ** 2, "upstream index entry too large")
                    cache.parent.mkdir(parents=True, exist_ok=True)
                    cache.write_bytes(data)
            except (urllib.error.URLError, RuntimeError) as error:
                self.send_error(502, str(error))
                return
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def disk_bytes(path):
    total = 0
    for entry in path.rglob("*"):
        try:
            if entry.is_file() and not entry.is_symlink():
                total += entry.stat().st_size
        except FileNotFoundError:
            # Cargo renames/removes intermediate files while this monitor scans.
            continue
    return total


def guard(stage, target):
    require(disk_bytes(stage) <= 4 * GIB, "stage exceeded 4 GiB; preserve artifacts and stop")
    require(disk_bytes(target) <= 18 * GIB, "target exceeded 18 GiB; preserve artifacts and stop")
    available = os.statvfs(stage).f_bavail * os.statvfs(stage).f_frsize
    require(available >= 8 * GIB, "less than 8 GiB free; preserve artifacts and stop")
    sensors = json.loads(subprocess.check_output(["sensors", "-j"], text=True))
    temperatures = [float(v) for chip in sensors.values() for name, readings in chip.items()
                    if isinstance(readings, dict) and name.startswith("Package")
                    for key, v in readings.items() if key.endswith("_input")]
    require(temperatures, "no CPU Package temperature reading; verifier must resolve this gate")
    require(max(temperatures) < THERMAL_ABORT_C,
            f"CPU Package reached {THERMAL_ABORT_C}C; stopping qualification")


def cpu_quota_bounded(proc_cgroup):
    """bigbuild bounds heavy jobs on app-build.slice, not on the job's own scope."""
    cgroup = Path("/sys/fs/cgroup") / proc_cgroup.strip().split("::")[-1].lstrip("/")
    for path in [cgroup, *cgroup.parents]:
        if path == Path("/sys/fs/cgroup").parent:
            break
        try:
            quota = (path / "cpu.max").read_text().split()
        except FileNotFoundError:
            continue
        if quota[0] != "max":
            return True
    return False


def run_logged(label, command, cwd, env, stage, target):
    guard(stage, target)
    log = stage / "logs" / f"{label}.log"
    status = stage / "logs" / f"{label}.status.json"
    print(label, command, flush=True)
    with log.open("wb") as output:
        proc = subprocess.Popen(command, cwd=cwd, env=env, stdout=output,
                                stderr=subprocess.STDOUT, start_new_session=True)
        try:
            while proc.poll() is None:
                time.sleep(5)
                guard(stage, target)
        except BaseException:
            os.killpg(proc.pid, signal.SIGTERM)
            try:
                proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
            status.write_text(json.dumps({"command": command, "cwd": str(cwd),
                                          "exit_code": proc.returncode, "guard_failure": True}))
            raise
        status.write_text(json.dumps({"command": command, "cwd": str(cwd), "exit_code": proc.returncode}))
    if proc.returncode != 0:
        print(f"{label} exited {proc.returncode}; full output: {log}", flush=True)
        raise SystemExit(proc.returncode if proc.returncode > 0 else 128 - proc.returncode)


def lsp_refresh(binary, case, env, label):
    # initialize enters the installed CLI's real stdlib path without an audio backend.
    def send(proc, message):
        body = json.dumps(message).encode()
        proc.stdin.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
        proc.stdin.flush()

    pending = b""

    def response(proc, request_id, transcript):
        nonlocal pending
        deadline = time.monotonic() + 60
        while True:
            while b"\r\n\r\n" in pending:
                header, body = pending.split(b"\r\n\r\n", 1)
                lengths = [int(line.split(b":", 1)[1]) for line in header.split(b"\r\n")
                           if line.lower().startswith(b"content-length:")]
                require(len(lengths) == 1, "invalid LSP frame")
                length = lengths[0]
                if len(body) < length:
                    break
                message = json.loads(body[:length])
                pending = body[length:]
                if message.get("id") == request_id:
                    require("result" in message and "error" not in message, "LSP request failed")
                    return message["result"]
            remaining = deadline - time.monotonic()
            require(remaining > 0, "LSP response timed out")
            ready, _, _ = select.select([proc.stdout], [], [], remaining)
            require(ready, "LSP response timed out")
            chunk = os.read(proc.stdout.fileno(), 65536)
            require(chunk, "LSP exited before response")
            transcript.write(chunk)
            pending += chunk

    with (case / f"{label}.stdout").open("wb") as transcript, \
            (case / f"{label}.stderr").open("wb") as errors:
        proc = subprocess.Popen([str(binary), "lsp"], stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=errors, cwd=case, env=env)
        try:
            send(proc, {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                        "params": {"capabilities": {}}})
            result = response(proc, 1, transcript)
            require("capabilities" in result, "LSP initialize response missing capabilities")
            send(proc, {"jsonrpc": "2.0", "id": 2, "method": "shutdown"})
            response(proc, 2, transcript)
            send(proc, {"jsonrpc": "2.0", "method": "exit"})
            proc.stdin.close()
            proc.wait(timeout=60)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            (case / f"{label}.exit-code").write_text(str(proc.returncode))
        require(proc.returncode == 0, "installed CLI LSP failed")


def installed_upgrade(binary, stage, env, embedded, version):
    case = stage / "upgrade"
    case.mkdir()
    data = case / "data"
    install = data / "vibelang" / "stdlib"
    install.mkdir(parents=True)
    (install / "index.vibe").write_text("old 0.4 bundled content")
    (install / ".version").write_text("0.4.0\n")
    (install / "custom.vibe").write_text("user owned")
    env = {**env, "XDG_DATA_HOME": str(data), "XDG_CONFIG_HOME": str(case / "config"),
           "XDG_CACHE_HOME": str(case / "cache")}
    result = subprocess.run([str(binary), "--version"], capture_output=True, env=env)
    (case / "version.stdout").write_bytes(result.stdout)
    (case / "version.stderr").write_bytes(result.stderr)
    (case / "version.exit-code").write_text(str(result.returncode))
    if result.returncode != 0:
        raise SystemExit(result.returncode if result.returncode > 0 else 128 - result.returncode)
    require(result.stdout.strip() == f"vibe {version}".encode(), "installed CLI version mismatch")
    lsp_refresh(binary, case, env, "old-to-new")
    for path, contents in embedded.items():
        if path.startswith("stdlib/"):
            require((install / path.removeprefix("stdlib/")).read_bytes() == contents,
                    f"installed stdlib archive mismatch: {path}")
    require((install / ".version").read_text() == version, "upgrade version missing")
    require((install / "custom.vibe").read_text() == "user owned", "user file overwritten")
    (install / "index.vibe").write_text("same-version edit")
    lsp_refresh(binary, case, env, "same-version")
    require((install / "index.vibe").read_text() == "same-version edit", "same-version extraction repeated")
    (case / "result.json").write_text(json.dumps({"old_version": "0.4.0", "new_version": version,
                                                "archive_bytes_checked": True, "same_version_retained": True}))


def installed_prerelease_upgrade(binary, stage, env, embedded, version):
    case = stage / "prerelease-upgrade"
    data = case / "data"
    install = data / "vibelang" / "stdlib"
    stale = "instruments/sampler/morphagene.vibe"
    legacy = {".version": version + "\n", "index.vibe": "local edit",
              "custom.vibe": "user module", stale: "legacy module"}
    for path, contents in legacy.items():
        destination = install / path
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_text(contents)
    env = {**env, "XDG_DATA_HOME": str(data), "XDG_CONFIG_HOME": str(case / "config"),
           "XDG_CACHE_HOME": str(case / "cache")}

    lock = install.parent / ".stdlib-extract.lock"
    lock.mkdir()
    lsp_refresh(binary, case, env, "blocked")
    require("Failed to extract stdlib" in (case / "blocked.stderr").read_text(),
            "blocked migration was not reported")
    for path, contents in legacy.items():
        require((install / path).read_text() == contents, f"blocked migration changed {path}")
    require(not (install / ".revision").exists(), "blocked migration marked current")
    lock.rmdir()

    lsp_refresh(binary, case, env, "retry")
    backup = install.parent / f"stdlib-backup-{version}-1" / "stdlib"
    for path, contents in legacy.items():
        require((backup / path).read_text() == contents, f"prerelease backup changed {path}")
    for path in ("index.vibe", "instruments/sampler/granular_sampler.vibe",
                 "processors/delays/color_delay.vibe", "processors/filters/critical_band_filter.vibe"):
        require((install / path).read_bytes() == embedded[f"stdlib/{path}"],
                f"prerelease upgrade installed the wrong file: {path}")
    require(not (install / stale).exists(), "legacy module still active")
    require((install / ".version").read_text() == version, "prerelease upgrade version missing")
    require((install / ".revision").read_text().strip(), "prerelease upgrade revision missing")

    (install / "index.vibe").write_text("same-revision edit")
    lsp_refresh(binary, case, env, "same-revision")
    require((install / "index.vibe").read_text() == "same-revision edit",
            "same-revision extraction repeated")
    require(list(install.parent.glob("stdlib-backup-*")) == [backup.parent],
            "relaunch created another backup")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=Path)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--stage", required=True, type=Path)
    parser.add_argument("--target", required=True, type=Path)
    args = parser.parse_args()
    candidate = args.candidate.resolve(strict=True)
    stage = args.stage.absolute()
    target = args.target.absolute()
    require(os.environ.get("VIBELANG_PACKAGE_VERIFIER_SHA") == args.sha,
            "sole frozen verifier must admit the exact SHA explicitly")
    require(os.getpriority(os.PRIO_PROCESS, 0) >= 10, "run with nice -n 10")
    require(cpu_quota_bounded(Path("/proc/self/cgroup").read_text()),
            "run through bigbuild: no bounded CPU quota on this cgroup or its ancestors")
    require(os.uname().sysname == "Linux", "this harness qualifies Linux XDG data paths only")
    root = candidate.parent
    require(stage.parent == root and stage.name.startswith("vibelang-release-package-stage-"),
            "stage must be an explicit candidate sibling with the qualification prefix")
    require(target.parent == root and target.name == "vibelang-release-verification-target-c9491591",
            "use the admitted persistent external target")
    require(not stage.exists() and not stage.is_symlink(), "stage must be absent; no cleanup performed")
    require(not target.is_symlink(), "target must not be a symlink")
    require(subprocess.check_output(["git", "-C", str(candidate), "rev-parse", "HEAD"],
                                    text=True).strip() == args.sha, "candidate SHA changed")
    require(not subprocess.check_output(["git", "-C", str(candidate), "status", "--porcelain"]),
            "candidate must be clean")
    version = tomllib.loads((candidate / "crates/vibelang-cli/Cargo.toml").read_text())["package"]["version"]
    # Configuration is explicit and isolated; no user Cargo settings or credentials copied.
    stage.mkdir()
    target.mkdir(exist_ok=True)
    for name in ["logs", "cargo-home", "archives", "extracted", "index-cache", "tmp", "test-data"]:
        (stage / name).mkdir()
    env = {**{k: v for k, v in os.environ.items() if not k.startswith("CARGO_")
              and k not in ["RUSTFLAGS", "RUSTDOCFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"]},
           "CARGO_HOME": str(stage / "cargo-home"), "CARGO_TARGET_DIR": str(target),
           "CARGO_INCREMENTAL": "0", "CARGO_BUILD_JOBS": "2", "TMPDIR": str(stage / "tmp"),
           "XDG_DATA_HOME": str(stage / "test-data"), "CARGO_TERM_COLOR": "never"}
    # The bootstrap uses Cargo's multi-package overlay; missing dependencies remain fatal.
    run_logged("package-bootstrap", ["cargo", "package", "--workspace", "--exclude", "vibelang-wasm", "--exclude", "xtask",
                                     "--no-verify", "--locked", "-j", "2"],
               candidate, env, stage, target)
    evidence = []
    std_files = None
    for suffix in CRATES:
        name = "vibelang-" + suffix
        original = target / "package" / f"{name}-{version}.crate"
        archive = stage / "archives" / original.name
        compressed_bytes = original.stat().st_size
        require(compressed_bytes <= MAX_COMPRESSED_BYTES,
                f"{original.name}: compressed archive exceeds crates.io's 10 MiB limit ({compressed_bytes} bytes)")
        archive.write_bytes(original.read_bytes())
        manifest, files, required = inspect_archive(archive, candidate, args.sha, stage / "extracted", version)
        checksum = sha256(archive.read_bytes())
        Registry.archives[name, version] = archive
        Registry.records[index_path(name)] = index_record(manifest, checksum)
        evidence.append({"name": name, "sha256": checksum, "compressed_bytes": compressed_bytes,
                         "required_paths": required,
                         "license": manifest["package"].get("license"),
                         "notice_paths": [p for p in files if Path(p).name.startswith(
                             ("LICENSE", "COPYING", "NOTICE"))]})
        if suffix == "std":
            std_files = files
    (stage / "archive-evidence.json").write_text(json.dumps(evidence, indent=2))
    (stage / "registry-index.json").write_text(json.dumps(Registry.records, indent=2))
    independent = [sys.executable, str(candidate / "scripts/test_package_integration.py"),
                   "--candidate", str(candidate), "--sha", args.sha, "--stage", str(stage)]
    run_logged("independent-archives", [*independent, "--phase", "archives"],
               stage, env, stage, target)
    Registry.cache = stage / "index-cache"
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Registry)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    config = stage / "registry-config.toml"
    config.write_text('[source.crates-io]\nreplace-with = "qualification"\n'
                      '[source.qualification]\nregistry = "sparse+http://127.0.0.1:'
                      + str(server.server_address[1]) + '/"\n')
    try:
        run_logged("independent-registry", [*independent, "--phase", "registry", "--registry",
                   f"http://127.0.0.1:{server.server_address[1]}/"], stage, env, stage, target)
        run_logged("packaged-stdlib-tests", ["cargo", "--config", str(config), "test", "--manifest-path",
                   str(stage / "extracted" / f"vibelang-std-{version}" / "Cargo.toml"),
                   "--locked", "--release", "-j", "2"], stage, env, stage, target)
        run_logged("clean-cli-install", ["cargo", "--config", str(config), "install", "--path",
                   str(stage / "extracted" / f"vibelang-cli-{version}"), "--root", str(stage / "install"),
                   "--locked", "--profile", "release", "-j", "2", "--no-default-features",
                   "--features", "api,lsp,extensions"], stage, env, stage, target)
    finally:
        server.shutdown()
        server.server_close()
        thread.join()
    guard(stage, target)
    installed_upgrade(stage / "install/bin/vibe", stage, env, std_files, version)
    installed_prerelease_upgrade(stage / "install/bin/vibe", stage, env, std_files, version)
    run_logged("independent-installed", [*independent, "--phase", "installed"],
               stage, env, stage, target)
    guard(stage, target)
    require(subprocess.check_output(["git", "-C", str(candidate), "rev-parse", "HEAD"],
                                    text=True).strip() == args.sha, "candidate changed during qualification")
    require(not subprocess.check_output(["git", "-C", str(candidate), "status", "--porcelain"]),
            "qualification modified candidate")
    (stage / "qualification.json").write_text(json.dumps({"sha": args.sha, "version": version,
        "installed_binary_sha256": sha256((stage / "install/bin/vibe").read_bytes()),
        "scope": "Linux archived CLI api,lsp,extensions; mock unpublished registry; no Link/MIDI/audio/platform claim"}, indent=2))
    print("Archive/install/upgrade qualification complete:", stage, flush=True)


if __name__ == "__main__":
    main()
