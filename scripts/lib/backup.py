#!/usr/bin/env python3
"""Backups of one Bilibi instance: take, list, open and restore.

scripts/lib/backup.sh runs it as root; docs/backup-and-restore.md is the guide.

One backup is one finished folder, /var/backups/bilibi/<instance>/<UTC time>/:

    database.dump   PostgreSQL's own custom-format dump
    env             the instance's settings, with the keys that open its secrets
    files/<root>/   uploads and documents, by the folder they came from
    files.json      every file with its size, time and SHA-256
    manifest.json   what is inside, written last

A finished folder never changes, and a file that did not change since the
backup before is a hard link to it. So a destination off the server can copy a
finished folder as it is, and skip each file whose SHA-256 it already holds.

A backup counts as good only after its dump was restored into a scratch
database and every table there has the rows the live one had at that moment.
Scratch databases have a dot in their name, which no instance name can.
"""
import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import uuid
from urllib.parse import unquote, urlsplit

HOME = Path("/var/backups/bilibi")
NAME = re.compile(r"\d{4}-\d{2}-\d{2}T\d{6}Z")
FORMAT = 1
BEFORE_RESTORE = "before a restore"
# Lines of env. A restore takes the keys from the backup, because they open the
# secrets in its database; the other lines this server has stay as they are.
KEY_LINE = re.compile(r"(BILIBI_[A-Z0-9_]*_KEY)=")
ENV_LINE = re.compile(r"([A-Z][A-Z0-9_]*)=")
# What the operator can change on the Settings page (apps/base/software/src/backup.rs).
SETTINGS = {"software.nightly_backup": True, "software.backup_hour": 2, "software.backup_keep_days": 14,
            "software.backup_copy_folder": ""}
# Rows of every table, partitions counted once under their parent.
COUNTS = """SELECT c.relname, (xpath('/row/n/text()', query_to_xml(
    format('SELECT count(*) AS n FROM public.%I', c.relname), false, true, '')))[1]::text
  FROM pg_class c WHERE c.relnamespace = to_regnamespace('public')
   AND c.relkind IN ('r', 'p') AND NOT c.relispartition ORDER BY 1"""
LEDGER = "SELECT version, coalesce(module_id, '') FROM bilibi_migrations"


class Problem(Exception):
    """A sentence for the person at the terminal."""


class Empty(Problem):
    """The database holds nothing to back up."""


def now():
    return datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0)


def utc(at):
    return at.strftime("%Y-%m-%dT%H:%M:%SZ")


def human(size):
    for unit, step in (("GB", 1 << 30), ("MB", 1 << 20)):
        if size >= step:
            return f"{size / step:.1f} {unit}"
    return f"{max(size, 1023) // 1024} KB"


def many(count, word):
    return f"{count:,} {word}{'' if count == 1 else 's'}"


def write_whole(path, data, mode=0o600, group=None):
    """All of `data` or nothing, also after a power cut."""
    partial = path.with_name(path.name + ".partial")
    partial.unlink(missing_ok=True)
    with os.fdopen(os.open(partial, os.O_WRONLY | os.O_CREAT | os.O_EXCL, mode), "wb") as out:
        out.write(data)
        if group is not None:
            os.fchown(out.fileno(), 0, group)
        os.fchmod(out.fileno(), mode)
        out.flush()
        os.fsync(out.fileno())
    os.replace(partial, path)


def digest(path):
    seen = hashlib.sha256()
    with open(path, "rb") as source:
        while block := source.read(1 << 20):
            seen.update(block)
    return seen.hexdigest()


class Database:
    """The instance's database, reached as its own role over the address in env."""

    def __init__(self, url, tools):
        parts = urlsplit(url)
        self.name = unquote(parts.path.lstrip("/"))
        self.role = unquote(parts.username or "")
        self.tools = tools
        self.port = str(parts.port or 5432)
        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LC_ALL": "C.UTF-8",
            "PGHOST": parts.hostname or "127.0.0.1", "PGPORT": self.port, "PGUSER": self.role,
            # Only ever in the environment, never an argument other users can read.
            "PGPASSWORD": unquote(parts.password or ""),
        }

    def scratch(self, use):
        return f"{self.name}.{use}"

    def command(self, tool, database, *args):
        return [f"{self.tools}/{tool}", *args], {**self.env, "PGDATABASE": database}

    def run(self, what, tool, database, *args, **options):
        command, env = self.command(tool, database, *args)
        done = subprocess.run(command, env=env, stderr=subprocess.PIPE, **options)
        if done.returncode:
            raise Problem(f"{what}: {last_lines(done.stderr)}")
        return done.stdout

    def rows(self, sql, database=None):
        out = self.run("The database did not answer", "psql", database or self.name, "-XAtq", "-F", "\t",
                       "-v", "ON_ERROR_STOP=1", "-f", "-", input=sql.encode(), stdout=subprocess.PIPE)
        return [line.split("\t") for line in out.decode().splitlines()]

    def admin(self, sql):
        """As PostgreSQL's own administrator: only to make, rename and drop databases."""
        done = subprocess.run(
            ["runuser", "-u", "postgres", "--", f"{self.tools}/psql", "-p", self.port, "-d", "postgres", "-XAtq",
             "-v", "ON_ERROR_STOP=1", "-f", "-"], input=sql.encode(), stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            cwd="/")
        if done.returncode:
            raise Problem(f"PostgreSQL refused: {last_lines(done.stderr)}")
        return done.stdout.decode().strip()

    def drop(self, database):
        self.admin(f'DROP DATABASE IF EXISTS "{database}" WITH (FORCE);')

    def fill(self, database, dump):
        """A new database `database` with what the dump holds."""
        self.drop(database)
        self.admin(f'CREATE DATABASE "{database}" OWNER "{self.role}";')
        self.run("The dump could not be restored", "pg_restore", database, "--no-owner", "--no-privileges",
                 "--exit-on-error", f"--dbname={database}", str(dump), stdout=subprocess.DEVNULL)

    def counts(self, database=None):
        return {table: int(rows) for table, rows in self.rows(COUNTS + ";", database)}


class Snapshot:
    """One moment of the live database: the dump and the row counts both see it."""

    def __init__(self, database):
        command, env = database.command("psql", database.name, "-XAtq", "-F", "\t", "-v", "ON_ERROR_STOP=1")
        self.psql = subprocess.Popen(command, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, text=True)
        self.id = self.ask("SET idle_in_transaction_session_timeout = 0; SET statement_timeout = 0;"
                           " BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SELECT pg_export_snapshot();")[0][0]

    def ask(self, sql):
        try:
            self.psql.stdin.write(f"{sql}\n\\echo ---\n")
            self.psql.stdin.flush()
        except BrokenPipeError:
            pass
        rows = []
        for line in self.psql.stdout:
            if line == "---\n":
                return rows
            rows.append(line.rstrip("\n").split("\t"))
        raise Problem(f"The database did not answer: {last_lines(self.psql.stderr.read())}")

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.psql.stdin.close()
        self.psql.wait()


def last_lines(text):
    if isinstance(text, bytes):
        text = text.decode(errors="replace")
    # A connection string in an error never reaches the terminal or the page.
    text = re.sub(r"://[^@\s]+@", "://[redacted]@", text)
    return " | ".join([line.strip() for line in text.splitlines() if line.strip()][-3:]) or "no reason given"


class Instance:
    def __init__(self, folder, tools, account):
        import pwd
        self.dir = Path(folder)
        self.name = self.dir.name
        self.account = pwd.getpwnam(account)
        self.env = (self.dir / "env").read_text()
        url = self.value("DATABASE_URL")
        if not url:
            raise Problem(f"{self.dir}/env has no DATABASE_URL.")
        self.database = Database(url, tools)
        self.home = HOME / self.name
        self.status_file = self.dir / "backup.json"

    def value(self, key):
        for line in self.env.splitlines():
            if line.startswith(key + "="):
                return line[len(key) + 1:].strip()
        return None

    def prepare_home(self):
        for folder in (HOME, self.home):
            folder.mkdir(mode=0o700, parents=True, exist_ok=True)
            folder.chmod(0o700)

    def backups(self):
        """Finished backups, newest first."""
        if not self.home.is_dir():
            return []
        found = [entry for entry in self.home.iterdir() if NAME.fullmatch(entry.name) and (entry / "manifest.json").is_file()]
        return sorted(found, key=lambda entry: entry.name, reverse=True)

    def latest(self):
        """The last good backup, or None."""
        place = (self.home / "latest").resolve()
        return place if (place / "manifest.json").is_file() else None

    def status(self):
        try:
            return json.loads(self.status_file.read_text())
        except (OSError, ValueError):
            return {}

    def record(self, **facts):
        """What the Software page shows. It names no secret and no file."""
        status = {**self.status(), "format": FORMAT, "copy_supported": True, **facts}
        write_whole(self.status_file, (json.dumps(status, indent=1) + "\n").encode(), 0o640, self.account.pw_gid)

    def settings(self):
        found = dict(SETTINGS)
        keys = ", ".join(f"'{key}'" for key in SETTINGS)
        for key, value in self.database.rows(
                f"SELECT key, value #>> '{{}}' FROM base_settings WHERE key IN ({keys})"
                " AND tenant_id = 0 AND scope_type = 'global' AND scope_id = 0;"):
            default = SETTINGS[key]
            found[key] = value == "true" if isinstance(default, bool) else int(value) if isinstance(default, int) else value
        return found

    def roots(self):
        """The folders that hold files: data/, and any an operator mapped elsewhere."""
        data = self.dir / "data"
        roots = {"data": data}
        rows = self.database.rows(
            "SELECT DISTINCT root FROM (SELECT jsonb_each_text(value) AS disk FROM base_settings"
            " WHERE key = 'media.disks' AND jsonb_typeof(value) = 'object') d, LATERAL (SELECT (disk).value AS root) r"
            " UNION SELECT value #>> '{}' FROM base_settings WHERE key = 'artifacts.storage_root'"
            " AND jsonb_typeof(value) = 'string' ORDER BY 1;")
        others = sorted({Path(root) for (root,) in rows if root.startswith("/")})
        for root in others:
            if any(root == held or held in root.parents for held in roots.values()):
                continue
            roots[f"folder-{len(roots)}"] = root
        return roots

    def release(self):
        """The release in service, as the person knows it: its tag, or its number."""
        folder = self.dir / "releases/current"
        for name in ("admission.json", "release.json"):
            try:
                facts = json.loads((folder / name).read_text())
            except (OSError, ValueError):
                continue
            setup = facts.get("setup")
            tag = facts.get("tag") or (setup.get("tag") if isinstance(setup, dict) else None)
            if isinstance(tag, str):
                return tag
        try:
            return f"release {os.readlink(folder)}"
        except OSError:
            return "an unknown release"


# ---------------------------------------------------------------- files
def walk(root, uid):
    """The instance's own plain files under `root`, each open and read without
    following a link: the running program owns this folder, and root reads it."""
    if not root.is_dir():
        return
    for folder, folders, names, handle in os.fwalk(root, follow_symlinks=False):
        folders.sort()
        for name in sorted(names):
            try:
                descriptor = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=handle)
            except OSError:
                continue  # a link, or a file removed since
            with os.fdopen(descriptor, "rb") as source:
                facts = os.fstat(source.fileno())
                if stat.S_ISREG(facts.st_mode) and facts.st_uid == uid:
                    yield str(Path(folder, name).relative_to(root)), facts, source


def copy_files(instance, folder, before):
    """Copies what is new and links what the backup before already holds."""
    known = {}
    if before:
        known = {(entry["root"], entry["path"]): entry for entry in read_files(before)}
    entries = []
    for root, source_dir in instance.roots().items():
        for path, facts, source in walk(source_dir, instance.account.pw_uid):
            target = folder / "files" / root / path
            target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            entry = {"root": root, "path": path, "size": facts.st_size, "mtime": facts.st_mtime_ns}
            old = known.get((root, path))
            if old and (old["size"], old["mtime"]) == (entry["size"], entry["mtime"]):
                try:
                    os.link(before / "files" / root / path, target)
                    entries.append({**entry, "sha256": old["sha256"]})
                    continue
                except OSError:
                    pass
            seen, size = hashlib.sha256(), 0
            with open(target, "xb") as out:
                while block := source.read(1 << 20):
                    seen.update(block)
                    out.write(block)
                    size += len(block)
                out.flush()
                os.fsync(out.fileno())
            entries.append({**entry, "size": size, "sha256": seen.hexdigest()})
    return entries


def read_files(backup):
    return json.loads((backup / "files.json").read_text())


def new_bytes(instance, before):
    known = {(e["root"], e["path"], e["size"], e["mtime"]) for e in read_files(before)} if before else set()
    return sum(facts.st_size for root, folder in instance.roots().items()
               for path, facts, _ in walk(folder, instance.account.pw_uid)
               if (root, path, facts.st_size, facts.st_mtime_ns) not in known)


# ---------------------------------------------------------------- take
def due(instance):
    """Whether tonight's backup is still missing. Asked every hour, so a server
    that was off, or a try that failed, is caught up within the hour."""
    settings = instance.settings()
    if not settings["software.nightly_backup"]:
        return False
    status = instance.status()
    if (status.get("last_try") or {}).get("ok") is False or (status.get("last_try") or {}).get("pending"):
        return True
    last = (status.get("last_good") or {}).get("at", "1970-01-01T00:00:00Z")
    hour = int(settings["software.backup_hour"])
    # The night of the business, not of the server: servers run on UTC.
    rows = instance.database.rows(
        "WITH zone AS (SELECT coalesce((SELECT value #>> '{}' FROM base_settings WHERE key = 'localization.timezone'"
        " ORDER BY (scope_type = 'global') DESC, tenant_id, (scope_type = 'tenant') DESC, scope_id LIMIT 1), 'UTC') AS name),"
        " today AS (SELECT date_trunc('day', now() AT TIME ZONE name) + make_interval(hours => " + str(hour) + ") AS at, name FROM zone)"
        " SELECT (CASE WHEN at AT TIME ZONE name > now() THEN at - interval '1 day' ELSE at END) AT TIME ZONE name > '"
        + last + "'::timestamptz FROM today;")
    return rows[0][0] == "t"


def check_space(instance, before):
    database = instance.database
    size = int(database.rows("SELECT pg_database_size(current_database());")[0][0])
    data = Path(database.admin("SHOW data_directory;"))
    needs = {}
    for place, need in ((instance.home, size + new_bytes(instance, before)), (data, size)):
        device = os.stat(place).st_dev
        needs[device] = (place, needs.get(device, (place, 0))[1] + need)
    for place, need in needs.values():
        need += need // 10 + (100 << 20)
        free = shutil.disk_usage(place).free
        if free < need:
            raise Problem(f"A backup needs {human(need)} free on the disk of {place}, and {human(free)} is free."
                          " Free some space, then try again.")


def take(instance, reason, copy_requested=False):
    instance.prepare_home()
    database = instance.database
    started = now()
    for left in instance.home.glob("partial-*"):
        shutil.rmtree(left)
    earlier = instance.backups()
    before = earlier[0] if earlier else None
    if not database.rows("SELECT 1 FROM pg_class WHERE relnamespace = to_regnamespace('public') LIMIT 1;"):
        raise Empty("The database is empty, so there is nothing to back up.")
    check_space(instance, before)
    while (instance.home / started.strftime("%Y-%m-%dT%H%M%SZ")).exists():
        started += datetime.timedelta(seconds=1)
    name = started.strftime("%Y-%m-%dT%H%M%SZ")
    folder = instance.home / f"partial-{name}"
    folder.mkdir(mode=0o700)
    dump = folder / "database.dump"
    with Snapshot(database) as moment:
        counts = {table: int(rows) for table, rows in moment.ask(COUNTS + ";")}
        if not counts.get("bilibi_migrations"):
            raise Problem("The database has lost its list of updates (bilibi_migrations), so it is not whole.")
        migrations = dict(moment.ask(LEDGER + ";"))
        with open(dump, "xb") as out:
            database.run("pg_dump failed", "pg_dump", database.name, "--format=custom", "--no-owner",
                         "--no-privileges", f"--snapshot={moment.id}", stdout=out)
            os.fsync(out.fileno())
    # Files after the dump: an upload is on disk before its record is saved, so
    # every file a record names is still copied.
    entries = copy_files(instance, folder, before)
    write_whole(folder / "files.json", json.dumps(entries).encode())
    write_whole(folder / "env", instance.env.encode())
    check = database.scratch("check")
    try:
        database.fill(check, dump)
        compare(counts, database.counts(check))
    finally:
        database.drop(check)
    size = dump.stat().st_size + sum(entry["size"] for entry in entries)
    facts = {"name": name, "at": utc(started), "reason": reason, "release": instance.release(), "bytes": size,
             "tables": len(counts), "rows": sum(counts.values()), "files": len(entries)}
    write_whole(folder / "manifest.json", json.dumps({
        "format": FORMAT, "instance": instance.name, **facts, "counts": counts, "migrations": migrations,
        "sha256": {part: digest(folder / part) for part in ("database.dump", "files.json", "env")},
    }, indent=1).encode())
    os.rename(folder, instance.home / name)
    if reason == BEFORE_RESTORE:
        return facts  # what the restore replaces, so never "the last good backup"
    latest = instance.home / "latest.new"
    latest.unlink(missing_ok=True)
    latest.symlink_to(name)
    os.replace(latest, instance.home / "latest")
    attempt = {"at": utc(started), "ok": True}
    if copy_requested:
        attempt = {"at": utc(now()), "pending": True, "copy_failed": True,
                   "message": "The second backup copy did not finish. Try again."}
    instance.record(last_good=facts, last_try=attempt)
    return facts


def compare(expected, found):
    wrong = [f"{table}: {expected.get(table, 0)} rows expected, {found.get(table, 0)} restored"
             for table in sorted(expected.keys() | found.keys()) if expected.get(table) != found.get(table)]
    if wrong:
        raise Problem("The restored database differs from the original: " + "; ".join(wrong[:5]))


def prune(instance, days):
    """Backups older than `days` go, never the last good one."""
    newest = instance.latest()
    limit = (now() - datetime.timedelta(days=days)).strftime("%Y-%m-%dT%H%M%SZ")
    for old in instance.backups():
        if old.name < limit and old != newest:
            shutil.rmtree(old)
            print(f"{instance.name}: removed the backup {old.name}")


def copy_backup(instance, facts, destination):
    """Copy a finished backup and check every part before making it visible."""
    root = Path(destination)
    if not root.is_absolute() or not root.is_dir():
        raise Problem(f"Mount {destination} or choose a different backup folder.")
    resolved = root.resolve()
    # Both the chosen path and its resolved path must be protected: otherwise
    # someone could redirect a link in a writable parent before the root job runs.
    for candidate in (root, resolved):
        for folder in (candidate, *candidate.parents):
            info = folder.stat()
            if info.st_uid != 0 or info.st_mode & 0o022:
                raise Problem(f"The second backup folder and its parents must be owned by root and not writable by others: {folder}.")
    root = resolved
    source = (instance.home / facts["name"]).resolve()
    if root == source or source in root.parents:
        raise Problem("The second backup folder cannot be inside a backup.")
    # Keep secrets in a root-only folder and do not follow a pre-existing link.
    target = root / f"bilibi-{instance.name}"
    if target.is_symlink():
        raise Problem(f"The second backup folder {target} is a link. Choose a folder instead.")
    target.mkdir(mode=0o700, exist_ok=True)
    info = target.stat()
    if info.st_uid != 0 or info.st_mode & 0o077:
        raise Problem(f"The second backup folder {target} must be private to root.")
    identity = hashlib.sha256(str(root).encode()).hexdigest()
    destinations = instance.status().get("copy_destinations") or {}
    marker = target / ".bilibi-backup"
    if identity in destinations:
        token = destinations[identity]
        if not marker.is_file() or marker.is_symlink() or marker.read_text() != token:
            raise Problem(f"Mount {destination} or choose a different backup folder.")
    else:
        if marker.is_symlink():
            raise Problem(f"The backup marker in {target} is a link. Choose another folder.")
        if marker.is_file():
            token = marker.read_text()
        else:
            if any(target.iterdir()):
                raise Problem(f"{target} is not empty. Choose another folder.")
            token = uuid.uuid4().hex
            write_whole(marker, token.encode())
        instance.record(copy_destinations={**destinations, identity: token})
    # Make room for the next copy, keeping the newest finished one even when
    # it is older than the retention period.
    limit = (now() - datetime.timedelta(days=instance.settings()["software.backup_keep_days"])).strftime("%Y-%m-%dT%H%M%SZ")
    finished = []
    for old in target.iterdir():
        if NAME.fullmatch(old.name) and old.is_dir() and not old.is_symlink():
            try:
                old_facts = read_manifest(old)
            except Problem:
                continue
            if old_facts.get("instance") == instance.name and old_facts.get("name") == old.name:
                finished.append(old)
    finished.sort(key=lambda path: path.name, reverse=True)
    for old in finished[1:]:
        if old.name < limit:
            shutil.rmtree(old)
    partial = Path(tempfile.mkdtemp(prefix=".partial-", dir=target))
    try:
        shutil.copytree(source, partial, dirs_exist_ok=True)
        manifest = read_manifest(source)
        if digest(partial / "manifest.json") != digest(source / "manifest.json"):
            raise Problem("The copied backup manifest does not match.")
        damaged = [part for part, expected in manifest["sha256"].items()
                   if digest(partial / part) != expected]
        damaged += [entry["path"] for entry in read_files(source) if not intact(partial, entry)]
        if damaged:
            raise Problem(f"The copied backup is damaged: {', '.join(damaged[:3])}.")
        # Flush the copied data before reporting a finished backup.
        for folder, _, names in os.walk(partial, topdown=False):
            for name in names:
                with open(Path(folder) / name, "rb") as copied:
                    os.fsync(copied.fileno())
            descriptor = os.open(folder, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(descriptor)
            finally:
                os.close(descriptor)
        if not marker.is_file() or marker.is_symlink() or marker.read_text() != token:
            raise Problem(f"Mount {destination} or choose a different backup folder.")
        os.rename(partial, target / facts["name"])
        descriptor = os.open(target, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)
    finally:
        if partial.exists():
            shutil.rmtree(partial)
    if finished and finished[0].name < limit:
        shutil.rmtree(finished[0])
    return target / facts["name"]


def command_take(instance, args):
    copying = False
    try:
        if args.if_due and not due(instance):
            return
        settings = instance.settings() if not args.before_restore else None
        destination = settings["software.backup_copy_folder"] if settings else ""
        facts = take(instance, BEFORE_RESTORE if args.before_restore else "nightly" if args.if_due else "on request",
                     copy_requested=bool(destination))
        if settings:
            prune(instance, settings["software.backup_keep_days"])
            if destination:
                copying = True
                copy_backup(instance, facts, destination)
                instance.record(last_try={"at": utc(now()), "ok": True})
    except Empty as empty:
        if not args.before_restore:
            raise
        print(f"{instance.name}: {empty}")
        return
    except (Problem, OSError) as problem:
        at = utc(now())
        instance.record(last_try={"at": at, "ok": False, "message": str(problem), "copy_failed": copying})
        raise Problem(f"{instance.name}: the backup did not finish. {problem}") from problem
    print(f"{instance.name}: backed up as {facts['name']} ({human(facts['bytes'])}) in {instance.home}")
    print(f"  {many(facts['tables'], 'table')}, {many(facts['rows'], 'row')} and {many(facts['files'], 'file')}."
          " The dump was restored into a scratch database and every table matched.")


# ---------------------------------------------------------------- restore
def command_list(instance, _args):
    backups = instance.backups()
    if not backups:
        print(f"{instance.name} has no backup in {instance.home}.")
        print(f"Take one now: sudo bilibi backup {instance.name}")
        return
    for backup in backups:
        facts = read_manifest(backup)
        print(f"{backup.name}  {human(facts['bytes']):>9}  {facts['release']}  {facts['reason']}")
    print(f"Restore one: sudo bilibi restore {instance.name} {(instance.latest() or backups[0]).name}")


def read_manifest(backup):
    try:
        facts = json.loads((backup / "manifest.json").read_text())
    except (OSError, ValueError):
        raise Problem(f"{backup} is not a finished Bilibi backup: it has no manifest.json.") from None
    if facts.get("format") != FORMAT:
        raise Problem(f"{backup} was made by a newer Bilibi. Update the server tools, then restore again.")
    return facts


def unpack(instance, archive):
    """A backup that was copied off the server as a tar file, back in its place."""
    instance.prepare_home()
    folder = instance.home / "partial-unpacked"
    if folder.exists():
        shutil.rmtree(folder)
    folder.mkdir(mode=0o700)
    try:
        with tarfile.open(archive) as tar:
            for member in tar:
                parts = [part for part in member.name.split("/") if part not in ("", ".")][1:]
                if member.isdir() or not parts:
                    continue
                if not (member.isreg() or member.islnk()) or ".." in parts:
                    raise Problem(f"{archive} is not a Bilibi backup: it holds {member.name}.")
                target = folder.joinpath(*parts)
                target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
                with tar.extractfile(member) as source, open(target, "xb") as out:
                    shutil.copyfileobj(source, out, 1 << 20)
    except (tarfile.TarError, EOFError) as error:
        raise Problem(f"{archive} could not be read: {error}. Copy it again.") from error
    name = str(read_manifest(folder).get("name"))
    if not NAME.fullmatch(name):
        raise Problem(f"{archive} is not a Bilibi backup.")
    place = instance.home / name
    if place.exists():
        shutil.rmtree(folder)
    else:
        os.rename(folder, place)
    return place


def command_open(instance, args):
    """Finds the backup, checks every byte of it, and prints its folder."""
    wanted = args.backup
    if wanted == "latest" or NAME.fullmatch(wanted):
        place = (instance.home / wanted).resolve()
        if not place.is_dir():
            raise Problem(f"{instance.name} has no backup {wanted}. List them: sudo bilibi restore {instance.name}")
    elif Path(wanted).is_dir():
        place = Path(wanted).resolve()
    elif Path(wanted).is_file():
        place = unpack(instance, wanted)
    else:
        raise Problem(f"There is no backup {wanted}. List them: sudo bilibi restore {instance.name}")
    facts = read_manifest(place)
    if facts["instance"] != instance.name:
        # A copy under another name would send mail and call services a second time.
        raise Problem(f"This backup is of {facts['instance']}, and {instance.name} is another instance."
                      f" Create an instance named {facts['instance']} and restore it there.")
    damaged = [part for part, seen in facts["sha256"].items() if digest(place / part) != seen]
    damaged += [entry["path"] for entry in read_files(place) if not intact(place, entry)]
    if damaged:
        raise Problem(f"The backup {place.name} is damaged: {', '.join(damaged[:3])}. Nothing was changed. Use another backup.")
    refuse_newer(instance, facts)
    print(place)


def intact(place, entry):
    try:
        return digest(place / "files" / entry["root"] / entry["path"]) == entry["sha256"]
    except OSError:
        return False


def command_load(instance, args):
    """The backup's database beside the live one, ready to take its place."""
    place = Path(args.backup)
    facts = read_manifest(place)
    database = instance.database
    restore = database.scratch("restore")
    database.fill(restore, place / "database.dump")
    compare(facts["counts"], database.counts(restore))
    # An install that was waiting or running when the backup was taken must not
    # start again. New jobs number on from the backups the installer still has.
    numbers = [int(entry.name[4:]) for entry in (instance.dir / "backups").glob("job-*") if entry.name[4:].isdigit()]
    database.rows(f"""DO $$ BEGIN
        IF to_regclass('public.base_software_jobs') IS NULL THEN RETURN; END IF;
        UPDATE base_software_steps s SET state = 'skipped' FROM base_software_jobs j
         WHERE j.tenant_id = s.tenant_id AND j.id = s.job_id AND j.state IN ('queued', 'running')
           AND s.state IN ('pending', 'running');
        UPDATE base_software_jobs SET state = 'interrupted', finished_at = now(), started_at = coalesce(started_at, now()),
               worker = coalesce(worker, 'restore'),
               result = coalesce(result, '{{}}') || jsonb_build_object('message', 'Stopped: Bilibi was restored from a backup.')
         WHERE state IN ('queued', 'running');
        PERFORM setval(pg_get_serial_sequence('base_software_jobs', 'id'),
            greatest({max(numbers, default=0)}, (SELECT coalesce(max(id), 0) FROM base_software_jobs), 1));
    END $$;""", restore)
    write_whole(instance.dir / "env.restore", merged_env(instance, place, restore).encode(), 0o640, instance.account.pw_gid)
    print(f"{instance.name}: {many(facts['tables'], 'table')} and {many(facts['rows'], 'row')} restored, and every table matches the backup")


def refuse_newer(instance, facts):
    """Migrations only go forward, so an older program cannot run a newer database."""
    try:
        here = dict(instance.database.rows(LEDGER + ";"))
    except Problem:
        return  # the live database is the reason for this restore
    modules = set(here.values())
    unknown = {version: module for version, module in facts["migrations"].items() if version not in here}
    if any(module in modules for module in unknown.values()):
        raise Problem(f"This backup comes from a newer Bilibi ({facts['release']}) than the one installed here"
                      f" ({instance.release()}). Install {facts['release']} or later first, then restore.")
    if unknown:
        # Standard output carries the folder of the backup.
        print(f"{instance.name}: this release does not include {', '.join(sorted(set(unknown.values())))}."
              " Those records are kept, and show again once a release that includes them is installed.", file=sys.stderr)


def merged_env(instance, place, database):
    """This server's own addresses with the backup's keys, and whatever else
    the backup had that this server lacks (the mail relay, on a new server)."""
    backup = [line for line in (place / "env").read_text().splitlines() if ENV_LINE.match(line)]
    keys = [line for line in backup if KEY_LINE.match(line)]
    held = {KEY_LINE.match(line)[1] for line in keys}
    lines = [line for line in instance.env.splitlines() if not (KEY_LINE.match(line) and KEY_LINE.match(line)[1] in held)]
    here = {ENV_LINE.match(line)[1] for line in lines if ENV_LINE.match(line)}
    lines += keys + [line for line in backup if ENV_LINE.match(line)[1] not in here | held]
    url = instance.value("DATABASE_URL")
    scratch = url.rsplit("/", 1)[0] + "/" + database
    return "".join(f"{line}\n" for line in lines).replace(f"DATABASE_URL={url}\n", f"DATABASE_URL={scratch}\n")


def command_files(instance, args):
    """Puts the backup's files back. A file added since then stays."""
    place = Path(args.backup)
    entries = read_files(place)
    # The folders as the restored database maps them.
    instance.database.name = instance.database.scratch("restore")
    roots = instance.roots()
    account = instance.account
    for root in sorted({entry["root"] for entry in entries}):
        folder = roots.get(root)
        if folder is None:
            raise Problem(f"The backup names no folder for {root}.")
        if not folder.is_dir():
            if not folder.parent.is_dir():
                raise Problem(f"The backup has files for {folder}. Attach that disk or make {folder.parent}, then restore again.")
            folder.mkdir(mode=0o700)
            os.chown(folder, account.pw_uid, account.pw_gid)
        # Written as the instance's own account, so a link planted in its folder
        # leads nowhere the account could not write itself.
        writer = subprocess.Popen(["runuser", "-u", account.pw_name, "--", "tar", "-C", str(folder), "-xf", "-"],
                                  stdin=subprocess.PIPE, stderr=subprocess.PIPE, cwd="/")
        try:
            with tarfile.open(fileobj=writer.stdin, mode="w|") as tar:
                made = set()
                for entry in (entry for entry in entries if entry["root"] == root):
                    for parent in reversed(Path(entry["path"]).parents[:-1]):
                        if parent not in made:
                            made.add(parent)
                            tar.addfile(member(str(parent), tarfile.DIRTYPE, 0o700, entry))
                    source = place / "files" / root / entry["path"]
                    item = member(entry["path"], tarfile.REGTYPE, 0o600, entry)
                    item.size = entry["size"]
                    with open(source, "rb") as content:
                        tar.addfile(item, content)
            writer.stdin.close()
        except BrokenPipeError:
            pass
        said = writer.stderr.read()
        if writer.wait():
            raise Problem(f"The files could not be put back in {folder}: {last_lines(said)}")
    print(f"{instance.name}: {many(len(entries), 'file')} put back")


def member(name, kind, mode, entry):
    item = tarfile.TarInfo(name)
    item.type, item.mode, item.mtime = kind, mode, entry["mtime"] // 1_000_000_000
    return item


def command_swap(instance, args):
    """The restored database and keys in the place of the live ones, or back."""
    database = instance.database
    live, restored, replaced = database.name, database.scratch("restore"), database.scratch("replaced")
    env, env_new, env_old = (instance.dir / name for name in ("env", "env.restore", "env.replaced"))
    if args.back:
        moves = ((live, restored), (replaced, live))
    else:
        database.drop(replaced)
        moves = ((live, replaced), (restored, live))
    for name, _ in moves:
        database.admin(f'ALTER DATABASE "{name}" ALLOW_CONNECTIONS false;'
                       f" SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = '{name}';")
    renames = "".join(f'ALTER DATABASE "{old}" RENAME TO "{new}";' for old, new in moves)
    try:
        database.admin(f"BEGIN; {renames} COMMIT;")
    finally:
        database.admin("SELECT format('ALTER DATABASE %I ALLOW_CONNECTIONS true', datname) FROM pg_database"
                       f" WHERE datname IN ('{live}', '{restored}', '{replaced}') \\gexec\n")
    gid = instance.account.pw_gid
    if args.back:
        os.replace(env_old, env)
        return
    write_whole(env_old, instance.env.encode(), 0o640, gid)
    fresh = env_new.read_text().replace(f"/{restored}\n", f"/{live}\n")
    write_whole(env, fresh.encode(), 0o640, gid)


def command_done(instance, args):
    """After the restored instance answered."""
    facts = read_manifest(Path(args.backup))
    instance.record(last_restore={"at": utc(now()), "from": facts["at"]})
    if args.keep_replaced:
        print(f"{instance.name}: the database from before is kept as {instance.database.scratch('replaced')}")
    else:
        instance.database.drop(instance.database.scratch("replaced"))


def command_ready(instance, _args):
    instance.record()


def command_tidy(instance, _args):
    instance.database.drop(instance.database.scratch("restore"))
    for name in ("env.restore", "env.replaced"):
        (instance.dir / name).unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--instance", required=True, help="the instance folder, /opt/bilibi/<name>")
    parser.add_argument("--tools", required=True, help="the folder of pg_dump and psql")
    parser.add_argument("--account", required=True, help="the account the instance runs as")
    commands = parser.add_subparsers(dest="command", required=True)
    taking = commands.add_parser("take")
    taking.add_argument("--before-restore", action="store_true")
    taking.add_argument("--if-due", action="store_true")
    commands.add_parser("list")
    commands.add_parser("ready")
    commands.add_parser("tidy")
    commands.add_parser("swap").add_argument("--back", action="store_true")
    for name in ("open", "load", "files", "done"):
        one = commands.add_parser(name)
        one.add_argument("backup")
        if name == "done":
            one.add_argument("--keep-replaced", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        globals()[f"command_{args.command}"](Instance(args.instance, args.tools, args.account), args)
    except (Problem, OSError) as problem:
        sys.exit(f"{problem}")


if __name__ == "__main__":
    main()
