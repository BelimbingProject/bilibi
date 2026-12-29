# Install

Try Bilibi on your own computer first. Install Bilibi on a server when other people must use it.

## Choose where Bilibi runs

| You want to… | Use | Guide |
| --- | --- | --- |
| Try Bilibi, or build on it | Your own computer | [On your computer](#on-your-computer) |
| Run Bilibi for a business, with help from your AI | A server, installed by your AI | [On a server, with your AI](#on-a-server-with-your-ai) |
| Run Bilibi for a business, step by step | A server, installed by you | [On a server, by hand](#on-a-server-by-hand) |

A copy on your computer is for trying and building. Other people and AI websites cannot reach it.

## Choose a repository

Start from the app maker when you want your own product. Start from `bilibi` when you want to change Bilibi itself.

| You want to… | Clone |
| --- | --- |
| Run Bilibi for your business, with your own Domains and Extensions | [`bilibi-app-maker`](https://github.com/BelimbingProject/bilibi-app-maker) |
| Fix Bilibi, or build a Domain or Extension for everyone | [`bilibi`](https://github.com/BelimbingProject/bilibi) |

If you start in `bilibi`, you can keep your choices later with `./bilibi new my-bilibi`.

## On your computer

Use the commands for the repository you chose.

### What you need

- Ubuntu 24.04 or newer, Debian 12 or newer, or Arch Linux. Windows works through WSL2 with one of these.
- Git, Bash and a network connection.
- Python 3.11 or newer.
- A sudo password, to install the missing tools.

You do not need a GitHub account.

### Steps

**For your business**, start with the app maker.

```sh
git clone https://github.com/BelimbingProject/bilibi-app-maker my-bilibi
cd my-bilibi
./bilibi setup
./bilibi start
```

On first start, choose the Domains you need, such as Finance. You can also add them later with `./bilibi add finance`.

**To work on Bilibi itself**, start with the Platform.

```sh
git clone https://github.com/BelimbingProject/bilibi
cd bilibi
./bilibi start
```

The first build takes longer. When the sign-in page opens, sign in as `ai@agent.my` with the password `bilibi-dev`. This account exists only on a development copy.

Bilibi runs at <https://bilibi.localhost>. Leave `./bilibi start` running: it rebuilds when the code changes.

### Everyday commands

| Command | What it does |
| --- | --- |
| `./bilibi start` | Starts Bilibi |
| `./bilibi stop` | Stops the Bilibi of this folder, from any terminal |
| `./bilibi add finance` | Adds a Domain, such as Finance or Commerce. Run `start` again after it. |
| `./bilibi update` | Gets the latest changes |
| `./bilibi help` | Shows every command |

See the [app maker commands](https://github.com/BelimbingProject/bilibi-app-maker#start-here) or the [Platform commands](../../../README.md#run-it-locally).

## On a server, with your AI

Give your AI assistant the Install Bilibi skill. It installs the official signed release, and you claim the server with your own email and phone.

### What you need

- An AI assistant that can run commands, such as Claude Code or Codex.
- A domain where you can add a DNS record.
- A server, or an account at a cloud provider to rent one.
- An outgoing mail (SMTP) relay.
- A phone with an authenticator app, for 2FA.

### Steps

1. Tell your AI: "Install Bilibi on my server using this skill".
2. Give your AI the skill address: `https://github.com/BelimbingProject/bilibi/blob/main/docs/install-with-ai/SKILL.md`.
3. Add the DNS record and the mail relay details when your AI asks for them.
4. Open the claim email, choose your password and set up 2FA.

Your AI never learns your password or your 2FA codes. [Install Bilibi with your own AI](../../install-with-ai/README.md) says what the AI does and what only you do.

## On a server, by hand

`scripts/install-server.sh` sets up Dev, Staging and Production instances on one server.

The order of the steps:

1. Publish a release of your application.
2. Check the server tools, then create the instance.
3. Trust the release source, then put the release into service.
4. Set the outgoing mail.
5. Create the first owner. The owner gets a claim email.

[Running Bilibi on a server](../../server-install.md) gives every command, with examples.

## When something goes wrong

| What you see | What to do |
| --- | --- |
| `./bilibi start` names another folder that uses the same address | Add the `BILIBI_DEV_HOST` line that the message gives to `.env`, then start again |
| A migration says it requires a fresh database | Stop Bilibi, delete `.local/postgres18`, then start again. This deletes the data of this development copy. |
| Setup refuses your Python | Upgrade to Ubuntu 24.04 or newer, or Debian 12 or newer |
| The sign-in page loops back to itself | Open the exact address that `./bilibi start` printed |

Next: [Your first day](first-day.md).
