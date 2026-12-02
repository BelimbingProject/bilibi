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

RECIPE_VERSION = "1"
MAX_AGE_SECONDS = 86400
UNIT_HASH = re.compile(r"-([0-9a-f]{16})(?=\.|$)")
EXTERNAL = ("registry+", "git+")
DEV_COMMANDS = {"build", "clippy", "check", "run"}
UNSUPPORTED = {
    "--all-features", "--no-default-features", "--features", "-F", "--release", "-r", "--profile",
    "--target", "--target-dir", "--manifest-path", "--message-format", "--config",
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
                parts.append(candidate.read_text())
    # Rustup adds its own variables to children of cargo-watch. Key by the
    # resolved toolchain below so the launcher and direct builds share it.
    compile_variables = {
        "RUSTC", "RUSTFLAGS", "RUSTDOC", "RUSTDOCFLAGS", "CC", "CXX", "AR",
        "CARGO_INCREMENTAL", "CARGO_ENCODED_RUSTFLAGS",
    }
    prefixes = (
        "CARGO_PROFILE_", "CARGO_BUILD_", "CARGO_TARGET_", "RUSTC_", "RUSTDOC_",
        "CFLAGS", "CXXFLAGS", "CC_", "CXX_", "AR_", "PKG_CONFIG",
    )
    private_variables = {"CARGO_BUILD_JOBS", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"}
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


def existing_target():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version=1", "--offline", "--locked"],
        stderr=subprocess.DEVNULL))
    target = Path(metadata["target_directory"])
    if target != Path(metadata["build_directory"]):
        return None
    return target


@contextlib.contextmanager
def layer_lock(directory, operation):
    with (directory / "lock").open("a") as lock:
        fcntl.flock(lock, operation | fcntl.LOCK_NB)
        yield


def current(layer):
    return layer.is_dir() and time.time() - layer.stat().st_mtime < MAX_AGE_SECONDS


def copy_paths(source, destination, paths):
    subprocess.run(["cp", "--archive", "--reflink=always", "--parents", *map(str, paths),
                    str(destination)], cwd=source, check=True,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def can_reflink(target, pool):
    parent = target.parent
    if not parent.is_dir() or parent.stat().st_dev != pool.stat().st_dev:
        return False
    with tempfile.TemporaryDirectory(prefix="probe-", dir=pool) as source:
        with tempfile.TemporaryDirectory(prefix=".bilibi-probe-", dir=parent) as dest:
            file = Path(source) / "supports-reflinks"
            file.write_bytes(b"Bilibi dependency layer\n")
            result = subprocess.run(["cp", "--reflink=always", str(file), dest],
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            return result.returncode == 0


def seed(target, layer):
    if target.is_symlink() or (target.exists() and any(target.iterdir())):
        return
    with layer_lock(layer.parent, fcntl.LOCK_SH):
        if not current(layer):
            return
        target.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".bilibi-seed-", dir=target.parent) as work:
            stage = Path(work) / "target"
            stage.mkdir()
            copy_paths(layer, stage, ["debug"])
            # A concurrent Cargo invocation can populate the target during copy.
            if not target.is_symlink() and (not target.exists() or not any(target.iterdir())):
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


@contextlib.contextmanager
def cargo_locks(target):
    with contextlib.ExitStack() as locks:
        for name in (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"):
            path = target / "debug" / name
            if path.is_file():
                lock = locks.enter_context(path.open("rb"))
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def publish(target, layer, messages):
    with layer_lock(layer.parent, fcntl.LOCK_EX):
        if current(layer):
            return
        with cargo_locks(target):
            paths = artifact_paths(target, messages)
            if not paths:
                return
            with tempfile.TemporaryDirectory(prefix="publish-", dir=layer.parent) as work:
                stage = Path(work) / "target"
                stage.mkdir()
                copy_paths(target, stage, paths)
                if layer.is_dir():
                    layer.rename(Path(work) / "old")
                stage.rename(layer)


def prune(directory):
    """Retire old generations without touching active readers or publishers."""
    for key in directory.iterdir():
        if not re.fullmatch(r"[0-9a-f]{64}", key.name) or not key.is_dir() or key.is_symlink():
            continue
        generation = key / "target"
        with contextlib.suppress(OSError), layer_lock(key, fcntl.LOCK_EX):
            if generation.is_dir() and time.time() - generation.stat().st_mtime >= 7 * MAX_AGE_SECONDS:
                shutil.rmtree(generation)


def trace_build(args):
    command = ["cargo", *args]
    options_end = command.index("--") if "--" in command else len(command)
    command.insert(options_end, "--message-format=json-render-diagnostics")
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True, errors="replace") as process:
        messages = []
        for line in process.stdout:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                print(line, end="", flush=True)
                continue
            if (isinstance(entry, dict)
                and entry.get("reason") in {"compiler-artifact", "build-script-executed"}
                and entry.get("package_id", "").startswith(EXTERNAL)
            ):
                messages.append(entry)
        return process.wait(), messages


def mark(target, mode, recipe, refreshed_at):
    # A stamp belongs to this target; a newly created target has no fast path.
    stamp = target / f".bilibi-layer-{mode}"
    with tempfile.TemporaryDirectory(prefix=".bilibi-stamp-", dir=target) as work:
        staged = Path(work) / "stamp"
        staged.write_text(f"{recipe} {int(refreshed_at + MAX_AGE_SECONDS)}\n")
        staged.replace(stamp)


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
        stamp_key = digest(recipe)
        guess = Path(os.environ.get("CARGO_TARGET_DIR") or root / "target")
        stamp = guess / f".bilibi-layer-{mode}"
        if stamp.is_file():
            stamp_fields = stamp.read_text().split()
            if (len(stamp_fields) == 2 and stamp_fields[0] == stamp_key
                    and stamp_fields[1].isdigit() and time.time() < int(stamp_fields[1])):
                cargo(args)
        target = existing_target()
        if target is None:
            cargo(args)
        pool = layer_directory()
        make_private_directory(pool)
        key_dir = pool / layer_key(recipe, mode)
        make_private_directory(key_dir)
        layer = key_dir / "target"
        if current(layer):
            seed(target, layer)
            if (target / "debug").is_dir():
                mark(target, mode, stamp_key, layer.stat().st_mtime)
            cargo(args)
        if not can_reflink(target, pool):
            if target.is_dir():
                mark(target, mode, stamp_key, time.time())
            cargo(args)
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError):
        cargo(args)
    # Publish from the Platform build or full lint recipe. A small example
    # build could otherwise fill an empty cache with just a few units.
    builds_platform = args[0] == "build" and (
        "bilibi-web" in args or "--package=bilibi-web" in args or "--workspace" in args
    )
    checks_workspace = mode in {"check", "clippy"} and "--workspace" in args
    if not (builds_platform or checks_workspace):
        cargo(args)
    code, messages = trace_build(args)
    if code == 0:
        try:
            # An unlocked build may have changed dependency resolution.
            recipe = recipe_identity(root)
            new_layer = pool / layer_key(recipe, mode) / "target"
            make_private_directory(new_layer.parent)
            publish(target, new_layer, messages)
            if new_layer.is_dir():
                mark(target, mode, digest(recipe), new_layer.stat().st_mtime)
            prune(pool)
        except (OSError, ValueError, KeyError, subprocess.CalledProcessError):
            # The actual build succeeded, even on a filesystem without reflinks.
            pass
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    sys.exit(execute(sys.argv[1:]))
