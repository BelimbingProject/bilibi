---
name: install-bilibi
description: Install Bilibi on a Linux server for its owner, from nothing (rent a server, point a domain) or on a server they already have. Use when someone asks you to install, set up or self-host Bilibi. Needs a shell with ssh and the GitHub CLI.
---

# Install Bilibi

You install the official signed Bilibi release on one server for one person: **the owner**. You drive the installer; the owner claims the finished server with their own email and phone. Read the whole skill before you start. The human guide is [README.md](README.md).

## Rules you must not break

- **Never become the owner.** The owner's account is claimed only through the emailed link and 2FA on the owner's phone. Never create, unlock or reset the owner's account any other way: no SQL, no development seed, no `two-factor-reset`, no reading the claim link out of a mailbox or log. Never ask the owner for their Bilibi password or 2FA code.
- **Never skip a signature check.** Install only assets from the official release that pass verification. If a check fails, download again; never patch, rebuild or bypass it.
- **Never put a secret on a command line.** Relay passwords and tokens go on standard input (`--password-stdin`, `--cloudflare-token-stdin`). Never print them.
- **Never compile on the server.** The release is finished programs. Do not install Rust, Cargo or build tools there.
- **Resume at the first unfinished step.** On failure, follow `code` and `next` before retrying. Never replace an existing trust policy.

Root on the server can still do anything; these rules keep you from holding the owner's sign-in by mistake or shortcut. They are not a defence against a malicious administrator.

## 1. Download and verify the release (on your own computer)

Check the release before renting or changing a server. Use the newest published stable `app-v*` (or legacy `setup-v*`) release of `BelimbingProject/bilibi-try` (GitHub repository number `1462459642`).

This needs the GitHub CLI on your computer; if it asks you to sign in, run `gh auth login` first. The server itself needs no GitHub account.

Run this in Bash in a new folder on a trusted computer.

```bash
set -euo pipefail
tag=$(gh release list --repo BelimbingProject/bilibi-try --exclude-drafts --exclude-pre-releases --json tagName --jq '[.[] | select(.tagName | test("^(app|setup)-v[0-9]+[.][0-9]+[.][0-9]+$"))][0].tagName // empty')
test -n "$tag" || { echo "No stable Bilibi release found. Check the official releases."; exit 1; }
mkdir bilibi-release
cd bilibi-release
gh release download "$tag" --repo BelimbingProject/bilibi-try \
  --pattern "bilibi-${tag}-x86_64-unknown-linux-gnu.tar.gz" \
  --pattern 'bilibi-installer-x86_64-unknown-linux-gnu' \
  --pattern 'bilibi-server-tools.tar.gz'
for asset in "bilibi-${tag}-x86_64-unknown-linux-gnu.tar.gz" bilibi-installer-x86_64-unknown-linux-gnu bilibi-server-tools.tar.gz; do
  gh attestation verify "$asset" --repo BelimbingProject/bilibi-try \
    --signer-workflow BelimbingProject/bilibi-try/.github/workflows/release.yml \
    --source-ref "refs/tags/$tag" --format json \
    --jq '.[].verificationResult.signature.certificate.sourceRepositoryIdentifier' |
    awk 'NF { found=1; if ($0 != "1462459642") exit 1 } END { if (!found) exit 1 }' || { echo "REFUSED: $asset"; exit 1; }
done

tools=$(tar -xOzf bilibi-server-tools.tar.gz scripts/install-server.sh)
if grep -Fq 'install-server.sh trust <instance> --github' <<<"$tools" &&
   grep -Fq 'install-server.sh release <instance> <application archive> --tag' <<<"$tools" &&
   grep -Fq 'install-server.sh installer <instance> <bilibi-installer binary> --tag' <<<"$tools"; then
  echo "$tag uses per-instance trust"
elif [[ $tag == setup-v0.1.3 ]] &&
     grep -Fq 'install-server.sh release <instance> <setup archive> --repo' <<<"$tools" &&
     grep -Fq 'install-server.sh installer <bilibi-installer binary> --repo' <<<"$tools"; then
  gh attestation trusted-root > attestation-trusted-root.jsonl
  test -s attestation-trusted-root.jsonl
  echo "$tag verifies each file against the official repository"
else
  echo "Unknown installer for $tag. Check the official release instructions before provisioning."
  exit 1
fi
printf '%s\n' "$tag" > verified-tag
```

Keep the command set printed above for step 5. Stop on any failure. Never switch to an older release or another command set after a failed check. The [trusted root](https://cli.github.com/manual/gh_attestation_trusted-root) for `setup-v0.1.3` comes from the workstation independently of the release.

## 2. Ask the owner

Ask once for these details. Keep passwords out of your notes.

| Ask | Example | Used in |
| --- | --- | --- |
| Do you have a server? Its address and SSH access | `root@203.0.113.10` | step 3 |
| The web address for Bilibi, on a domain you control | `erp.example.com` | steps 4, 5 |
| Your organisation's name | `Example Trading` | step 7 |
| Your name, and the email address that will own the server | `Owner Name`, `owner@example.com` | step 7 |
| Outgoing mail (SMTP) relay: host, port, username and sender address | `smtp.example.net`, `587`, … | step 6 |

The owner needs the mail relay from their email provider or a transactional mail service. Production sends no mail without it, and the claim link is an email.

## 3. Get a server

For `setup-v0.1.3`, use a server without another Bilibi installation. Its installer service is shared by all instances.

**Have one:** it must run Ubuntu 24.04 or newer, Debian 12 or newer, Rocky Linux 10, RHEL 10 or Omarchy (Arch Linux) on x86-64, with systemd, at least 2 CPUs, 4 GB memory and 30 GB disk (the installer does not check these), ports 80 and 443 reachable from the internet and free, and root through `sudo`. Other services may run; the installer adds its own users, database cluster and Caddy sites without removing anything.

**Have nothing:** help the owner rent one in their own account at a cloud provider, with Ubuntu 24.04 LTS and their SSH public key. Examples:

- Hetzner Cloud: Console › Add server › Ubuntu 24.04, type CX32 or larger, add the SSH key, create. Note the public IPv4.
- DigitalOcean: Create › Droplets › Ubuntu 24.04, 4 GB memory or more, SSH key, create. Note the public IPv4.

Any provider works the same way. Check that you can connect as root or run `sudo -n true` over SSH.

## 4. Point the address here

Ask the owner to add a DNS record at their domain's DNS host: type `A`, name `erp` (for `erp.example.com`), value the server's public IPv4. Add `AAAA` with the IPv6 address too if the server has one. Wait until `getent ahosts erp.example.com` on the server prints that address. `create` refuses with `DNS_NOT_FOUND` while it does not resolve.

### Copy the verified files

From inside the workstation's `bilibi-release` folder, send the verified files over SSH to a new root-owned directory. Replace the example login and address with the owner's SSH details.

```bash
set -eo pipefail
tar -cf - . | ssh root@203.0.113.10 '
  set -e
  as_root=""
  if [ "$(id -u)" != 0 ]; then as_root="sudo -n"; fi
  dir=$($as_root mktemp -d /root/bilibi-release.XXXXXXXX)
  $as_root tar --no-same-owner -xf - -C "$dir"
  echo "$dir"
'
```

Save the directory printed by SSH. If the transfer fails, repeat it before continuing.

## 5. Run the installer (on the server)

Run as root in Bash. Use the directory printed in step 4. Keep `tag` and `i` set for the remaining steps.

```bash
set -eu
cd /root/bilibi-release.XXXXXXXX
tag=$(cat verified-tag)
mkdir tools
tar --no-same-owner -xzf bilibi-server-tools.tar.gz -C tools
i=tools/scripts/install-server.sh
```

Each `--json` command prints a `started` line, then a result. Continue only after `"state": "completed"`. On failure follow `code` and `next`, then rerun that command.

### Per-instance trust

Use this sequence only when step 1 reported per-instance trust. Pin the official repository and minimum tag before the first release.

| Step | Command |
| --- | --- |
| Create | `$i --json create production --role production --site erp.example.com` |
| Release trust | `$i --json trust production --github --repo BelimbingProject/bilibi-try --repo-id 1462459642 --minimum-tag "$tag"` |
| First release | `$i --json release production "bilibi-${tag}-x86_64-unknown-linux-gnu.tar.gz" --tag "$tag"` |
| Installer service | `$i --json installer production bilibi-installer-x86_64-unknown-linux-gnu --tag "$tag"` |

### Only for setup-v0.1.3

This installer checks the repository, workflow and tag separately for each file. It has no `trust` command.

Install the verifier prerequisites before `create`. On Rocky Linux or RHEL use `dnf install -y python3-snappy` in place of the first line.

```sh
apt-get update && apt-get install -y python3-snappy
install -D -m 0644 attestation-trusted-root.jsonl /etc/bilibi/attestation-trusted-root.jsonl
chmod 0755 bilibi-installer-x86_64-unknown-linux-gnu
```

| Step | Command |
| --- | --- |
| Create | `$i --json create production --role production --site erp.example.com` |
| First release | `$i --json release production "bilibi-${tag}-x86_64-unknown-linux-gnu.tar.gz" --repo BelimbingProject/bilibi-try --repo-id 1462459642 --tag "$tag"` |
| Installer service | `$i --json installer bilibi-installer-x86_64-unknown-linux-gnu --repo BelimbingProject/bilibi-try --repo-id 1462459642 --tag "$tag"` |

Both sequences continue with outgoing mail. A successful `release` may report that the verified release is already in service.

## 6. Outgoing mail

Pipe the relay password; never type it into the command:

```sh
printf '%s\n' "$RELAY_PASSWORD" | $i --json mail production --host smtp.example.net --port 587 \
  --tls starttls --username relay-user --from-address bilibi@example.com --from-name "Example Trading" --password-stdin
```

Use `--tls implicit_tls` for port 465. Ask the owner to type the password into your session's environment if you can, so it never appears in your transcript.

## 7. The owner claims the server

```sh
$i --json create-owner production --email owner@example.com --name "Owner Name" --company-name "Example Trading"
```

Rerun it with the same flags; it never creates a second owner. The result's `claim` field tells you where the owner is. Tell the owner what to do, wait, and rerun the same command to check:

| `claim` | Meaning | Tell the owner |
| --- | --- | --- |
| `sent` | The claim link was emailed | Open the email "Claim your Bilibi server", choose a password, sign in |
| `recently-sent` | A link went out under a minute ago | Use that email; rerun after a minute to send a new one |
| `password-chosen` | Password chosen, no 2FA yet | Sign in, open the 2FA link from the email, scan the QR code with an authenticator app |
| `claimed` | Password and 2FA done | Finished |
| `mail-not-ready` / `not-delivered` (failed) | Mail is not set up or the relay refused; `detail` says why | Fix step 6 (or the cause in `detail`), rerun |

The install is finished only at `claimed`. Then confirm with `$i --json status` and give the owner the address `https://erp.example.com`.

## If you were interrupted

A dropped connection or a killed command does not stop the installer on the server: the step keeps running there and finishes on its own. Only one step runs at a time, so a rerun waits for the earlier one and never races it.

1. Return to the verified directory from step 4. Restore `tag` and `i` from step 5. Run `$i --json status`. While its `detail` starts with "A run is in progress", wait a minute and run it again.
2. Read where each instance is, then rerun from the first step that is not done:

| `status` shows | Rerun |
| --- | --- |
| No instance, or "No instances" | Create |
| `current release` empty | For per-instance trust, run Release trust if `/opt/bilibi/production/trust/release.json` is missing. Then run First release for the selected tools. |
| `installer inactive` | Installer service from the matching table in step 5. An `idle` service is ready. |
| `mail not set up` | Outgoing mail (step 6) |
| Everything above done | `create-owner` (step 7) |

Never run `trust` twice.

## Error codes

| `code` | Meaning | What to do |
| --- | --- | --- |
| `OK` | The step finished | Next step |
| `USAGE`, `INVALID_INPUT`, `INVALID_COMMAND` | A flag or value is wrong, or your shell quoting changed the command | Recheck the selected tools and the matching command in step 5 |
| `NOT_ROOT` | Not running as root | Rerun with `sudo` |
| `OS_UNSUPPORTED` | Not a supported system | Use Ubuntu, Debian, Rocky Linux 10, RHEL 10 or Omarchy |
| `PYTHON_MISSING` | No Python 3 | Install `python3`, rerun |
| `DNS_NOT_FOUND` | The address does not resolve | Step 4, wait, rerun |
| `PACKAGE_INSTALL_FAILED`, `NETWORK_UNREACHABLE` | A package or key download failed | Check internet access and `/var/log/bilibi-install-server.log`, rerun |
| `SUDOERS_INVALID` | This system's sudo refused the installer's rule; nothing was changed | Report it with `/var/log/bilibi-install-server.log` |
| `PORT_IN_USE` | The chosen backend port is taken | Rerun with another `--port` or without it |
| `NO_INSTANCE` | `create` has not run | Run `create` |
| `NO_RELEASE` | No release in service | Run `release` |
| `TRUST_NOT_SET`, `TRUST_INVALID`, `PROOF_METHOD_WRONG` | The server has no valid pinned release policy, or the command gave the other proof kind | Pin each instance once through the terminal. For an existing instance, choose a minimum tag newer than its previously installed releases. Later changes use Software with fresh 2FA |
| `SIGNATURE_INVALID`, `SIGNATURE_WRONG_REPOSITORY`, `SIGNATURE_REPLAY`, `SIGNATURE_WRONG_CHANNEL` | The asset is not the official signed release, its setup tag is not newer than the highest admitted one of its channel, or it is a nightly where the server trusts setup tags (or the reverse) | Download the correct newer release from step 1; use Software Undo for a deliberate rollback; never bypass |
| `ARCHIVE_INVALID` | The archive or its checksum is damaged | Download again, rerun |
| `MAIL_NOT_READY`, `MAIL_NOT_DELIVERED` | `create-owner` cannot email the claim link: mail is not set up, or the relay refused | Step 6 (or the cause in `detail`), rerun |
| `MIGRATION_FAILED` | The database update failed; the previous release, if any, is back | Read `detail`; report it to the owner |
| `UNHEALTHY` | The service did not answer | Read `journalctl -u bilibi@production`, fix, rerun |
| `BACKUP_INVALID` | The backup is damaged, unknown, from a newer Bilibi or of another instance; nothing was changed | Read `detail` |
| `BACKUP_FAILED`, `RESTORE_FAILED` | No backup was made, or the restore stopped and the instance is back as it was | Read `detail` and `next`, rerun |
| `<STEP>_FAILED` | Any other failure | Read `detail` and `next`, rerun |

Any other failure from `create-owner` names its cause in `detail` and `next`.

## Out of scope

Updates after the install go through the owner's Software page. The server backs itself up every night; [Backup and restore](../backup-and-restore.md) has the restore command and how to copy a backup off the server. Connecting AI tools to the running server is not part of this skill.
