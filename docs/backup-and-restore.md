# Backup and restore

**A Bilibi server backs up its database, uploaded files and keys every night, and one command brings a backup back.** A server made with `scripts/install-server.sh` does this without any setup.

| You want to | Run on the server |
| --- | --- |
| Back up now | `sudo bilibi backup production` |
| See the backups | `sudo bilibi restore production` |
| Restore the last good one | `sudo bilibi restore production latest` |
| Restore another one | `sudo bilibi restore production 2026-12-29T180012Z` |
| Copy the last good one to another computer | [Copy a backup off the server](#copy-a-backup-off-the-server) |

> [!WARNING]
> Backups stay on the server's own disk until you set a second backup folder or copy them somewhere else. A lost disk takes every backup stored on it.

## What a backup holds

| Part | What it is |
| --- | --- |
| `database.dump` | Every record, in PostgreSQL's own dump format |
| `files/` | Uploads and documents from the instance's `data/` folder, and from any other folder that `media.disks` or `artifacts.storage_root` names |
| `env` | The instance's settings, with the keys that open its saved secrets |
| `files.json`, `manifest.json` | The size and SHA-256 of every part, and the number of rows in every table |

Each backup is one folder, `/var/backups/bilibi/<instance>/<UTC time>/`, that only root can read. `latest` points at the last good one. A file that did not change since the backup before takes no extra space.

A backup does not hold the program, Release trust, the GitHub App or the Cloudflare token. The [server setup commands](server-install.md#the-short-version) make those again.

## When a backup counts as good

**Each backup is restored into a scratch database before it counts.** Every table there must have exactly the rows the live database had at the moment of the backup. A backup that fails this check is thrown away, and `latest` stays on the one before.

## When backups run

A timer asks every hour whether the nightly backup is due. If the server was off or a try failed, the next hour tries again. People can keep working during a backup.

To change these, open **Administration › System › Settings** and search for "backup".

| Setting | Default |
| --- | --- |
| Nightly backup | On |
| Backup hour, in the business's timezone | 2 |
| Days to keep backups | 14 |
| Second backup folder | Blank (no second copy) |

Older backups are deleted after each good backup, but the last good one is never deleted. The disk needs room for one more copy of the database while a backup is checked; a backup that would not fit stops first and says how much space it needs.

**Administration › System › Software › Releases** shows the last good backup. The page warns you when a backup failed, or when there is none from the last two days, and the server owner is told once by email and in the bell.

To see the last runs: `journalctl -u bilibi-backup@production`.

## Copy to another disk

Set **Second backup folder** to the absolute path of an existing folder on the other disk or mounted storage, such as `/mnt/backups`. Leave it blank to stop copying. Mount the disk before setting the folder; use a separate disk if you need protection from the loss of the server disk.

Each backup is copied to `bilibi-<instance>/<UTC time>/` inside that folder and every file is checked against its SHA-256 before the copy is finished. The same retention period applies to both locations. The backup folder is private to root because backups contain all records and secret keys. The chosen folder and its parents must be owned by root and not writable by other users. A missing disk or failed copy is reported by the server-problem check; the local backup remains available and the next hourly run retries. Reconnect the disk or fix the reported error. If you replace a lost disk, choose a new folder on it. To restore a copy, run `sudo bilibi restore production /mnt/backups/bilibi-production/<UTC time>`.

The server remembers the destination after its first copy and warns if that disk disappears or is replaced. An unmounted folder cannot be distinguished from an intended local folder on the first copy, so check that the disk is mounted before setting it.

## Update server tools

If Software says the second copy is not active, download the server-tools archive and installer for the current application release. [Verify the server-tools archive](server-install.md#verify-the-server-tools-first), extract it, then run its [`installer` command](server-install.md#the-installer-service) for this instance. The command updates the backup service and its tools. Do this once for each instance: from then on, [every update from the Software page](server-install.md#updates-also-bring-the-server-files) brings them.

## Restore

```sh
sudo bilibi restore production latest
```

Bilibi pauses, and people see the waiting page. The command then does this:

1. Checks the SHA-256 of every file in the backup. A damaged backup is refused before anything stops.
2. Backs up the instance as it is now, so you can go back.
3. Restores the database beside the live one and compares the rows of every table.
4. Updates the restored database for the installed release, when the backup is from an older one.
5. Puts the files back. A file added since the backup stays.
6. Swaps the databases and keys, starts Bilibi and checks that it answers.

**If any step fails, the instance goes back to the database and keys it had.** The message says what failed and what to do next.

After a restore:

- Everything entered since the backup is gone from Bilibi. It is in the `before a restore` backup from step 2; restore that one to go back.
- An email that was waiting to be sent when the backup was taken may be sent a second time.
- An install or Undo that was waiting or running at that moment is marked interrupted and does not start again.

### When the live database is broken

If step 2 cannot back up the live database, the command stops and gives you this one to run:

```sh
sudo bilibi restore production latest --without-safety-backup
```

It keeps the broken database beside the restored one as `bilibi_production.replaced`.

### A backup from a newer or other instance

- A backup from a newer Bilibi than the one installed is refused, because a database only updates forward. Install the release it names, then restore.
- A backup restores only into an instance of the same name. A second copy under another name would send the same emails and reminders again.

## Copy a backup off the server

Run this on the other computer. It copies the last good backup into one file:

```sh
ssh root@app.example.com tar -C /var/backups/bilibi/production -chf - latest > bilibi-production.tar
```

> [!WARNING]
> The file holds every record and the keys that open the saved secrets. Keep it encrypted, and only where you would keep the database itself.

## Move to a new server

1. Set up the new server with the same instance name and put a release in service: `create`, `trust`, then `release`, as in [the short version](server-install.md#the-short-version). Use the release the backup came from, or a later one.
2. Copy the file to it and restore:

```sh
sudo bilibi restore production /root/bilibi-production.tar
```

The new server keeps its own address and database password, and takes the keys, mail settings, records and files from the backup.

Stop the old server first if it is still running, so the two do not both send emails.

## Practise a restore

A restore you have never tried is a guess. Once in a while, restore the last file you copied on a spare machine that cannot send email, sign in, and open a record and a document you know. [The restore proof](server-proof/README.md#prove-backup-and-restore) does this in a disposable server.

## For someone adding another off-server destination

There is no built-in copy to S3 or similar object storage yet. The folder is laid out so one can be added without changing the backup itself:

- A finished backup folder never changes, and its `manifest.json` is written last.
- `files.json` gives the SHA-256 of every file, so a copy can skip what the destination already holds.
- `/opt/bilibi/<instance>/backup.json` says when the last good backup was taken and whether the last try worked. It holds no secrets.
