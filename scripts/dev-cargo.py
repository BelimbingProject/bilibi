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

RECIPE_VERSION = "3"
RETENTION_SECONDS = 3 * 86400
MAX_AGE_SECONDS = 86400
UNIT_HASH = re.compile(r"-([0-9a-f]{16})(?=\.|$)")
EXTERNAL = ("registry+", "git+")
DEV_COMMANDS = {"build", "clippy", "check", "run"}
UNSUPPORTED = {
    "--all-features", "--no-default-features", "--features", "-F", "--release", "-r", "--profile",
    "--target", "--manifest-path", "--message-format", "--config",
    "--help", "-h", "--fix", "--artifact-dir", "--out-dir", "--lockfile-path",
    "--build-plan", "--unit-graph",
}


def cargo(args):
    os.execvp("cargo", ["cargo", *args])


def eligible(args):
    if not args or args[0] not in DEV_COMMANDS:
        return False
    for argument in args[1:]:
        if argument == "--":
            break
        if (argument.split("=", 1)[0] in UNSUPPORTED or argument.startswith(("-Z", "-F"))
                or (re.fullmatch(r"-[qvrh]+", argument) and {"r", "h"}.intersection(argument))):
            return False
    return True


def layer_directory():
    cache_home = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    return cache_home.absolute() / "bilibi" / f"dev-dependencies-v{RECIPE_VERSION}"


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


def cargo_config_files(root):
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    directories = [cargo_home, *(parent / ".cargo" for parent in [*reversed(root.parents), root])]
    return [directory / name for directory in directories for name in ("config", "config.toml")]


def compile_environment():
    names = {
        "RUSTC", "RUSTFLAGS", "RUSTDOC", "RUSTDOCFLAGS", "CC", "CXX", "AR",
        "CARGO_INCREMENTAL", "CARGO_ENCODED_RUSTFLAGS", "CARGO_ENCODED_RUSTDOCFLAGS",
    }
    prefixes = (
        "CARGO_PROFILE_", "CARGO_BUILD_", "CARGO_TARGET_", "RUSTC_", "RUSTDOC_",
        "CFLAGS", "CXXFLAGS", "CC_", "CXX_", "AR_", "PKG_CONFIG",
    )
    ignored = {"CARGO_BUILD_JOBS", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"}
    return {key: value for key, value in os.environ.items()
            if (key in names or key.startswith(prefixes)) and key not in ignored}


def file_stamp(path):
    try:
        info = path.stat()
        return [info.st_dev, info.st_ino, info.st_mtime_ns, info.st_ctime_ns, info.st_size]
    except FileNotFoundError:
        return None


def installed_stamp(sysroot):
    return [file_stamp(Path(sysroot) / "bin" / tool) for tool in ("cargo", "rustc", "clippy-driver")]


def input_stamp(root, environment):
    rustup_home = Path(os.environ.get("RUSTUP_HOME") or Path.home() / ".rustup")
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    tools = [shutil.which(tool) for tool in ("cargo", "rustc")]
    files = [root / name for name in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", "rust-toolchain")]
    files.extend(cargo_config_files(root))
    files.extend([rustup_home / "settings.toml", *(Path(tool) for tool in tools if tool)])
    return digest([environment, str(cargo_home), str(rustup_home), os.environ.get("RUSTUP_TOOLCHAIN"),
                   [(str(path), file_stamp(path)) for path in files], tools])


def checkout_identity(lock_text, toolchain):
    lock = tomllib.loads(lock_text)
    for package in lock.get("package", []):
        if "dependencies" in package:
            package["dependencies"].sort()
    if "package" in lock:
        lock["package"].sort(key=lambda package: (package["name"], package["version"], package.get("source", "")))
    return digest([lock, tomllib.loads(toolchain)])


def resolve_recipe(root, environment):
    custom_compiler = {"RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "CARGO_BUILD_RUSTC",
                       "CARGO_BUILD_RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"}
    if custom_compiler.intersection(environment) or "CARGO_BUILD_TARGET" in environment:
        return None
    configs = []
    for candidate in cargo_config_files(root):
        if not candidate.is_file():
            continue
        config = tomllib.loads(candidate.read_text())
        build = config.get("build", {})
        if "include" in config or any(key in build for key in (
            "rustc", "rustc-wrapper", "rustc-workspace-wrapper", "target", "build-dir"
        )):
            return None
        for key in ("target-dir", "jobs"):
            build.pop(key, None)
        if not build:
            config.pop("build", None)
        if config:
            configs.append(config)
    baseline = checkout_identity((root / "Cargo.lock").read_text(), (root / "rust-toolchain.toml").read_text())
    cargo_version = subprocess.check_output(["cargo", "-V"], text=True).strip()
    rust_version = subprocess.check_output(["rustc", "-vV"], text=True).strip()
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    profiles = tomllib.loads((root / "Cargo.toml").read_text()).get("profile", {})
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    tools = {tool: shutil.which(tool) for tool in ("cargo", "rustc", "cc", "c++", "ar", "ld")}
    recipe = digest([str(cargo_home), baseline, profiles, configs, environment, tools,
                     cargo_version, rust_version, sysroot])
    return recipe, baseline, sysroot


def build_selection(args):
    mode = "build" if args[0] == "run" else args[0]
    target_dir = None
    command = [mode]
    selection = [mode]
    options = iter(args[1:])
    for option in options:
        if option == "--":
            if args[0] != "run":
                trailing = [option, *options]
                command.extend(trailing)
                selection.extend(trailing)
            break
        name, equals, value = option.partition("=")
        if name == "--target-dir":
            target_dir = value if equals else next(options, "")
            continue
        command.append(option)
        if name in {"-j", "--jobs", "--color"}:
            if not equals:
                command.append(next(options, ""))
        elif (name not in {"--locked", "--offline", "--frozen", "--quiet", "--verbose",
                           "--keep-going", "--timings", "-q", "-v", "-vv"}
              and not re.fullmatch(r"-j[0-9]+", name)):
            selection.append(option)
    return target_dir, command, digest(selection)


def workspace_metadata(target_dir):
    env = os.environ.copy()
    if target_dir:
        env["CARGO_TARGET_DIR"] = str(Path(target_dir).absolute())
    return json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version=1", "--offline", "--locked"],
        env=env, stderr=subprocess.DEVNULL))


def write_json(path, value):
    with tempfile.TemporaryDirectory(prefix="state-", dir=path.parent) as work:
        staged = Path(work) / "state"
        staged.write_text(json.dumps(value))
        staged.replace(path)


def private_state(root, target_dir):
    overrides = {name: os.environ.get(name) for name in (
        "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")}
    environment = compile_environment()
    inputs = input_stamp(root, environment)
    pool = layer_directory()
    directory = root / ".local/dev/cargo-layer"
    state_path = directory / (digest([RECIPE_VERSION, target_dir, overrides, environment, str(pool)]) + ".json")
    with contextlib.suppress(FileNotFoundError, ValueError, KeyError):
        state = json.loads(state_path.read_text())
        if state["inputs"] == inputs and (
            not state["recipe"] or state["installed"] == installed_stamp(state["sysroot"])
        ):
            return state
    state = {"inputs": inputs, "recipe": None}
    recipe = resolve_recipe(root, environment)
    if recipe is not None and not overrides["CARGO_BUILD_BUILD_DIR"]:
        metadata = workspace_metadata(target_dir)
        target = Path(metadata["target_directory"])
        if target == Path(metadata["build_directory"]) and not target.is_symlink():
            make_private_directory(pool)
            if can_reflink(target, pool):
                key, baseline, sysroot = recipe
                state.update(recipe=key, baseline=baseline, sysroot=sysroot,
                             installed=installed_stamp(sysroot), target=str(target))
    if inputs != input_stamp(root, environment):
        return {"recipe": None}
    directory.mkdir(parents=True, exist_ok=True)
    write_json(state_path, state)
    return state


@contextlib.contextmanager
def layer_lock(directory, operation, name="lock"):
    with (directory / name).open("a") as lock:
        fcntl.flock(lock, operation)
        yield


def due(marker):
    try:
        return time.time() - marker.stat().st_mtime >= MAX_AGE_SECONDS
    except FileNotFoundError:
        return True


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
                os.utime(layer.parent)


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


def discard_generations(layer):
    keep = layer.readlink().name if layer.is_symlink() else None
    for generation in layer.parent.glob("generation-*"):
        if generation.name != keep:
            shutil.rmtree(generation)


def main_identity():
    if not Path(".git").exists():
        return None
    for ref in ("refs/remotes/origin/main", "refs/heads/main"):
        try:
            files = [subprocess.check_output(["git", "show", f"{ref}:{file}"], text=True,
                                             stderr=subprocess.DEVNULL)
                     for file in ("Cargo.lock", "rust-toolchain.toml")]
            return checkout_identity(*files)
        except (subprocess.CalledProcessError, ValueError):
            continue
    return None


def prune(pool, used_layer, baseline):
    main = main_identity()
    for key in pool.iterdir():
        if key == used_layer.parent or not re.fullmatch(r"[0-9a-f]{64}", key.name):
            continue
        layer = key / "current"
        with contextlib.suppress(OSError, ValueError, KeyError):
            with (layer_lock(key, fcntl.LOCK_EX | fcntl.LOCK_NB, "refresh"),
                  layer_lock(key, fcntl.LOCK_EX)):
                expired = time.time() - key.stat().st_mtime >= RETENTION_SECONDS
                obsolete = main and json.loads((layer / "coverage.json").read_text())["baseline"] not in {
                    main, baseline,
                }
                if not expired and not obsolete:
                    continue
                layer.unlink()
            discard_generations(layer)


def trace_build(args, target):
    command = ["cargo", *args]
    options_end = command.index("--") if "--" in command else len(command)
    command[options_end:options_end] = ["--target-dir", str(target), "--message-format=json-render-diagnostics"]
    if not {"--locked", "--frozen"}.intersection(command[:options_end]):
        command.insert(options_end, "--locked")
    with subprocess.Popen(command, stdout=subprocess.PIPE, text=True, errors="replace") as process:
        messages = []
        for line in process.stdout:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue
            if (isinstance(entry, dict)
                and entry.get("reason") in {"compiler-artifact", "build-script-executed"}
                and entry.get("package_id", "").startswith(EXTERNAL)):
                messages.append(entry)
        if process.wait():
            return []
        return messages


def refresh(root, layer, state, args, selection, marker):
    with layer_lock(layer.parent, fcntl.LOCK_EX, "refresh"):
        manifest = {"paths": [], "selections": [], "baseline": state["baseline"]}
        if layer.is_dir():
            manifest = json.loads((layer / "coverage.json").read_text())
            if selection in manifest["selections"] and not due(layer):
                marker.touch()
                os.utime(marker, ns=(layer.stat().st_mtime_ns,) * 2)
                return
        if input_stamp(root, compile_environment()) != state["inputs"]:
            return
        with tempfile.TemporaryDirectory(prefix=".bilibi-refresh-", dir=state["target"]) as work:
            target = Path(work).resolve()
            if layer.is_dir():
                copy_paths(layer, target, ["debug"])
            messages = trace_build(args, target)
            if not messages or input_stamp(root, compile_environment()) != state["inputs"]:
                return
            if installed_stamp(state["sysroot"]) != state["installed"]:
                return
            paths = set(map(Path, manifest["paths"])) | set(artifact_paths(target, messages))
            stage = Path(tempfile.mkdtemp(prefix="generation-", dir=layer.parent))
            try:
                copy_paths(target, stage, sorted(paths))
                manifest["paths"] = sorted(map(str, paths))
                manifest["selections"] = sorted(set(manifest["selections"]) | {selection})
                (stage / "coverage.json").write_text(json.dumps(manifest))
                next_layer = stage / "next"
                next_layer.symlink_to(stage.name)
                with layer_lock(layer.parent, fcntl.LOCK_EX):
                    next_layer.replace(layer)
                marker.touch()
            finally:
                discard_generations(layer)
    prune(layer.parent.parent, layer, state["baseline"])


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
    try:
        target_dir, command, selection = build_selection(args)
        state = private_state(root, target_dir)
        if not state["recipe"]:
            cargo(args)
        target = Path(state["target"])
        if target.is_symlink():
            cargo(args)
        pool = layer_directory()
        key = digest([state["recipe"], command[0]])
        layer = pool / key / "current"
        marker = root / ".local/dev/cargo-layer" / digest([str(pool), key, selection])
        cold = empty_target(target)
        if cold and layer.is_dir():
            with contextlib.suppress(OSError, subprocess.CalledProcessError):
                make_private_directory(pool)
                make_private_directory(layer.parent)
                seed(target, layer)
        if args[0] == "run" or (not due(marker) and (not cold or layer.is_dir())):
            cargo(args)
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError):
        cargo(args)

    code = subprocess.call(["cargo", *args])
    if code == 0:
        def maintain():
            with contextlib.suppress(OSError, ValueError, KeyError, subprocess.CalledProcessError):
                os.nice(10)
                make_private_directory(pool)
                make_private_directory(layer.parent)
                refresh(root, layer, state, command, selection, marker)

        background(maintain)
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    sys.exit(execute(sys.argv[1:]))
