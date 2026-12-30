#!/usr/bin/env python3
"""Rehearse the Platform database update using two bilibi-web executables."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
from urllib.parse import parse_qsl, unquote, urlencode, urlsplit


ROOT = Path(__file__).resolve().parents[1]
TABLES = (
    "tenants", "companies", "tenant_primary_companies", "persons", "person_affiliations",
    "company_relationship_roles", "company_relationships", "currency_rates", "currency_tenant_enabled",
)


def sql(url, statement):
    # Keep connection details out of the process arguments and failed-command reports.
    parts = urlsplit(url)
    env = {**os.environ, "PGTZ": "UTC"}
    authority = parts.netloc
    if parts.password is not None:
        env["PGPASSWORD"] = unquote(parts.password)
        authority = authority.split(":", 1)[0] + "@" + authority.rsplit("@", 1)[1]
    options = []
    for key, value in parse_qsl(parts.query, keep_blank_values=True):
        if key in ("password", "sslpassword"):
            env["PG" + key.upper()] = value
        else:
            options.append((key, value))
    connection = parts._replace(netloc=authority, query=urlencode(options)).geturl()
    result = subprocess.run(
        ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", connection],
        input=statement, text=True, env=env, stdout=subprocess.PIPE,
    )
    require(result.returncode == 0, f"PostgreSQL command exited {result.returncode}.")
    return result.stdout.strip()


def web(binary, url, *args):
    print(f"{binary.name} {' '.join(args)}", flush=True)
    result = subprocess.run(
        [binary, *args], env={**os.environ, "DATABASE_URL": url}, text=True, stdout=subprocess.PIPE,
    )
    if result.returncode:
        print(result.stdout, end="", file=sys.stderr)
        raise RuntimeError(f"{binary.name} {args[0]} exited {result.returncode}")
    return result.stdout.strip()


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def released_columns(url):
    # Compare every stored release column, including IDs, tenant links, dates and money.
    return {
        table: sql(url, f"""SELECT string_agg(quote_ident(attname), ', ' ORDER BY attnum)
            FROM pg_attribute WHERE attrelid = '{table}'::regclass
            AND attnum > 0 AND NOT attisdropped AND attgenerated = ''""")
        for table in TABLES
    }


def snapshot(url, columns, upgraded=False):
    result = {}
    for table, projection in columns.items():
        source = table
        if upgraded and table == "currency_tenant_enabled":
            source = "currency_tenant_used"
            projection = projection.replace("enabled_at", "first_used_at AS enabled_at")
        tenant = "id" if table == "tenants" else "tenant_id"
        result[table] = sql(url, f"""
            SELECT {tenant}, count(*), md5(string_agg(to_jsonb(r)::text, E'\n' ORDER BY to_jsonb(r)::text COLLATE "C"))
            FROM (SELECT {projection} FROM {source}) r GROUP BY {tenant} ORDER BY {tenant}""")
    return result


def ledgers(url):
    # core/agent took over core/agent_access's four migrations without changing their SQL.
    return (
        set(sql(url, "SELECT version, sha256, applied_at FROM bilibi_migrations").splitlines()),
        set(sql(url, "SELECT to_jsonb(s) FROM bilibi_production_seeds s").splitlines()),
    )


def rehearse(url, release, candidate):
    old = web(release, url, "status")
    new = web(candidate, url, "status")
    print(old, new, sep="\n", flush=True)
    require(old.startswith("Bilibi 0.2.0, release v0.2.0, commit "), "Use the pinned v0.2.0 Platform build.")
    for status in (old, new):
        require("Domains: none mounted" in status and "Extensions: none mounted" in status,
                "This fixture covers the unmounted Platform.")
    print(web(release, url, "migrate").splitlines()[0])
    print(web(release, url, "seed-production"))
    for index in range(3):
        web(release, url, "platform-provision" if index == 0 else "tenant-provision",
            "--tenant-name", f"Workspace {index}", "--company-name", f"Office {index}",
            "--company-code", f"office_{index}")
    fixture = ROOT / "fixtures/walkthrough/src/upgrade-v0.2.0.sql"
    sql(url, "BEGIN;\n" + fixture.read_text() + "\nCOMMIT;")
    require(sql(url, "SELECT count(*) FROM persons WHERE name LIKE 'Inés Tan %'") == "16384",
            "Expected 4,096 generated contacts in each of four tenants.")
    for table, per_tenant in (("person_affiliations", 4096), ("company_relationships", 4096),
                              ("currency_rates", 730)):
        groups = sql(url, f"SELECT count(*) FROM {table} GROUP BY tenant_id").splitlines()
        require(groups == [str(per_tenant)] * 4, f"Incomplete generated data in {table}: {groups}")
    columns = released_columns(url)
    expected = snapshot(url, columns)
    for table, groups in expected.items():
        rows = sum(int(group.split("|")[1]) for group in groups.splitlines())
        print(f"Baseline {table}: {rows:,} rows", flush=True)
    previous = ledgers(url)
    for attempt in (1, 2):
        migrations = web(candidate, url, "migrate")
        print(migrations.splitlines()[0])
        require(" of unmounted " not in migrations, migrations)
        seeds = web(candidate, url, "seed-production")
        require("Skipped built-in role" not in seeds, seeds)
        current = ledgers(url)
        require(previous[0] <= current[0] and previous[1] <= current[1],
                "A released migration or production seed receipt changed or disappeared.")
        if attempt == 1:
            require(current[0] > previous[0], "Candidate applied no new migrations.")
            print(f"Migration receipts {len(previous[0])} -> {len(current[0])}. "
                  f"Production seeds {len(previous[1])} -> {len(current[1])}.")
        else:
            require(current == previous and migrations == "Migrations applied: 0"
                    and "Built-in roles are up to date." in seeds,
                    f"Second update changed the installation.\n{migrations}\n{seeds}")
        actual = snapshot(url, columns, upgraded=True)
        for table in expected:
            require(expected[table] == actual[table],
                    f"{table} changed on pass {attempt}\nBefore:\n{expected[table]}\nAfter:\n{actual[table]}")
        previous = current

    matches = sql(url, """SELECT count(*) FROM persons WHERE name LIKE 'Inés Tan %'
        AND code <> '' AND search_vector @@ plainto_tsquery('simple','ines')""")
    require(matches == "16384", "A migrated contact is missing its code or accent-insensitive search entry.")
    web(candidate, url, "tenant-provision", "--tenant-name", "After upgrade",
        "--company-name", "After upgrade office", "--company-code", "after_upgrade")
    require(sql(url, """SELECT count(*) FROM tenant_primary_companies p
        JOIN tenants t ON t.id=p.tenant_id JOIN companies c ON (c.tenant_id,c.id)=(p.tenant_id,p.company_id)
        WHERE t.name='After upgrade' AND c.code='after_upgrade'""") == "1",
        "The candidate did not create the new tenant and its primary company.")
    print("Both passes preserved the released rows. Contact search and tenant provisioning passed.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("released_web", type=Path)
    parser.add_argument("candidate_web", type=Path)
    args = parser.parse_args()
    admin = os.environ["DATABASE_URL"]
    name = "bilibi_upgrade_" + os.urandom(16).hex()
    url = urlsplit(admin)._replace(path="/" + name).geturl()
    sql(admin, f"CREATE DATABASE {name} TEMPLATE template0")
    try:
        require(sql(url, "SELECT current_database()") == name, "Could not select the rehearsal database.")
        rehearse(url, args.released_web.resolve(), args.candidate_web.resolve())
    finally:
        sql(admin, f"DROP DATABASE {name}")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
