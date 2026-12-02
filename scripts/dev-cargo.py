#!/usr/bin/env python3
"""Prepare the Platform stylesheet and a private Cargo target for development."""
import contextlib
import fcntl
import filecmp
import hashlib
import json
import os
from pathlib import Path
import re
import select
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import tomllib

RECIPE_VERSION = "4"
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


def input_stamp(root, environment, manifests=(), member_globs=()):
    rustup_home = Path(os.environ.get("RUSTUP_HOME") or Path.home() / ".rustup")
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo")
    tools = [shutil.which(tool) for tool in ("cargo", "rustc")]
    files = [root / name for name in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", "rust-toolchain")]
    files.extend(root / manifest for manifest in manifests)
    files.extend(cargo_config_files(root))
    files.extend([rustup_home / "settings.toml", *(Path(tool) for tool in tools if tool)])
    return digest([environment, str(cargo_home), str(rustup_home), os.environ.get("RUSTUP_TOOLCHAIN"),
                   [(str(path), file_stamp(path)) for path in files], tools,
                   [(str(path), file_stamp(path / "Cargo.toml"))
                    for pattern in member_globs for path in sorted(root.glob(pattern))]])


def checkout_identity(lock_text, toolchain):
    lock = tomllib.loads(lock_text)
    for package in lock.get("package", []):
        if "dependencies" in package:
            package["dependencies"].sort()
    if "package" in lock:
        lock["package"].sort(key=lambda package: (package["name"], package["version"], package.get("source", "")))
    return digest([lock, tomllib.loads(toolchain)])


def resolve_recipe(root, environment, manifests):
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
    manifest_hashes = [(name, hashlib.sha256((root / name).read_bytes()).hexdigest()) for name in manifests]
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    tools = {tool: shutil.which(tool) for tool in ("cargo", "rustc", "cc", "c++", "ar", "ld")}
    recipe = digest([str(cargo_home), baseline, manifest_hashes, configs, environment, tools,
                     cargo_version, rust_version, sysroot])
    return recipe, baseline, sysroot


def target_override(args):
    options = iter(args[1:])
    for option in options:
        if option == "--":
            break
        if option == "--target-dir":
            return next(options, "")
        if option.startswith("--target-dir="):
            return option.split("=", 1)[1]
    return None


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
    pool = layer_directory()
    directory = root / ".local/dev/cargo-layer"
    state_path = directory / (digest([RECIPE_VERSION, target_dir, overrides, environment, str(pool)]) + ".json")
    with contextlib.suppress(FileNotFoundError, ValueError, KeyError):
        state = json.loads(state_path.read_text())
        if state["inputs"] == state_inputs(root, state, environment) and (
            not state["recipe"] or state["installed"] == installed_stamp(state["sysroot"])
        ):
            return state
    inputs = input_stamp(root, environment)
    state = {"inputs": inputs, "recipe": None, "manifests": [], "member_globs": []}
    if not overrides["CARGO_BUILD_BUILD_DIR"]:
        metadata = workspace_metadata(target_dir)
        target = Path(metadata["target_directory"])
        if (Path(metadata["workspace_root"]) == root and target == Path(metadata["build_directory"])
                and not target.is_symlink()):
            members = set(metadata["workspace_members"])
            manifests = sorted({"Cargo.toml", *(str(Path(package["manifest_path"]).relative_to(root))
                                for package in metadata["packages"] if package["id"] in members)})
            workspace = tomllib.loads((root / "Cargo.toml").read_text()).get("workspace", {})
            member_globs = [member for member in workspace.get("members", []) if re.search(r"[*?\[]", member)]
            state.update(manifests=manifests, member_globs=member_globs)
            state["inputs"] = state_inputs(root, state, environment)
            recipe = resolve_recipe(root, environment, manifests)
            if recipe is not None:
                make_private_directory(pool)
                if can_reflink(target, pool):
                    key, baseline, sysroot = recipe
                    state.update(recipe=key, baseline=baseline, sysroot=sysroot,
                                 installed=installed_stamp(sysroot), target=str(target))
    if inputs != input_stamp(root, environment) or state["inputs"] != state_inputs(root, state, environment):
        return {"recipe": None}
    directory.mkdir(parents=True, exist_ok=True)
    write_json(state_path, state)
    return state


def state_inputs(root, state, environment):
    return input_stamp(root, environment, state["manifests"], state["member_globs"])


@contextlib.contextmanager
def layer_lock(directory, operation, name="lock"):
    with (directory / name).open("a") as lock:
        fcntl.flock(lock, operation)
        yield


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


def artifact_paths(target, message):
    name = message["package_id"].rsplit("#", 1)[-1].split("@", 1)[0]
    files = [message["out_dir"]] if message["reason"] == "build-script-executed" else message["filenames"]
    for file in files:
        relative = Path(file).relative_to(target)
        if relative.parts[:2] == ("debug", "build") and len(relative.parts) >= 3:
            directory = Path(*relative.parts[:3])
            yield directory
            yield Path("debug/.fingerprint") / directory.name
        elif relative.parts[:2] == ("debug", "deps") and len(relative.parts) == 3:
            match = UNIT_HASH.search(relative.name)
            if not match:
                raise ValueError("Unsupported Cargo artifact name")
            yield relative
            if relative.suffix in {".rlib", ".rmeta", ".so"}:
                yield relative.with_name(relative.stem.removeprefix("lib") + ".d")
            yield Path("debug/.fingerprint") / f"{name}-{match[1]}"
        else:
            raise ValueError("Unsupported Cargo target layout")


def snapshot(path):
    entries = {}
    pending = [path]
    while pending:
        item = pending.pop()
        info = item.lstat()
        entries[item] = (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)
        if stat.S_ISDIR(info.st_mode):
            pending.extend(item.iterdir())
    return entries


def cargo_lock_owner(target, pid, pidfd):
    if select.select([pidfd], [], [], 0)[0]:
        return None
    with contextlib.suppress(OSError):
        lock_name = ".cargo-build-lock"
        lock = (target / "debug" / lock_name).stat()
        processes = [pid]
        while processes:
            owner = processes.pop()
            proc = Path(f"/proc/{owner}")
            with contextlib.suppress(OSError):
                for fd in (proc / "fd").iterdir():
                    with contextlib.suppress(OSError):
                        if fd.readlink().name != lock_name:
                            continue
                        handle = fd.stat()
                        if (handle.st_dev, handle.st_ino) != (lock.st_dev, lock.st_ino):
                            continue
                        info = (proc / "fdinfo" / fd.name).read_text()
                        if re.search(rf"^lock:\s+\S+\s+FLOCK\s+ADVISORY\s+WRITE\s+{owner}\s", info, re.M):
                            return owner, fd.name, lock.st_dev, lock.st_ino
                children = (proc / "task" / str(owner) / "children").read_text().split()
                processes.extend(map(int, children))
    return None


def observe(target, stream, output, pid, pidfd):
    verified = {}
    pending = set()
    fragment = b""
    finished = False
    while chunk := stream.read1(32768):
        lines = (fragment + chunk).split(b"\n")
        fragment = lines.pop()
        for line in lines:
            try:
                entry = json.loads(line)
            except (ValueError, UnicodeError):
                output.write(line + b"\n")
                continue
            if not isinstance(entry, dict):
                continue
            reason = entry.get("reason")
            if reason == "build-finished":
                finished = entry.get("success") is True
            elif reason == "compiler-message" and entry["message"].get("rendered"):
                output.write(entry["message"]["rendered"].encode())
            elif (reason in {"compiler-artifact", "build-script-executed"}
                  and entry.get("package_id", "").startswith(EXTERNAL)):
                pending.update(path for path in artifact_paths(target, entry) if path not in verified)
        if pending and (owner := cargo_lock_owner(target, pid, pidfd)):
            captured = {}
            for path in pending:
                with contextlib.suppress(FileNotFoundError):
                    captured[path] = snapshot(target / path)
            if cargo_lock_owner(target, pid, pidfd) == owner:
                verified.update(captured)
                pending.difference_update(captured)
    if fragment:
        output.write(fragment)
    return verified if finished and not pending else {}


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
            with layer_lock(key, fcntl.LOCK_EX | fcntl.LOCK_NB, "refresh"):
                with layer_lock(key, fcntl.LOCK_EX):
                    if layer.is_dir():
                        expired = time.time() - key.stat().st_mtime >= RETENTION_SECONDS
                        obsolete = main and json.loads((layer / "coverage.json").read_text())["baseline"] not in {
                            main, baseline,
                        }
                        if expired or obsolete:
                            layer.unlink()
                    else:
                        layer.unlink(missing_ok=True)
                discard_generations(layer)


def same_artifact(first, second):
    if first.is_symlink() or second.is_symlink():
        return first.is_symlink() and second.is_symlink() and first.readlink() == second.readlink()
    if first.is_dir() and second.is_dir():
        names = {entry.name for entry in first.iterdir()}
        return names == {entry.name for entry in second.iterdir()} and all(
            same_artifact(first / name, second / name) for name in names
        )
    return first.is_file() and second.is_file() and filecmp.cmp(first, second, shallow=False)


def publish(layer, target, verified, baseline):
    with layer_lock(layer.parent, fcntl.LOCK_EX, "refresh"):
        previous = set()
        if layer.is_dir():
            manifest = json.loads((layer / "coverage.json").read_text())
            previous = {Path(path) for path in manifest["paths"]}
            if previous.issuperset(verified) and time.time() - layer.stat().st_mtime < MAX_AGE_SECONDS:
                discard_generations(layer)
                return
        if any(snapshot(target / path) != stamp for path, stamp in verified.items()):
            return
        stage = Path(tempfile.mkdtemp(prefix="generation-", dir=layer.parent))
        try:
            copy_paths(target, stage, sorted(verified))
            if any(snapshot(target / path) != stamp for path, stamp in verified.items()):
                return
            if previous - verified.keys():
                if any(not same_artifact(layer / path, stage / path) for path in previous & verified.keys()):
                    return
                copy_paths(layer, stage, sorted(previous - verified.keys()))
            paths = sorted(map(str, previous | verified.keys()))
            (stage / "coverage.json").write_text(json.dumps({"paths": paths, "baseline": baseline}))
            next_layer = stage / "next"
            next_layer.symlink_to(stage.name)
            with layer_lock(layer.parent, fcntl.LOCK_EX):
                next_layer.replace(layer)
        finally:
            discard_generations(layer)
    prune(layer.parent.parent, layer, baseline)


def trace_build(args, root, state, layer):
    command = ["cargo", *args]
    options_end = command.index("--") if "--" in command else len(command)
    command.insert(options_end, "--message-format=json-render-diagnostics")
    with subprocess.Popen(command, stdout=subprocess.PIPE, pipesize=4096) as process:
        status_read, status_write = os.pipe()
        publisher_stdout = os.dup(1)

        def collect():
            os.close(status_write)
            target = Path(state["target"])
            try:
                pidfd = os.pidfd_open(process.pid)
                try:
                    with os.fdopen(publisher_stdout, "wb", buffering=0) as output:
                        verified = observe(target, process.stdout, output, process.pid, pidfd)
                finally:
                    os.close(pidfd)
            except (OSError, ValueError, KeyError):
                with contextlib.suppress(OSError):
                    os.close(publisher_stdout)
                while process.stdout.read(65536):
                    pass
                return
            finally:
                process.stdout.close()
            with os.fdopen(status_read, "rb") as status:
                if status.read(1) != b"+" or not verified:
                    return
            with contextlib.suppress(OSError, ValueError, KeyError, subprocess.CalledProcessError):
                if state_inputs(root, state, compile_environment()) != state["inputs"]:
                    return
                if installed_stamp(state["sysroot"]) != state["installed"]:
                    return
                make_private_directory(layer.parent.parent)
                make_private_directory(layer.parent)
                publish(layer, target, verified, state["baseline"])

        started = background(collect)
        os.close(publisher_stdout)
        os.close(status_read)
        with os.fdopen(status_write, "wb", buffering=0) as status:
            if not started:
                while process.stdout.read(65536):
                    pass
            process.stdout.close()
            code = process.wait()
            if code == 0:
                with contextlib.suppress(BrokenPipeError):
                    status.write(b"+")
            return code


def background(operation):
    try:
        pid = os.fork()
    except OSError:
        return False
    if pid == 0:
        try:
            os.setsid()
            with open(os.devnull, "r+b") as null:
                for fd in (0, 1, 2):
                    os.dup2(null.fileno(), fd)
            operation()
        finally:
            os._exit(0)
    return True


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
        state = private_state(root, target_override(args))
        if not state["recipe"]:
            cargo(args)
        target = Path(state["target"])
        if target.is_symlink():
            cargo(args)
        pool = layer_directory()
        mode = "build" if args[0] == "run" else args[0]
        layer = pool / digest([state["recipe"], mode]) / "current"
        if empty_target(target) and layer.is_dir():
            with contextlib.suppress(OSError, subprocess.CalledProcessError):
                make_private_directory(pool)
                make_private_directory(layer.parent)
                seed(target, layer)
        if args[0] == "run":
            cargo(args)
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError):
        cargo(args)

    code = trace_build(args, root, state, layer)
    return code if code >= 0 else 128 - code


if __name__ == "__main__":
    sys.exit(execute(sys.argv[1:]))
