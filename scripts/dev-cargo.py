#!/usr/bin/env python3
"""Prepare the Platform stylesheet and a private Cargo target for development."""
import contextlib
import fcntl
from fnmatch import fnmatchcase
import hashlib
from itertools import takewhile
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

RECIPE_VERSION = "8"
MAX_GENERATIONS = 3
RETENTION_SECONDS = 3 * 86400
MAX_AGE_SECONDS = 86400
FAILURE_COOLDOWN_SECONDS = 6 * 3600
UNIT_HASH = re.compile(r"-([0-9a-f]{16})(?=\.|$)")
EXTERNAL = ("registry+", "git+")
DEV_COMMANDS = {"build", "clippy", "check", "run"}
UNSUPPORTED = {
    "--all-features", "--no-default-features", "--features", "-F", "--release", "-r", "--profile",
    "--target", "--manifest-path", "--config",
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
    checkout = checkout_identity((root / "Cargo.lock").read_text(), (root / "rust-toolchain.toml").read_text())
    cargo_version = subprocess.check_output(["cargo", "-V"], text=True).strip()
    rust_version = subprocess.check_output(["rustc", "-vV"], text=True).strip()
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    manifest_hashes = [(name, hashlib.sha256((root / name).read_bytes()).hexdigest()) for name in manifests]
    cargo_home = Path(os.environ.get("CARGO_HOME") or Path.home() / ".cargo").resolve()
    tools = {tool: shutil.which(tool) for tool in ("cargo", "rustc", "cc", "c++", "ar", "ld")}
    generation = digest([checkout, cargo_version, rust_version, sysroot])
    recipe = digest([generation, str(cargo_home), manifest_hashes, configs, environment, tools])
    return generation, recipe, sysroot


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


def job_override(args):
    jobs = None
    options = iter(args[1:])
    for option in options:
        if option == "--":
            break
        if option == "--jobs" or re.fullmatch(r"-[qv]*j", option):
            jobs = next(options, None)
        elif option.startswith("--jobs="):
            jobs = option.split("=", 1)[1]
        elif match := re.fullmatch(r"-[qv]*j=?(.+)", option):
            jobs = match[1]
    return jobs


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
                    generation, key, sysroot = recipe
                    state.update(generation=generation, recipe=key, sysroot=sysroot,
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


def seed(target, layer, marker):
    with layer_lock(layer.parent.parent, fcntl.LOCK_SH):
        if not layer.is_dir():
            return
        debug = target / "debug"
        if debug.is_symlink():
            return
        debug.mkdir(parents=True, exist_ok=True)
        with (layer_lock(debug, fcntl.LOCK_SH | fcntl.LOCK_NB, ".cargo-lock"),
              layer_lock(debug, fcntl.LOCK_EX | fcntl.LOCK_NB, ".cargo-build-lock")):
            if marker.exists():
                return
            units = json.loads((layer / "units.json").read_text())
            missing = []
            for fingerprint, artifacts in units.items():
                unit = [*(Path(artifact) for artifact in artifacts), Path(fingerprint)]
                if any((target / path.parent).is_symlink() for path in unit):
                    continue
                # A unit is never mixed: it is kept whole, or replaced whole from the layer.
                present = [os.path.lexists(target / path) for path in unit]
                if not all(present):
                    missing.append(unit)
            if missing:
                with tempfile.TemporaryDirectory(prefix=".bilibi-seed-", dir=target.parent) as work:
                    stage = Path(work)
                    copy_paths(layer, stage, sorted({path for unit in missing for path in unit}))
                    for unit in missing:
                        for path in unit:
                            destination = target / path
                            destination.parent.mkdir(parents=True, exist_ok=True)
                            if destination.is_symlink() or destination.is_file():
                                destination.unlink()
                            elif destination.is_dir():
                                shutil.rmtree(destination)
                            (stage / path).rename(destination)
                os.utime(layer, follow_symlinks=False)
            marker.touch()


def artifact_paths(target, message):
    name = message["package_id"].rsplit("#", 1)[-1].split("@", 1)[0]
    files = [message["out_dir"]] if message["reason"] == "build-script-executed" else message["filenames"]
    for file in files:
        relative = Path(file).relative_to(target)
        if relative.parts[:2] == ("debug", "build") and len(relative.parts) >= 3:
            directory = Path(*relative.parts[:3])
            yield Path("debug/.fingerprint") / directory.name, {directory}
        elif relative.parts[:2] == ("debug", "deps") and len(relative.parts) == 3:
            if message.get("executable") == file:
                continue
            match = UNIT_HASH.search(relative.name)
            if not match:
                raise ValueError("Unsupported Cargo artifact name")
            paths = {relative}
            if relative.suffix in {".rlib", ".rmeta", ".so"}:
                paths.add(relative.with_name(relative.stem.removeprefix("lib") + ".d"))
            yield Path("debug/.fingerprint") / f"{name}-{match[1]}", paths
        else:
            raise ValueError("Unsupported Cargo target layout")


def discard_generations(layer):
    keep = layer.readlink().name if layer.is_symlink() else None
    for generation in layer.parent.glob("generation-*"):
        if generation.name != keep:
            shutil.rmtree(generation)


def last_used(layers):
    return max((layer.lstat().st_mtime_ns for layer in layers if layer.is_dir()), default=None)


def prune(pool):
    generations = {}
    for generation in pool.iterdir():
        if not re.fullmatch(r"[0-9a-f]{64}", generation.name):
            continue
        layers = [slot / "current" for slot in generation.iterdir()
                  if re.fullmatch(r"[0-9a-f]{64}", slot.name)]
        generations[generation] = layers
        for layer in layers:
            with contextlib.suppress(OSError):
                if not layer.is_dir():
                    layer.unlink(missing_ok=True)
                discard_generations(layer)
    expired_before = time.time_ns() - RETENTION_SECONDS * 10**9
    while True:
        completed = sorted((stamp, generation) for generation, layers in generations.items()
                           if (stamp := last_used(layers)) is not None)
        if not completed:
            return
        stamp, generation = completed[0]
        if len(completed) <= MAX_GENERATIONS and stamp > expired_before:
            return
        layers = generations[generation]
        with layer_lock(generation, fcntl.LOCK_EX):
            if last_used(layers) != stamp:
                continue
            for layer in layers:
                layer.unlink(missing_ok=True)
        for layer in layers:
            discard_generations(layer)


def needs_refresh(layer):
    try:
        return time.time() - layer.stat().st_mtime >= MAX_AGE_SECONDS
    except FileNotFoundError:
        return True


def producer_jobs(root, override):
    jobs = override if override is not None else os.environ.get("CARGO_BUILD_JOBS")
    if jobs is None:
        for file in reversed(cargo_config_files(root)):
            if not file.is_file() or (file.name == "config.toml" and file.with_name("config").is_file()):
                continue
            jobs = tomllib.loads(file.read_text()).get("build", {}).get("jobs")
            if jobs is not None:
                break
    return max(1, min(2, int(jobs))) if jobs not in (None, "default") else 2


def canonical_build(mode, target, jobs):
    command = ["ionice", "-c", "3", "cargo", mode, "--workspace", "--locked",
               "--offline", "--color=never", "--target-dir", str(target),
               "--message-format=json-render-diagnostics", f"--jobs={jobs}"]
    # Keep the build layer refresh from linking the walkthrough examples.
    if mode != "build":
        command.append("--all-targets")
    with tempfile.TemporaryFile() as diagnostics, subprocess.Popen(
        command, stdout=subprocess.PIPE, stderr=diagnostics,
    ) as process:
        messages = []
        for line in process.stdout:
            try:
                entry = json.loads(line)
            except (ValueError, UnicodeError):
                continue
            if (isinstance(entry, dict)
                and entry.get("reason") in {"compiler-artifact", "build-script-executed"}
                and entry.get("package_id", "").startswith(EXTERNAL)):
                messages.append(entry)
        if process.wait() != 0:
            diagnostics.seek(0)
            error = diagnostics.read().decode(errors="replace")
            if (re.search(r"(?m)^\s*(?:error: )?attempting to make an HTTP request, but --offline was specified$", error)
                    or re.search(r"(?m)^\s*(?:error: )?can't checkout from '.+': you are in the offline mode \(--offline\)$", error)
                    or ("no matching package named" in error and "using offline mode (--offline)" in error)):
                return None
            return {}
    units = {}
    for entry in messages:
        for fingerprint, paths in artifact_paths(target, entry):
            units.setdefault(fingerprint, set()).update(paths)
    return units


def refresh(root, state, layer, mode, jobs):
    generation = layer.parent.parent
    pool = generation.parent
    make_private_directory(pool)
    with layer_lock(pool, fcntl.LOCK_EX | fcntl.LOCK_NB, "refresh"):
        make_private_directory(generation)
        make_private_directory(layer.parent)
        if not needs_refresh(layer):
            return
        failed = layer.parent / "failed"
        with contextlib.suppress(FileNotFoundError):
            if time.time() - failed.stat().st_mtime < FAILURE_COOLDOWN_SECONDS:
                return
        environment = compile_environment()
        if state_inputs(root, state, environment) != state["inputs"]:
            return
        try:
            stage = Path(tempfile.mkdtemp(prefix="generation-", dir=layer.parent))
            target = stage / "producer"
            target.mkdir(mode=0o700)
            if layer.is_dir():
                copy_paths(layer, target, ["debug"])
            units = canonical_build(mode, target, jobs)
            if units is None:
                return
            if not units:
                failed.touch()
                return
            if state_inputs(root, state, environment) != state["inputs"]:
                return
            if installed_stamp(state["sysroot"]) != state["installed"]:
                return
            paths = {path for fingerprint, artifacts in units.items() for path in (fingerprint, *artifacts)}
            copy_paths(target, stage, sorted(paths))
            (stage / "units.json").write_text(json.dumps({
                str(fingerprint): sorted(map(str, artifacts)) for fingerprint, artifacts in units.items()
            }))
            shutil.rmtree(target)
            next_layer = stage / "next"
            next_layer.symlink_to(stage.name)
            with layer_lock(generation, fcntl.LOCK_EX):
                next_layer.replace(layer)
            failed.unlink(missing_ok=True)
        except (OSError, ValueError, KeyError, subprocess.CalledProcessError):
            failed.touch()
            return
        finally:
            discard_generations(layer)
        prune(pool)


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


def selects_ui(args):
    selected, excluded = [], []
    workspace = False
    include_dev = False
    options = takewhile(lambda option: option != "--", args[1:])
    for option in options:
        flag, equals, value = option.partition("=")
        if flag in {"--workspace", "--all"}:
            workspace = True
        elif flag in {"--package", "--exclude"}:
            (selected if flag == "--package" else excluded).append(value if equals else next(options, ""))
        elif match := re.fullmatch(r"-[qv]*p(.*)", option):
            selected.append(match[1].removeprefix("=") if match[1] else next(options, ""))
        elif flag in {"--all-targets", "--test", "--tests", "--example", "--examples", "--bench", "--benches"}:
            include_dev = True

    try:
        metadata = workspace_metadata(None)
    except (OSError, ValueError, subprocess.CalledProcessError):
        return True
    packages = {package["id"]: package for package in metadata["packages"]}
    by_path = {str(Path(package["manifest_path"]).parent): id_ for id_, package in packages.items()}

    def matching(spec):
        name, _, version = spec.replace(":", "@", 1).partition("@")
        return {id_ for id_, package in packages.items()
                if spec == id_ or (fnmatchcase(package["name"], name)
                                   and (not version or package["version"] == version))}

    roots = set(metadata["workspace_members"] if workspace else metadata["workspace_default_members"])
    if selected and not workspace:
        roots = set()
        for spec in selected:
            matches = matching(spec)
            if not matches:
                return True  # Leave other Cargo package ID forms to Cargo.
            roots.update(matches)
    for spec in excluded:
        roots.difference_update(matching(spec))

    pending = list(roots)
    seen = set()
    while pending:
        id_ = pending.pop()
        if id_ in seen:
            continue
        seen.add(id_)
        package = packages[id_]
        if package["name"] == "bilibi-ui":
            return True
        for dependency in package["dependencies"]:
            path = dependency.get("path")
            if path and (dependency["kind"] != "dev" or (include_dev and id_ in roots)):
                if path not in by_path:
                    return True
                pending.append(by_path[path])
    return False


def prepare_css(root, args):
    if os.environ.get("BILIBI_DEV_CSS") or os.environ.get("BILIBI_DEV_ASSETS") or not shutil.which("npm"):
        return
    if not selects_ui(args):
        return
    stylesheet = root / ".local/dev/app.css"
    result = subprocess.run([root / "scripts/build-assets.sh", "--output", stylesheet])
    if result.returncode == 0:
        os.environ["BILIBI_DEV_CSS"] = str(stylesheet)


def has_custom_linker(root):
    if os.environ.get("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER"):
        return True
    env_flags = " ".join(
        os.environ.get(name, "")
        for name in (
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
        )
    )
    if "-fuse-ld=" in env_flags or "linker=" in env_flags:
        return True
    for candidate in cargo_config_files(root):
        if not candidate.is_file():
            continue
        with contextlib.suppress(OSError, ValueError):
            target = tomllib.loads(candidate.read_text()).get("target", {}).get("x86_64-unknown-linux-gnu", {})
            if target.get("linker"):
                return True
            rustflags = target.get("rustflags", [])
            flags_text = " ".join(rustflags) if isinstance(rustflags, list) else str(rustflags)
            if "-fuse-ld=" in flags_text or "linker=" in flags_text:
                return True
    return False


def hint_fast_linker(root):
    if (
        not sys.platform.startswith("linux")
        or os.uname().machine != "x86_64"
        or os.environ.get("CI")
        or os.environ.get("GITHUB_ACTIONS") == "true"
        or not sys.stderr.isatty()
        or not shutil.which("mold")
    ):
        return
    marker = layer_directory().parent / "mold-hint-shown"
    if marker.exists() or has_custom_linker(root):
        return
    print(
        "bilibi: mold is installed. To speed up linking for all Cargo builds, add to ~/.cargo/config.toml:\n"
        "  [target.x86_64-unknown-linux-gnu]\n"
        '  rustflags = ["-C", "link-arg=-fuse-ld=mold"]',
        file=sys.stderr,
    )
    with contextlib.suppress(OSError):
        marker.parent.mkdir(parents=True, exist_ok=True)
        marker.touch()


def execute(args):
    if not eligible(args):
        cargo(args)
    root = Path.cwd()
    hint_fast_linker(root)
    prepare_css(root, args)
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
        key = digest([state["recipe"], mode])
        generation = pool / state["generation"]
        layer = generation / key / "current"
        marker = target / "debug" / f".bilibi-seeded-{key}"
        if marker.exists():
            cargo(args)
        if layer.is_dir():
            with contextlib.suppress(OSError, subprocess.CalledProcessError):
                make_private_directory(pool)
                make_private_directory(generation)
                make_private_directory(layer.parent)
                seed(target, layer, marker)
        # The canonical build includes the UI even when the caller's build does not.
        if os.environ.get("BILIBI_DEV_CSS") and needs_refresh(layer):
            def maintain():
                with contextlib.suppress(OSError, ValueError, KeyError, subprocess.CalledProcessError):
                    os.setpriority(os.PRIO_PROCESS, 0, 19)
                    refresh(root, state, layer, mode, producer_jobs(root, job_override(args)))

            background(maintain)
    except (OSError, subprocess.CalledProcessError, ValueError, KeyError):
        pass
    cargo(args)


if __name__ == "__main__":
    execute(sys.argv[1:])
