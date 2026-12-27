# Your first day

Sign in, protect your account, check your company, add the business areas you need, then invite your people.

## Words you meet first

| Word | Means |
| --- | --- |
| tenant | One customer: the data, people and settings of one business on an installation |
| company | A legal entity the tenant trades as, or trades with |
| desk | Access to work in one of the tenant's companies, subject to your roles. Choose the active desk in the top bar. |
| Domain | A business area, such as Finance or Commerce, added to Bilibi |
| AI bot | An AI you connect to Bilibi. It acts as you, with exactly your access. |

The [glossary](../../GLOSSARY.md) has the other words.

## 1. Sign in

Use the address and account you got at install.

| Where Bilibi runs | Sign in as |
| --- | --- |
| Your own computer | `ai@agent.my`, password `bilibi-dev` |
| A server installed for you | The account in your claim email |
| A tenant that someone else runs for you | The account in your invitation email |

## 2. Set up 2FA

Set up 2FA before you do real work, so a stolen password alone cannot open your account.

1. Open **My settings** in the account panel at the bottom of the sidebar.
2. Open the **2FA** tab and choose a method, such as an authenticator app.
3. Follow the steps on the page.

A Dev copy skips most 2FA checks. Staging and Production ask for 2FA as the tenant settings say.

## 3. Check your company

1. Open **Core → Companies** and check the name, code and address of your company.
2. If your business trades as more than one company, add each company on the same list.
3. If you have desks in more than one company, choose one in the top bar. A new record takes that company by default.

Company lists show only the companies where you have a desk (or all of them with **All desks**), whatever the top bar shows; contacts and trading companies stay shared across the tenant. With one desk, the top bar shows only the company name.

To work in another company, ask an administrator for a desk there (or **All desks**).

## 4. Add business areas

Bilibi starts with companies, people, addresses, users and settings. A Domain adds the work of one business area.

| Bilibi runs on | Add a Domain with |
| --- | --- |
| Your own computer | `./bilibi add finance` (or `commerce`), then `./bilibi start` |
| A server | **Administration › System › Software**: copy the installation commands, release them from your application, then put the release into service |

Commerce adds quotations, sales orders and delivery orders. Finance adds books, invoices and receipts.

## 5. Invite your people

1. Open **Users** in Administration and choose **+ User**.
2. Enter the name and email of the person.
3. Choose roles. **Staff** gives everyday work, without the Administration menu.
4. If the tenant has more than one company, give the person a desk in each company where they work. With one company, Bilibi gives the desk in that company.
5. Send the invitation. The person chooses a password from the email.

For a narrower role, copy **Staff** and remove the permissions the person does not need. [People and roles](../onboard/people.md) has the steps.

## 6. Connect your AI bot

Your AI bot can do the next steps with you: check the setup, prepare records and fill in lists.

[Connect your AI bot](ai-connect.md) has the steps.

## At the end of the first day

- You can sign in with your password and 2FA.
- The details of your company are correct.
- The Domains you need are added.
- Your people have accounts and roles.
- Your AI bot answers `hello`.

Next: [set up selling and invoicing](../onboard/README.md).
