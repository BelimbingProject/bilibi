# Server problems

**Use it for:** telling the installation owner about something wrong with the server that nobody is looking at, by adding a check.

**Not for:** telling people about their own work (use `base/notifications`).

The server runs every check each five minutes. A problem found twice running goes to the owner's bell and email once, and is listed on **System Info** until a later run finds it gone.

| Problem | When |
| --- | --- |
| The server disk is almost full | The data folder or the system disk has less free than `monitor.disk_free_percent`. It clears with 2 points to spare. |
| Background jobs are stuck | A job has been due longer than `monitor.job_wait_minutes` and no slot took it. Jobs waiting their turn in a per-tenant order are not counted. |
| Email cannot be sent | No mail server is set up, or it refuses the connection or sign-in. |
| The last backup failed | A server install's nightly backup could not be taken ([`base/software`](../software/README.md)). |
| No backup in the last two days | The nightly backup is on and has not succeeded for 48 hours. |

## Settings

All three are under **Server problems** in System Settings, for the server owner.

| Setting | Default | Meaning |
| --- | --- | --- |
| `monitor.email_owner` | on | Email the owner. The bell gets them either way. |
| `monitor.disk_free_percent` | 10 | Disk space warning, 1 to 90. |
| `monitor.job_wait_minutes` | 30 | Stuck job warning, 5 to 1440. |

## Add a check

A module that owns something that can fail unseen contributes it here, as `base/software` does for backups. Do not send your own mail about it.

1. Implement `Check`: return `Some(Problem)` while it is wrong and `None` when it is fine. A `Problem` is a short title and one sentence on what to do.
2. Register it as a service holding `CheckService`.
3. Contribute `ServerCheck { service }` under `CHECKS`. The entry id (`backup`) names the problem; keep it across releases.

`src/checks.rs` holds three to copy.

## How it sends

- The email goes straight to the mail server, never through the queue, so stuck jobs cannot hold it back.
- An email that fails is tried again each run. A mail outage is therefore reported once mail works again; until then the bell and System Info show it.

## When the server is down

A server that is down cannot report itself, so on a server install a second, short program runs every five minutes (`bilibi-web watch --instance NAME`, started by `bilibi-watch@NAME.timer`).

- It asks the instance's `/health` and calls `Monitor::watched` with the answer.
- After two bad answers running it mails the owner **The server is down**, once, and **The server is back** when it answers again.
- While the server is up it keeps the owner's address in the data folder, so it needs no database to send. Turning `monitor.email_owner` off removes the address.
- A computer that is off cannot say so. Watch `/health` from outside too ([server install](../../../docs/server-install.md#watching-that-it-is-up)).

## Walkthrough

`examples/monitor-walkthrough.rs` opens, mails, repeats and clears problems, and plays a server going down, against a disposable database: `scripts/run-walkthroughs.sh monitor`.
