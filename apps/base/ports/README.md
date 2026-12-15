# bilibi-ports

**Use it for:** asking another Domain or Extension a question and getting the answer now, or having it write a record of its own inside your write, or `Unavailable` when it is not mounted.

**Not for:** a crate dependency between Domains or reading another module's tables.

Ports (`base/ports`) let a module ask another Domain or Extension a question and get the answer straight away, without either module depending on the other.

## What is a port?

A port is a named question one module answers for others. Two examples: "what is on this purchase order line?" and "who is this employee?". Any module can ask it by name. If no mounted module answers that name, the caller is told so and carries on without it.

Here is the whole idea in one example. Finance Payables wants to show a three-way match, so it needs a purchase order line from Supply Chain:

1. Supply Chain answers a port named `supply_chain/purchasing.order_line`. It says what a request looks like and what the answer looks like.
2. Finance Payables asks that port by name, inside its own transaction, and gets the order line back.
3. If Supply Chain isn't mounted, Finance Payables gets `Unavailable` and shows "matching unavailable" instead.

Notice what is **not** there:

- Neither crate depends on the other.
- Neither module descriptor names the other.
- Neither reads the other's tables.

Each Domain composes and boots on its own. Finance builds and runs without Supply Chain; matching is then simply unavailable.

This module owns no tables. It only keeps the list of which mounted module answers which port.

> [!NOTE]
> Rust cannot call a facade it finds at run time, so the provider registers a call that takes and returns JSON instead.

You may already have questions: who checks permissions, what does the answer see of my unsaved work, what if the two sides disagree on the shape? Don't worry, we cover each of these below.

## Ports or events: which to choose?

Bilibi has two ways for one Domain or Extension to use another without depending on it. Ports are one; events (`apps/base/events/README.md`) are the other.

**Use a port when you need an answer now.** The caller asks inside its own transaction and gets a reply straight away. The module behind the port may be unmounted, so the caller must handle `Unavailable`. A typical case is Payables reading a purchase order line to show a three-way match.

**Use an event when the reaction can happen later.** The publisher records a fact, commits, and moves on. It never waits for the reaction, and the subscriber keeps its own copy. A typical case is Payables copying a goods receipt after Supply Chain saves it.

| | Port | Event |
| --- | --- | --- |
| Timing | Now, inside the caller's transaction | After the publisher commits |
| Can the other side refuse? | Yes | No |
| Other side unmounted | Caller gets `Unavailable` | Publisher carries on |

> [!WARNING]
> Never link Domains or Extensions any other way: no Cargo dependency, no descriptor edge, no SQL on another one's tables.

## Answering a port

A module that answers a port is called the **provider**. Answering takes two steps: write the call, then register it under a name.

### Naming and declaring

Each port is one call, with its own ID in the provider's namespace. The ID has the form `<module ID>.<snake_case name>`, for example `supply_chain/purchasing.order_line`. The provider also lists `base/ports` among its dependencies, so the module graph shows which modules answer ports.

**Boot refuses a port that breaks either rule:** one named outside the contributing module's namespace, or one contributed by a module that does not depend on `base/ports`.

### Writing the call

Here is a complete provider:

```rust
struct OrderLinePort;
impl PortProvider for OrderLinePort {
    fn call<'a>(&'a self, client: PortClient<'a>, scope: &'a Scope, body: Value) -> PortFuture<'a> {
        Box::pin(async move {
            let OrderLineRequest { company_id, line_id } = request(body)?;
            let line = on_client!(client, |c| order_line(c, scope, company_id, line_id).await)?;
            answer(&line)
        })
    }
}
inventory::submit! { Contribution::new(PORTS, "supply_chain/purchasing.order_line", provenance!(), &Port { provider: &OrderLinePort }) }
```

Notice the three helpers it uses:

- **`request`** reads the documented request. Any other shape is answered with `Invalid`.
- **`on_client!`** unpacks the caller's client, so the provider can call its own `&impl GenericClient` facade. We need this because `GenericClient` is sealed and can't travel inside a trait object.
- **`answer`** turns the reply into JSON.

### Permissions stay with the provider

The facade checks the provider's own capability against the caller's scope, exactly as it does for any other caller. **A port is never a way around authorization.** A consumer that holds its own capability but not the provider's is refused by the provider.

A consumer's system job that calls a provider it may run without declares the provider's capability for its own principal through Authz's `OPTIONAL_CAPABILITIES` (`apps/base/authz/README.md`, "Optional capabilities"). The provider checks its own capability; it never accepts the consumer's instead.

### Documenting the shape

Write the request and the answer in the provider module's README. **That documented shape is the whole contract.** The consumer never sees the provider's Rust types; it reads only what the README says.

> [!TIP]
> Treat a change to the documented shape like a change to a public API. Every consumer has its own copy of the types, and none of them will update by themselves.

## Asking a port

A module that asks a port is called the **consumer**. The consumer depends on `base/ports`, **never on the provider**. It looks up the `Ports` service (`base/ports.directory`) and calls the port by ID, using its own serde types for the documented shape:

```rust
let ports = services.get::<Ports>(bilibi_ports::SERVICE)?;
match ports.call::<_, OrderLine>(&tx, scope, "supply_chain/purchasing.order_line", &request).await {
    Ok(line) => ...,
    Err(PortError::Unavailable(_)) => ... // the module's own "matching unavailable" state
    Err(error) => ...,
}
```

The call passes two things through to the provider: your client and your scope.

### Your client, so the provider sees your unsaved work

The client is a pool connection, a `Transaction` or a `MutationTransaction`. The provider runs on that same client. So if you call inside a transaction, the provider sees your uncommitted writes and takes part in your locks.

### Your scope, unchanged

The sealed scope passes through as it is, with its actor, agent facet and impersonator. The provider acts for the same person you act for.

### Hiding a control before it fails

`Ports::available(id)` tells a page whether any mounted module answers a port. Use it to leave out a button or link, rather than offer one that would only answer `Unavailable`.

## A port that writes

Use a write port when your write needs a record another Domain owns, now: the person presses one button, the other Domain makes its record, and you keep the reference to it, all or nothing. A sales deal that raises a formal quotation in another Domain is the typical case. If the other side can react later, use an event instead.

A write port has the same ID rules, the same JSON request and answer, and the same `Unavailable` as any port. Two things differ.

**The provider writes on your write.** You pass your own `MutationTransaction`. The provider calls its own audited facade with it, so its changes are audited under your actor and action, and commit or roll back with yours.

```rust
struct CancelLinePort;
impl PortWriter for CancelLinePort {
    fn write<'a>(&'a self, tx: &'a mut MutationTransaction<'_>, scope: &'a Scope, body: Value) -> PortFuture<'a> {
        Box::pin(async move {
            let OrderLineRequest { company_id, line_id } = request(body)?;
            answer(&cancel_line(tx, scope, company_id, line_id).await?)
        })
    }
}
inventory::submit! { Contribution::new(WRITE_PORTS, "supply_chain/purchasing.cancel_line", provenance!(), &WritePort { writer: &CancelLinePort }) }
```

```rust
match ports.write::<_, OrderLine>(&mut tx, scope, "supply_chain/purchasing.cancel_line", &request).await {
    Ok(line) => ...,                          // keep the reference, then commit
    Err(PortError::Unavailable(_)) => ...,    // nothing changed; carry on without it
    Err(error) => return Err(...),            // roll back
}
```

**An error ends your write.** After `Refused` or `Shape` your transaction can no longer commit, even if you catch the error, because the provider may have written before it failed. Roll back and tell the person. `Unavailable` changes nothing, so you may carry on.

A few rules follow from that:

- **Provider:** check your own capability inside, as always. Answer a refusal the person can fix (a missing price, a retired customer) as part of your documented answer, decided before your first write, so the consumer can show your message. A port error carries no message.
- **Consumer:** ask `Ports::writable(id)` before offering the control. Make the port call the last step that can fail for a reason the person could fix.
- **One ID is one call.** Boot refuses an ID contributed both as a port and as a write port.

## When a call doesn't work

A call can fail in three ways. Only one of them means "something is wrong".

- **`PortError::Unavailable`:** no mounted module answers this port. This is not a failure. Show your module's own "unavailable" state, such as "matching unavailable" or "nothing to post".
- **`PortError::Refused`:** the provider answered with its own error. That is `Forbidden` when the caller lacks the provider's capability, `NotFound` for a record this scope may not see, `Invalid` for a request it does not accept, or a database failure.
- **`PortError::Shape`:** the two sides disagree on the documented shape. One side has drifted from the provider's README, and that needs fixing in code.

## Reference

| Item | Value |
| --- | --- |
| Catalog providers contribute to | `PORTS` (`base/ports.ports`) |
| Catalog providers of a write port contribute to | `WRITE_PORTS` (`base/ports.write_ports`) |
| Catalog a tax-code provider contributes to | `TAX_CODES` (`base/ports.tax_codes`) |
| Service consumers look up | `SERVICE` (`base/ports.directory`) |
| Port ID | `<module ID>.<name>`; the name starts with a lowercase letter, uses only `a-z`, `0-9` and `_`, and is at most 64 characters |
| Clients accepted | pool connection, `Transaction`, `MutationTransaction`; a write port takes `&mut MutationTransaction` |
| Errors | `Unavailable`, `Refused`, `Shape` |
| Tables owned | none |

## Seeing it work

`apps/web/examples/ports-reference.rs` is a consumer of the reference provider `fixtures/containers/port_reference`. That provider is a reference Domain that is never mounted in the Platform; the example's header gives the mount and unmount commands.

With nothing mounted, the example shows `Unavailable`. With the provider mounted, it shows:

- a typed answer
- the provider refusing an account that lacks its capability
- tenant isolation
- a pending write seen only through the caller's transaction
- refused request and answer shapes
- a write port whose change commits and rolls back with the caller's write and is audited once
- a refused write port leaving the caller's write unable to commit

## Where to go next

- **Reacting after another Domain commits:** see events in `apps/base/events/README.md`.
- **Writes, transactions and `MutationTransaction`:** see `apps/base/database/README.md`.

## Record facts

Contribute a `RecordFact` to `RECORD_FACTS` with a record kind and an ordinary port owned by the same module. The port accepts `{ "id": "<record id>" }` and returns `{ "label": "...", "value": "..." }`; it must check the reader and resolve the record within the supplied scope; for display checks use Authz `holds_proof`, whose read-only decision does not write the authorization log. Its read must be cheap and return no markup.

Record pages call `Ports::record_facts` and render the results with `bilibi_ui::RecordFacts`. Boot rejects more than eight contributions for one record kind. The page releases its connection and runs at most four providers concurrently, each on its own child unit and read-only transaction. A 75 ms PostgreSQL statement timeout and a shared 100 ms deadline bound the work, including waiting for a pool slot. Refusals, errors, oversized values and timeouts are omitted. A provider must use asynchronous, bounded reads and never perform writes or blocking work.

## Company tax-code catalog

A mounted module may contribute one `TaxCodeCatalog` to `TAX_CODES` (`base/ports.tax_codes`) so another Domain can list a company's active tax codes without a Domain-to-Domain dependency or a shared tax module. Boot refuses more than one mounted provider, a port ID outside `<module ID>.<snake_case name>`, or a module that does not depend on `base/ports`.

```rust
struct FinanceTaxCodes;
impl TaxCodeProvider for FinanceTaxCodes {
    fn list<'a>(&'a self, client: PortClient<'a>, scope: &'a Scope, company_id: i64) -> TaxCodeFuture<'a> {
        Box::pin(async move {
            on_client!(client, |c| list_active_tax_codes(c, scope, company_id).await)
        })
    }
}
inventory::submit! { Contribution::new(TAX_CODES, "finance/receivables.tax_codes", provenance!(), &TaxCodeCatalog { provider: &FinanceTaxCodes }) }
```

Consumers call `Ports::tax_codes(client, scope, company_id)` on their own client or transaction (`&Client`, `&Transaction`, `&UnitTransaction`, `&MutationTransaction`, or `OperationClient::sql_client()`), keeping a single connection per unit of work (ADR 38). `Ports::tax_codes_available()` tells a page whether a provider is mounted.

- **Unavailable vs empty:** `Ok(None)` means no provider is mounted, so the caller falls back to free text. `Ok(Some(codes))` means a provider is mounted; an empty `Vec` means that company has no active tax codes configured.
- **Shape:** each `TaxCode` carries only `code: String`, `rate: Decimal` (percentage, such as `6` or `8.00`), and `name: String` — never accounting internals such as ledger account IDs.
- **Tenancy and authorization:** the call takes a sealed `&Scope` and `company_id: i64` (`company_id <= 0` is refused with `Invalid` when a provider is mounted). The provider must filter strictly by `scope.tenant()` and `company_id`, return only active tax codes in a deterministic order, and **must not require a Finance-only role** so sales staff can read active tax codes for companies they work in without holding Finance capabilities.

`apps/base/ports/examples/tax-codes-walkthrough.rs` proves unmounted fallback, mounted reads, tenant and company isolation, inactive-code filtering, non-Finance scope access, boot validation refusals, and reads inside `MutationTransaction` on a single-connection pool.
