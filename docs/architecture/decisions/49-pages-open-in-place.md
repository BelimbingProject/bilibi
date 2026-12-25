# ADR 49: Pages open in place, and a page already shown is kept

**Document Type:** Architecture Decision Record
**Status:** Accepted; opening in place is built, keeping pages is not yet
**Agents:** claude-code/fable-5.2, claude-code/opus-5.6 (authors)
**Scope:** How the workspace moves from one page to another (`apps/web/src/live.rs`, `apps/base/ui/assets/live.js`)
**Last Updated:** 2026-12-25

## Context

Every menu or record click loaded a new document. The browser threw the shell away, ran about 510 KB of scripts again, opened a new socket, and the server drew the page twice: once for HTTP and once when the socket mounted it. On a phone with 130 ms of network delay a menu click took 2.5 s to show a list, and going back to a tab just left took 1.7 s.

The live socket could already mount a page and patch it into the document. Back inside one document did so. Ordinary links did not use it.

The owner decided on 2026-12-25 that pages may swap only their content and that a page already shown may be kept, and accepted the trade-offs listed under Decision.

## Decision

**A page of the workspace opens in place, and the browser shows a page it has already shown at once while it asks the server for it again.**

### Opening in place (built)

1. A plain click on a link to another page of the site, Back and Forward send the address over the open socket (`navigate` with `in_place`). The server mounts the page and answers with it, and the browser puts it inside the shell that is already there. The address and the tab's title change with the content.
2. The server still decides everything. It resolves the route, checks access and draws the page for every request, exactly as a full load does. The browser holds no permission and no data of its own.
3. The new page replaces the old page's content whole. One page is never reconciled into another, because that would hand a typed value, an open dialog or a hook's state to a field of the next page. Until the new page arrives, nothing the old page raises is sent, because the server would hand it to the page that takes its place.
4. The page is sent as soon as its own body is drawn and its panels follow, as they do after a full load. Waiting for them would make a page with a slow panel open later than a full load does.
5. A page keeps its full load when it cannot be shown in place. The server answers such a request with a full load of the address, and HTTP draws the page, its refusal card, a missing record's redirect or the 2FA cover. These keep a full load:
   - a download, a posting link, a link to another site and a link that opens a new tab;
   - a page with no live state, a public page and the customer portal;
   - a standalone review and a page inside a workspace tile;
   - a page that asks for 2FA, because the full load records each visit and extends the 2FA window, and every link while a 2FA cover is on screen;
   - any page the server refuses or fails to mount;
   - every page while the socket is down;
   - a page change with no page after 3 seconds, or whose link is pressed again while it waits, because a socket can stay open and no longer answer, and a page change must never be worse than a full load.

   Back or Forward to a page that cannot be drawn in place is an ordinary load, and the page left sends nothing more, so no late answer can replace what the person asked for.
6. After an update the next page loads in full. The document names the stylesheet and scripts it loaded, the server names the current ones with each page, and a difference ends opening in place for that tab, so no tab keeps running old scripts.
7. Focus moves to the new page, to its autofocus control when it has one, and a screen reader hears the page's name. A link starts at the top or at the fragment it names. Back returns to where the page was left.

### Keeping a page already shown (accepted, not built)

1. The browser keeps the content of pages this tab has shown, by address, in the tab's memory only. It is never written to storage, and a full load empties it.
2. Returning to a kept page shows it at once and asks the server at the same moment. The server's answer corrects the page or replaces it with the refusal. The server draws the page and checks access every time, as above.
3. A page that asks for 2FA is never kept.
4. Kept pages are marked with the account, tenant and company they were drawn for. All of them are dropped on a tenant or company switch, including one made in another tab, on sign-out, on an account change and on any mismatch.
5. A kept page carries no draft, and nothing it raises is sent before the server has mounted the page again.

### Accepted trade-offs

- A page the person returns to can show old figures for about half a second on a slow connection before the server's answer corrects it.
- A person whose access was removed may glimpse the page they had already seen before "Access denied" replaces it. The server sends nothing new: the browser shows only what it already held.
- A tab left open across an update keeps its old scripts until its next page change.

## Rejected alternatives

- **Let the browser or a proxy cache pages:** pages hold private data and are marked never to be stored. A kept page in one tab's memory gives the speed without leaving a copy on disk or in a shared cache.
- **Fetch each page's HTML over HTTP and swap the body:** the server would still draw the page twice, once for HTTP and once for the socket mount, and the socket would still have to remount. The socket already mounts pages.
- **Draw pages in the browser from JSON:** rendering, escaping and authorization live on the server, and a Domain owns no JavaScript. A second renderer would have to be kept equal to the first.
- **Reconcile the new page into the old one:** the patcher keeps typed values and open dialogs by element, which is right for one page and wrong across two.
- **Fetch a page while the pointer rests on its link:** measured, the server drew the page twice and the click waited behind the first drawing.
- **Keep pages on the server instead:** mounted state for every page a tab has visited would hold memory per session and still go stale. The short resume after a dropped socket ([ADR 41](./41-live-state-resumes-after-reconnect.md)) stays a separate thing.
- **Keep pages in `sessionStorage` or rely on the browser's back-forward cache:** both outlive the tab's memory, and neither can be emptied reliably when a session, tenant or company changes.

## Consequences

- A live page of a Domain or Extension opens in place with no change. A page with no live state keeps its full load.
- The tab's title of a page opened in place is the page's fixed name, or its heading on a page of one record. A record page therefore shows the record's name as its heading, as the Platform's own record pages do.
- A page is no longer a new document each time. A hook releases what it holds in `destroy`, and nothing may depend on a load event running again.
- A page reached in place and by a full load is the same page, because the same route guard and the same owner draw it. The first page of a visit and every fallback are full loads, so HTTP stays a complete path.

## Revisit when

- A kept page turns out to show something that must not be glimpsed after access is removed, beyond pages that ask for 2FA. Then pages need a way to say they are never kept.
- A Domain page needs a script of its own.
- Browsers give a reliable way to drop back-forward cache entries on a session change.
