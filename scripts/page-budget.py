#!/usr/bin/env python3
"""Open every menu page of the mounted Domains and Extensions and hold each to a budget.

`scripts/domain-ci.sh` runs `page-budget.py APP` after the boot, on the database
it migrated and seeded. It loads the development sample, starts APP behind a
relay that counts the statements sent to PostgreSQL, signs in as the sample
administrator and opens each menu page whose address the container's code
declares. A page fails when it takes more than 400 statements, sends more than
1.2 MB of HTML, does not open, or takes more statements once rows are added.

A container turns the budget on with a `page-budget.toml`; an empty one is
enough. Without it the numbers are only printed. A page that is already over
keeps its own limit there, which may only fall:

    ["/commerce/quotations"]
    statements = 520    # the most one open may take
    bytes = 1500000     # the largest page
    grows = true        # its count already grows with rows
    reason = "Reads each customer's name on its own"

`fixtures/page-rows.sql` in the container adds the rows. A Platform run that only
mounts a repository reports its pages and never fails on them.
"""
import http.client
import importlib.util
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from urllib.parse import urlencode, urlsplit, urlunsplit

ROOT = Path(__file__).resolve().parent.parent
MOST_STATEMENTS = 400
MOST_BYTES = 1_200_000
KEYS = {"statements", "bytes", "grows", "reason"}
EMAIL = "ai@agent.my"
PASSWORD = "bilibi-dev"
QUIET = 0.3
SETTLE = 30

spec = importlib.util.spec_from_file_location("check", ROOT / "scripts/check.py")
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)


class Relay:
    """Passes connections through to PostgreSQL and counts the statements sent."""

    def __init__(self, host, port):
        self.server = socket.create_server(("127.0.0.1", 0))
        self.port = self.server.getsockname()[1]
        self.upstream = (host, port)
        self.statements = 0
        self.lock = threading.Lock()
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            client, _ = self.server.accept()
            database = socket.create_connection(self.upstream)
            # Without this each forwarded packet can wait for the last one's
            # acknowledgement, which made a page take ten times as long.
            for end in (client, database):
                end.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            threading.Thread(target=self.forward, args=(client, database), daemon=True).start()
            threading.Thread(target=self.answer, args=(database, client), daemon=True).start()

    def answer(self, database, client):
        try:
            while data := database.recv(65536):
                client.sendall(data)
        except OSError:
            pass
        finally:
            client.close()

    def forward(self, client, database):
        # The wire protocol: until the startup message, `length, code`; after it,
        # `type, length`. A simple query is `Q` and each prepared run is `E`.
        buffer, started = bytearray(), False
        try:
            while data := client.recv(65536):
                database.sendall(data)
                buffer += data
                while True:
                    if not started:
                        if len(buffer) < 8 or len(buffer) < (length := int.from_bytes(buffer[:4], "big")):
                            break
                        started = int.from_bytes(buffer[4:8], "big") >> 16 == 3
                    else:
                        if len(buffer) < 5 or len(buffer) < (length := 1 + int.from_bytes(buffer[1:5], "big")):
                            break
                        if buffer[0] in b"QE":
                            with self.lock:
                                self.statements += 1
                    del buffer[:length]
        except OSError:
            pass
        finally:
            database.close()

    def settled(self):
        """The count once nothing has been sent for a moment."""
        deadline = time.monotonic() + SETTLE
        last = self.statements
        since = time.monotonic()
        while time.monotonic() - since < QUIET:
            if time.monotonic() > deadline:
                raise SystemExit(f"page-budget: the app still sent statements {SETTLE} s after the last page, so pages "
                                 "cannot be counted. Find the loop that runs under `serve-pages` (apps/web/src/main.rs).")
            time.sleep(0.05)
            if self.statements != last:
                last, since = self.statements, time.monotonic()
        return last


class Browser:
    def __init__(self, port):
        self.port = port
        self.cookies = {}

    def request(self, method, path, body=None):
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=120)
        headers = {"Host": f"localhost:{self.port}", "Accept": "text/html"}
        if self.cookies:
            headers["Cookie"] = "; ".join(f"{name}={value}" for name, value in self.cookies.items())
        if body is not None:
            headers["Origin"] = f"http://localhost:{self.port}"
            headers["Content-Type"] = "application/x-www-form-urlencoded"
        connection.request(method, path, body, headers)
        response = connection.getresponse()
        content = response.read()
        for name, value in response.getheaders():
            if name.lower() == "set-cookie":
                key, _, rest = value.partition("=")
                if "max-age=0" in rest.lower():
                    self.cookies.pop(key, None)
                else:
                    self.cookies[key] = rest.split(";")[0]
        location = response.getheader("Location")
        connection.close()
        return response.status, location, content

    def open(self, path):
        """Follow redirects to the page: (status, HTML)."""
        for _ in range(5):
            status, location, content = self.request("GET", path)
            if status not in (301, 302, 303, 307, 308) or not location:
                return status, content
            target = urlsplit(location)
            path = urlunsplit(("", "", target.path, target.query, ""))
            if target.path == "/login":
                return 401, b""
        return status, content

    def sign_in(self):
        status, location, _ = self.request("POST", "/login", urlencode({"login[email]": EMAIL, "login[password]": PASSWORD}))
        if status != 303 or (location or "").startswith("/login"):
            raise SystemExit(f"page-budget: sign-in as {EMAIL} answered {status} to {location}")


def declared(container):
    """Every address written in the container's code."""
    found = set()
    for path in container.rglob("*.rs"):
        if "target" not in path.relative_to(container).parts:
            found.update(re.findall(r'"(/[a-z0-9_/-]+)"', path.read_text(errors="replace")))
    return found


def budget(container):
    """The pages with their own limit, or None when this container has no budget."""
    path = container / "page-budget.toml"
    if not path.is_file():
        return None
    where = path.relative_to(ROOT)
    pages = tomllib.loads(path.read_text())
    for page, entry in pages.items():
        if not isinstance(entry, dict) or set(entry) - KEYS or not str(entry.get("reason", "")).strip():
            raise SystemExit(f'page-budget: {where}: ["{page}"] takes {", ".join(sorted(KEYS))}, and needs a reason')
    return pages


def measure(browser, relay, path):
    """(status, statements, bytes) for one open: the lower of two, as a first open also warms what later ones reuse."""
    loads = []
    for _ in range(2):
        before = relay.settled()
        status, content = browser.open(path)
        loads.append((status, relay.settled() - before, len(content)))
    status = max(load[0] for load in loads)
    return status, min(load[1] for load in loads), min(load[2] for load in loads)


def judge(path, sample, grown, entry, budget_file):
    """What is wrong with one page, each with what to do about it."""
    status = max(sample[0], grown[0])
    if status != 200:
        return [f"{path} answered {status} to the sample administrator."]
    problems = []
    statements, size = max(sample[1], grown[1]), max(sample[2], grown[2])
    most = entry.get("statements", MOST_STATEMENTS)
    if statements > most:
        problems.append(f"{path} takes {statements} statements to open, over {most}. Read and check once for all the "
                        f"rows, not once for each, or record the limit and why in {budget_file}.")
    if grown[1] > sample[1] + max(20, sample[1] // 10) and not entry.get("grows"):
        problems.append(f"{path} takes {sample[1]} statements with the sample rows and {grown[1]} with more. Read and "
                        f"check once for all the rows, not once for each.")
    largest = entry.get("bytes", MOST_BYTES)
    if size > largest:
        problems.append(f"{path} sends {size / 1e6:.1f} MB of HTML, over {largest / 1e6:.1f} MB. Show one page of rows, "
                        f"or record the limit and why in {budget_file}.")
    return problems


def database_address():
    url = os.environ.get("DATABASE_URL", "")
    parts = urlsplit(url)
    if not parts.hostname:
        raise SystemExit("page-budget: DATABASE_URL must be a postgres:// address with a host name")
    return url, parts


def start(app, port, url, log):
    env = {**os.environ, "DATABASE_URL": url, "BIND_ADDR": f"127.0.0.1:{port}", "APP_ORIGIN": f"http://localhost:{port}"}
    server = subprocess.Popen([app, "serve-pages"], env=env, stdout=log, stderr=subprocess.STDOUT, cwd=ROOT)
    browser = Browser(port)
    for _ in range(120):
        if server.poll() is not None:
            break
        try:
            if browser.request("GET", "/login")[0] == 200:
                return server, browser
        except OSError:
            pass
        time.sleep(0.5)
    server.kill()
    log.seek(0)
    raise SystemExit(f"page-budget: the app did not start:\n{log.read()[-4000:]}")


def report(container, rows, enforced, problems):
    name = str(container.relative_to(ROOT))
    grew = (container / "fixtures/page-rows.sql").is_file()
    print(f"\n{name}: {len(rows)} menu pages")
    if not grew:
        print("  Opened with the sample rows only. Add fixtures/page-rows.sql to find pages that slow down as rows grow.")
    summary = [f"### {name}: page budget", "| Page | Statements | With more rows | HTML |", "| --- | --- | --- | --- |"]
    for path, sample, grown in rows:
        size = max(sample[2], grown[2]) // 1000
        more = grown[1] if grew else "-"
        print(f"  {sample[1]:6} statements  {more:>6} with more rows  {size:6} kB  {path}")
        summary.append(f"| `{path}` | {sample[1]} | {more} | {size} kB |")
    for problem in problems:
        level = "error" if enforced else "warning"
        print(f"::{level} title=Page budget::{problem}" if check.IN_CI else f"  {level}: {problem}")
    if not enforced:
        print(f"  Only reported. Add {name}/page-budget.toml, even empty, to hold every page to its budget.")
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as out:
            out.write("\n".join(summary) + "\n\n")


def main():
    sys.stdout.reconfigure(line_buffering=True)
    if len(sys.argv) != 2:
        raise SystemExit("usage: page-budget.py APP")
    app = str(Path(sys.argv[1]).resolve())
    containers = check.containers()
    if not containers:
        print("page-budget: nothing is mounted")
        return
    budgets = {container: budget(container) for container in containers}
    url, parts = database_address()
    subprocess.run([app, "seed"], env={**os.environ, "BILIBI_ENV": "development"}, check=True, cwd=ROOT)
    relay = Relay(parts.hostname, parts.port or 5432)
    login = parts.netloc.rpartition("@")[0]
    through = urlunsplit(parts._replace(netloc=f"{login}@127.0.0.1:{relay.port}" if login else f"127.0.0.1:{relay.port}"))
    port = int(os.environ.get("DOMAIN_CI_PORT", "3000"))
    with tempfile.TemporaryFile("w+") as log:
        server, browser = start(app, port, through, log)
        try:
            browser.sign_in()
            status, home = browser.open("/")
            if status != 200:
                raise SystemExit(f"page-budget: the home page answered {status}")
            menu = set(re.findall(r'href="(/[a-z0-9_/-]+)"', home.decode(errors="replace")))
            pages = {container: sorted(menu & declared(container)) for container in containers}
            sample = {path: measure(browser, relay, path) for paths in pages.values() for path in paths}
            grown = dict(sample)
            added = [container / "fixtures/page-rows.sql" for container in containers]
            added = [path for path in added if path.is_file()]
            for path in added:
                subprocess.run(["psql", "--no-psqlrc", "--quiet", "--set", "ON_ERROR_STOP=1", "--dbname", url, "--file", path],
                               check=True)
            for container in containers:
                if container / "fixtures/page-rows.sql" in added:
                    grown.update({path: measure(browser, relay, path) for path in pages[container]})
        finally:
            server.terminate()
            server.wait(timeout=30)
    failed = 0
    for container in containers:
        own = budgets[container]
        enforced = own is not None and not (check.IN_CI and not check.triggered(container))
        where = (container / "page-budget.toml").relative_to(ROOT)
        problems = []
        for path in pages[container]:
            problems += judge(path, sample[path], grown[path], (own or {}).get(path, {}), where)
        problems += [f"{path} has a limit in {where} but is not a menu page. Delete its entry."
                     for path in sorted(set(own or {}) - set(pages[container]))]
        report(container, [(path, sample[path], grown[path]) for path in pages[container]], enforced, problems)
        failed += len(problems) if enforced else 0
    if failed:
        raise SystemExit(f"\npage-budget: {failed} page problem{'' if failed == 1 else 's'}, listed above.")


if __name__ == "__main__":
    main()
