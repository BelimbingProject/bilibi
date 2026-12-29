# Connect your AI bot

Paste one prompt into your AI program, approve the connection in your browser, then choose what the AI bot may save without asking.

An AI bot acts as you, with exactly your access. It cannot do more than you can do in Bilibi.

## What you need

- An AI program that can use MCP servers, such as Claude Code or Codex.
- A Bilibi address that the AI program can reach. A copy on your own computer works only with an AI program on the same computer.
- An AI plan that allows a personal AI bot. [AI plans for personal and shared apps](../ai-plans.md) compares the plans.

A connection is personal. Do not connect one AI bot for several people through the account of one person: Audit then records the work of everyone as the work of that one person.

## Connect

1. Open **My settings → AI Connect**.
2. Copy the connection prompt.
3. Paste the prompt into your AI program.
4. Your AI program opens an approval page in your browser, or shows a code. For a code, choose **Enter a code** on AI Connect and type the code.
5. Check the name of the AI program and the Bilibi address on the approval page.
6. Choose **Approve connection**.
7. Go back to your AI program. Your AI bot calls `hello` and tells you the Bilibi name and the permission level.

The approval page shows the name that the AI program gives. Approve only an AI program that you started yourself.

### Connect from the command line

You can also add the Bilibi address yourself. Copy the address from AI Connect. It ends in `/mcp`.

| AI program | Command | Then |
| --- | --- | --- |
| Claude Code | `claude mcp add --transport http bilibi "https://<your Bilibi address>/mcp"` | Sign in with `/mcp` in Claude Code |
| Codex | `codex mcp add bilibi --url "https://<your Bilibi address>/mcp"` | Run `codex mcp login bilibi` |

Start a new conversation in the AI program if the Bilibi tools do not show.

## Choose what your AI bot may save

Each connection has one permission level. Change the level under **Permissions** on AI Connect, or ask your AI bot to change it.

| Level | Your AI bot |
| --- | --- |
| Ask before saving | Prepares each change for you to approve before Bilibi saves it |
| Save without asking | Saves a change after Bilibi checks it, without your approval |
| Full access | Saves like Save without asking. Bilibi also skips checks that apply only to AI bots. |

- A new connection starts at **Full access**, up to the limit for your role.
- Lowering the level works at once.
- Raising the level opens a page where you confirm the change.
- Every level keeps the 2FA checks of your tenant.

### Approve a change

At **Ask before saving**, your AI bot shows a review of each change. Check every record and value, then choose **Approve**. A large review saves in batches. If a later batch stops, earlier saves stay in the **Receipt**. If a record changed after you reviewed it, Bilibi may stop the save and ask you to review the updated details. Check the new values before approving again.

If your AI program cannot show the review, your AI bot gives you a link. Open **To do** in the bell to see recent reviews. Choose **See all AI reviews** when shown, or search for **AI reviews** to open the full list. From a review page, choose **AI reviews** to open the list.

If the open review offers **Check saved entries**, select it to refresh the receipt without sending another save. When you reopen a partial review, check the unticked entries before including them. Re-enter any unsaved edits you still want. When all included entries are saved, choose **Finish review** if the review is still open.

## See what your AI bot did

Open **AI Chat** in the sidebar, then choose the **AI** tag in the status bar. **Recent activity** lists the reads and changes of your AI bots, newest first.

- On other pages, the **AI** tag opens AI Chat beside the page.
- Without **AI Chat** in your menu, the **AI** tag opens **Recent activity** on every page.

To check one change:

- Each change also shows in record history and Audit, with the AI bot named beside you.
- Your AI bot shares the record links Bilibi can verify for your current access. Open a link to check the record.

## Send a message to your AI bot

Open **AI Chat** in the sidebar and start a message with the `@handle` of your AI bot. Find the handle on AI Connect.

Your AI bot reads the message when it next checks in, unless the AI program listens for messages. The status above the message box says which.

## Pause or end a connection

The connection stays on after you sign out of the browser. Bilibi renews it, with no end date.

| To… | Do this on AI Connect |
| --- | --- |
| Pause your AI bot | Turn the connection off in **Status**. Turn it on again to continue. |
| End the connection | Revoke it. Connect again to use the AI bot. |
| Stop a second copy of the same AI program | Choose **Replace existing connections** when you approve the new one |

A connection also ends when you reset your password, or when a copy of the connection credentials is used again. **Show earlier connections** on AI Connect gives the reason.

## When the connection stops

Ask your AI bot to call `hello`. The answer tells you where the problem is.

| Your AI bot sees | Cause | What to do |
| --- | --- | --- |
| No answer | The AI program cannot reach Bilibi | Check the address. A copy on your own computer works only with an AI program on the same computer. |
| A page of HTML | A firewall or CDN in front of Bilibi blocked the AI program | Skip the browser check for `/mcp`, `/api/v1/` and the other paths that programs call. [Server installation](../../server-install.md#a-firewall-identity-proxy-or-cdn-in-front-of-bilibi) lists the paths. |
| `invalid_token`, or "sign in again" | The connection ended | Connect again. AI Connect shows why the old connection ended. |
| `ai_switched_off` | You turned the connection off | Turn the connection on in **Status** on AI Connect |
| `ai_tenant_off` | An administrator turned AI Connect off in this tenant | Ask a tenant administrator |
| `review_required` on a save | The level is **Ask before saving** | Approve the review, or raise the level |
| A refused operation after `hello` works | You do not have the permission | Ask an administrator for the role |

## For administrators

Tenant owners and Core administrators control AI Connect for the whole tenant, under **Tenant administration** at the bottom of AI Connect.

- **Access in this tenant:** turn AI Connect on or off for everyone in the tenant.
- **AI permission limits by role:** set the highest level each role may choose.
- **Step-up 2FA:** ask for 2FA before a person approves a connection or raises a level. Set it at **Administration › Security › Access › Step-up 2FA**.

Next: [set up selling and invoicing](../onboard/README.md) with your AI bot.
