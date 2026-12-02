#!/usr/bin/env python3
"""Prepare the Platform stylesheet and a private Cargo target for development."""
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import tomllib

RECIPE_VERSION = "2"
MAX_AGE_SECONDS = 86400
UNIT_HASH = re.compile(r"-([0-9a-f]{16})(?=\.|$)")
EXTERNAL = ("registry+", "git+")
DEV_COMMANDS = {"build", "clippy", "check", "run"}
UNSUPPORTED = {
    "--all-features", "--no-default-features", "--features", "-F", "--release", "-r", "--profile",
    "--target", "--manifest-path", "--message-format", "--config",
    "--help", "-h",
}


def cargo(args):
    os.execvp("cargo", ["cargo", *args])


def eligible(args):
    if not args or args[0] not in DEV_COMMANDS:
        return False
    for argument in args[1:]:
        if argument == "--":
            break
        if argument.split("=", 1)[0] in UNSUPPORTED or argument.startswith(("-Z", "-F")):
            return False
    return True


def layer_directory():
    cache_home = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    return cache_home / "bilibi" / f"dev-dependencies-v{RECIPE_VERSION}"


def make_private_directory(path):
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    info = path.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
            or info.st_mode & (stat.S_IWGRP | stat.S_IWOTH)):
        raise PermissionError(f"Unsafe dependency layer directory: {path}")


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def layers_supported():
    return sys.platform.startswith("linux") and os.environ.get("GITHUB_ACTIONS") != "true"


def recipe_identity(root):
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    parts = [str(cargo_home), (root / "rust-toolchain.toml").read_text()]
    profiles = tomllib.loads((root / "Cargo.toml").read_text()).get("profile", {})
    parts.append(profiles)
    for parent in [*reversed(root.parents), root, cargo_home]:
        config_dir = parent if parent == cargo_home else parent / ".cargo"
        for candidate in (config_dir / "config", config_dir / "config.toml"):
            if candidate.is_file():
                config = tomllib.loads(candidate.read_text())
                build = config.get("build", {})
                for key in ("target-dir", "build-dir", "jobs"):
                    build.pop(key, None)
                if not build:
                    config.pop("build", None)
                if config:
                    parts.append(config)
    # Rustup adds its own variables to children of cargo-watch. Key by the
    # resolved toolchain below so the launcher and direct builds share it.
    compile_variables = {
        "RUSTC", "RUSTFLAGS", "RUSTDOC", "RUSTDOCFLAGS", "CC", "CXX", "AR",
        "CARGO_INCREMENTAL", "CARGO_ENCODED_RUSTFLAGS", "CARGO_ENCODED_RUSTDOCFLAGS",
    }
    prefixes = (
        "CARGO_PROFILE_", "CARGO_BUILD_", "CARGO_TARGET_", "RUSTC_", "RUSTDOC_",
        "CFLAGS", "CXXFLAGS", "CC_", "CXX_", "AR_", "PKG_CONFIG",
    )
    private_variables = {
        "CARGO_BUILD_JOBS", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR",
    }
    parts.append({key: value for key, value in os.environ.items()
                  if (key in compile_variables or key.startswith(prefixes))
                  and key not in private_variables})
    parts.append({tool: shutil.which(tool) for tool in ("cargo", "rustc", "cc", "c++", "ar", "ld")})
    parts.append((root / "Cargo.lock").read_text())
    return parts


def layer_key(recipe, mode):
    lock = tomllib.loads(recipe[-1])
    for package in lock.get("package", []):
        if "dependencies" in package:
            package["dependencies"].sort()
    if "package" in lock:
        lock["package"].sort(key=lambda package: (package["name"], package["version"], package.get("source", "")))
    cargo_version = subprocess.check_output(["cargo", "-V"], text=True).strip()
    rust_version = subprocess.check_output(["rustc", "-vV"], text=True).strip()
    rust_sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    return digest([*recipe[:-1], lock, cargo_version, rust_version, rust_sysroot, mode])


def build_selection(args):
    packages = set()
    workspace = False
    standard = args[0] != "run"
    target_dir = None
    options = iter(args[1:])
    for option in options:
        if option == "--":
            break
        name, _, value = option.partition("=")
        if name in {"-p", "--package"}:
            packages.add(value or next(options, ""))
        elif name.startswith("-p"):
            packages.add(option[2:])
        elif name in {"--workspace", "--all"}:
            workspace = True
        elif name == "--target-dir":
            target_dir = value or next(options, "")
        elif name in {"-j", "--jobs", "--color", "--exclude", "--bin", "--example", "--test", "--bench"}:
            if not value:
                next(options, None)
            standard &= name in {"-j", "--jobs", "--color"}
        elif (name not in {"--all-targets", "--bins", "--locked", "--offline", "--frozen",
                           "--keep-going", "--timings", "--verbose", "--quiet", "-v", "-vv", "-q"}
              and not re.fullmatch(r"-j[0-9]+", name)):
            standard = False
    if "--bins" in args and (
        args[0] != "build" or packages not in ({"bilibi-web"}, {"bilibi-web", "bilibi-walkthrough-fixture"})
    ):
        standard = False
    return target_dir, standard, workspace, packages


def workspace_metadata(target_dir):
    env = os.environ.copy()
    if target_dir:
        env["CARGO_TARGET_DIR"] = str(Path(target_dir).absolute())
    return json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version=1", "--offline", "--locked"],
        env=env, stderr=subprocess.DEVNULL))


def publication_scope(metadata, standard, workspace, packages):
    if not standard:
        return 0
    members = set(metadata["workspace_members"])
    if not packages:
        return 2 if workspace or members == set(metadata["workspace_default_members"]) else 0
    if workspace:
        return 0
    if packages in ({"bilibi-web"}, {"bilibi-web", "bilibi-walkthrough-fixture"}):
        return 1
    return 0


@contextlib.contextmanager
def layer_lock(directory, operation, name="lock"):
    with (directory / name).open("a") as lock:
        fcntl.flock(lock, operation)
        yield


def published(layer):
    try:
        generation = layer.parent / layer.readlink()
        scope = int(generation.name.split("-", 1)[0])
        return scope, generation.stat().st_mtime
    except FileNotFoundError:
        return 0, 0


def needs_publication(layer, scope):
    previous_scope, refreshed_at = published(layer)
    return scope > previous_scope or (
        scope > 0 and scope == previous_scope and time.time() - refreshed_at >= MAX_AGE_SECONDS
    )


def copy_paths(source, destination, paths):
    subprocess.run(["cp", "--archive", "--reflink=always", "--parents", *map(str, paths),
                    str(destination)], cwd=source, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def can_reflink(target, pool):
    parent = target.parent
    parent.mkdir(parents=True, exist_ok=True)
    if parent.stat().st_dev != pool.stat().st_dev:
        return False
    with tempfile.TemporaryDirectory(prefix="probe-", dir=pool) as source:
        with tempfile.TemporaryDirectory(prefix=".bilibi-probe-", dir=parent) as dest:
            file = Path(source) / "supports-reflinks"
            file.write_bytes(b"Bilibi dependency layer\n")
            result = subprocess.run(["cp", "--reflink=always", str(file), dest],
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            return result.returncode == 0


def empty_target(target):
    return not target.is_symlink() and (not target.exists() or not any(target.iterdir()))


def seed(target, layer):
    with layer_lock(layer.parent, fcntl.LOCK_SH):
        if not layer.is_dir():
            return
        target.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".bilibi-seed-", dir=target.parent) as work:
            stage = Path(work) / "target"
            stage.mkdir()
            copy_paths(layer, stage, ["debug"])
            # A concurrent Cargo invocation can populate the target during copy.
            if empty_target(target):
                stage.rename(target)


def artifact_paths(target, messages):
    paths = set()
    hashes = set()
    for message in messages:
        name = message["package_id"].rsplit("#", 1)[-1].split("@", 1)[0]
        if message["reason"] == "build-script-executed":
            files = [message["out_dir"]]
        elif message["reason"] == "compiler-artifact":
            files = message["filenames"]
        else:
            continue
        for file in files:
            relative = Path(file).relative_to(target)
            if relative.parts[:2] == ("debug", "build") and len(relative.parts) >= 3:
                directory = Path(*relative.parts[:3])
                paths.add(directory)
                paths.add(Path("debug/.fingerprint") / directory.name)
            elif relative.parts[:2] == ("debug", "deps") and len(relative.parts) == 3:
                match = UNIT_HASH.search(relative.name)
                if not match:
                    raise ValueError("Unsupported Cargo artifact name")
                unit_hash = match[1]
                hashes.add(unit_hash)
                paths.add(Path("debug/.fingerprint") / f"{name}-{unit_hash}")
            else:
                raise ValueError("Unsupported Cargo target layout")
    # One pass through deps, including Cargo's .d files for the same units.
    for file in (target / "debug/deps").iterdir():
        match = UNIT_HASH.search(file.name)
        if match and match[1] in hashes:
            paths.add(file.relative_to(target))
    return sorted(paths)


def artifact_snapshot(target, paths, finished_at):
    snapshot = {}
    pending = [target / path for path in paths]
    while pending:
        path = pending.pop()
        info = path.lstat()
        if info.st_ctime_ns > finished_at:
            raise ValueError("Cargo artifacts changed after the build")
        snapshot[path] = (info.st_dev, info.st_ino, info.st_ctime_ns)
        if stat.S_ISDIR(info.st_mode):
            pending.extend(path.iterdir())
    return snapshot


def discard_generations(layer):
    keep = layer.readlink().name if layer.is_symlink() else None
    for generation in layer.parent.iterdir():
        if generation.name != keep and re.fullmatch(r"[12]-[a-z0-9_]+", generation.name):
            shutil.rmtree(generation)


def publish(target, layer, scope, messages, finished_at):
    with layer_lock(layer.parent, fcntl.LOCK_EX, "refresh"):
        if not needs_publication(layer, scope):
            return
        pool = layer.parent.parent
        with layer_lock(pool, fcntl.LOCK_EX):
            if layer.parent.name not in active_recipes(pool):
                return
        paths = artifact_paths(target, messages)
        if not paths:
            return
        original = artifact_snapshot(target, paths, finished_at)
        stage = Path(tempfile.mkdtemp(prefix=f"{scope}-", dir=layer.parent))
        try:
            copy_paths(target, stage, paths)
            if artifact_snapshot(target, paths, finished_at) != original:
                return
            os.utime(stage)
            next_layer = stage / "next"
            next_layer.symlink_to(stage.name)
            with layer_lock(layer.parent, fcntl.LOCK_EX):
                next_layer.replace(layer)
        finally:
            discard_generations(layer)


def register(pool, root, target, mode, key, lock_digest):
    users = pool / "users"
    record = users / digest([str(root), str(target), mode])
    contents = json.dumps([str(root), key, lock_digest])
    with contextlib.suppress(FileNotFoundError):
        if record.read_text() == contents:
            return False
    with layer_lock(pool, fcntl.LOCK_EX):
        users.mkdir(exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="user-", dir=pool) as work:
            stage = Path(work) / "record"
            stage.write_text(contents)
            stage.replace(record)
    return True


def active_recipes(pool):
    active = set()
    for record in (pool / "users").iterdir():
        root, key, lock_digest = json.loads(record.read_text())
        try:
            if digest((Path(root) / "Cargo.lock").read_text()) == lock_digest:
                active.add(key)
                continue
        except FileNotFoundError:
            pass
        record.unlink()
    return active


def prune(pool):
    with layer_lock(pool, fcntl.LOCK_EX):
        active = active_recipes(pool)
    for key in pool.iterdir():
        if key.name in active or not re.fullmatch(r"[0-9a-f]{64}", key.name):
            continue
        layer = key / "current"
        with layer_lock(key, fcntl.LOCK_EX, "refresh"):
            with layer_lock(key, fcntl.LOCK_EX), layer_lock(pool, fcntl.LOCK_EX):
                if key.name in active_recipes(pool):
                    continue
                layer.unlink(missing_ok=True)
            discard_generations(layer)


def trace_build(args):
    command = ["cargo", *args]
    options_end = command.index("--") if "--" in command else len(command)
    command.insert(options_end, "--message-format=json-render-diagnostics")
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True, errors="replace") as process:
        messages = []
        finished_at = 0
        for line in process.stdout:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                print(line, end="", flush=True)
                continue
            if not isinstance(entry, dict):
                continue
            reason = entry.get("reason")
            if reason == "build-finished":
                finished_at = time.time_ns()
            if (reason in {"compiler-artifact", "build-script-executed"}
                and entry.get("package_id", "").startswith(EXTERNAL)):
                messages.append(entry)
        return process.wait(), messages, finished_at


def background(operation):
    try:
        pid = os.fork()
    except OSError:
        return
    if pid == 0:
        try:
            os.setsid()
            with open(os.devnull, "r+b") as null:
                for fd in (0, 1, 2):
                    os.dup2(null.fileno(), fd)
            operation()
        finally:
            os._exit(0)


def prepare_css(root):
    if os.environ.get("BILIBI_DEV_CSS") or not shutil.which("npm"):
        return
    stylesheet = root / ".local/dev/app.css"
    result = subprocess.run([root / "scripts/build-assets.sh", "--output", stylesheet])
    if result.returncode == 0:
        os.environ["BILIBI_DEV_CSS"] = str(stylesheet)


def execute(args):
    if not eligible(args):
        cargo(args)
    root = Path.cwd()
    prepare_css(root)
    if not layers_supported() or os.environ.get("BILIBI_DEPENDENCY_LAYER") == "off":
        cargo(args)
    mode = "build" if args[0] == "run" else args[0]
    try:
        recipe = recipe_identity(root)
        target_dir, *selection = build_selection(args)
        metadata = workspace_metadata(target_dir)
        target = Path(metadata["target_directory"])
        if target != Path(metadata["build_directory"]):
            cargo(args)
        scope = publication_scope(metadata, *selection)
        pool = layer_directory()
        make_private_directory(pool)
        key = layer_key(recipe, mode)
        key_dir = pool / key
        make_private_directory(key_dir)
        changed = register(pool, root, target, mode, key, digest(recipe[-1]))
        layer = key_dir / "current"
        cold = empty_target(target)
        available = layer.is_dir()
        if cold and available:
            with contextlib.suppress(OSError):
                seed(target, layer)
        collect = needs_publication(layer, scope) and (available or can_reflink(target, pool))
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError):
        cargo(args)
    if not collect:
        if changed:
            background(lambda: prune(pool))
        cargo(args)

    code, messages, finished_at = trace_build(args)

    def publish_build():
        with contextlib.suppress(OSError, ValueError, KeyError, subprocess.CalledProcessError):
            if finished_at and layer_key(recipe_identity(root), mode) == key:
                publish(target, layer, scope, messages, finished_at)

    if code == 0:
        if cold and not available:
            publish_build()
        else:
            background(publish_build)
    if changed:
        background(lambda: prune(pool))
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    sys.exit(execute(sys.argv[1:]))
