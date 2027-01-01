# Machine telemetry

**Use it for:** receiving what machines and sensors report over MQTT Sparkplug B: the machines, whether they are online, their latest values and their history.

**Not for:** commanding a machine, speaking OPC UA or a fieldbus (a gateway does that), or a module's own MQTT client.

Bilibi listens to the MQTT brokers an organisation adds, as a Sparkplug Host Application. The pages are under Administration, System, Machines.

## Standards

**The listener follows Sparkplug B over MQTT 3.1.1; OPC UA equipment joins through a gateway.**

| Standard | What this module does with it |
| --- | --- |
| [Eclipse Sparkplug 3.0](https://sparkplug.eclipse.org/specification/) (ISO/IEC 20237:2023) | Topics `spBv1.0/…`, protobuf payloads, birth and death certificates, aliases, sequence numbers, host `STATE` |
| MQTT 3.1.1 (OASIS, ISO/IEC 20922) | The connection, over TCP or TLS |
| OPC UA (IEC 62541) | Not spoken here. An OPC UA to Sparkplug B gateway publishes to the same broker |

Sparkplug fixes the topics, the payload and how a host learns that a machine stopped, so equipment and gateways from different suppliers need no mapping.

## Connect machines

1. Run an MQTT broker the machines and Bilibi can both reach.
2. Point the machines, or their gateway, at it with Sparkplug B switched on.
3. Add the broker under Machines. Machines appear as they send their birth certificates, which Bilibi asks for.

| Setting | Meaning |
| --- | --- |
| Host, Port, TLS | TLS is checked against the public authorities and this server's own trust store, so a plant's private authority works once installed there. With TLS off, the password and readings travel unencrypted |
| User name, Password | The password is encrypted and never shown again; a new host, port or TLS setting asks for it again, and clearing the box removes it. The broker account needs to subscribe `spBv1.0/#` and publish `spBv1.0/STATE/{host ID}` and `spBv1.0/+/NCMD/+` |
| Keep history (days) | Older readings are deleted. Default 30. The latest value of each metric is kept |
| Host ID | Sparkplug's name for this host. Set it only when edge nodes wait for a named primary host |

A broker on a private network is refused until the operator allows it: System Settings, Connectors (`base/integration`, the same rule as every connector).

## What is stored

| Table | Holds |
| --- | --- |
| `base_telemetry_brokers` | The brokers and where each listener stands |
| `base_telemetry_machines` | Sparkplug edge nodes and devices, online or offline |
| `base_telemetry_metrics` | Each metric's latest value, type and unit |
| `base_telemetry_readings` | The history |

- Numbers, booleans, strings and times are stored. A template instance is stored as its members (`Motor/RPM`). Data sets, byte arrays and files are skipped.
- `engUnit`, `engUnits` or `unit` in a birth certificate is shown as the unit.
- Readings are measurements, not business records, so they write no audit rows. Adding, changing and deleting a broker is audited.

## How the listener behaves

- One resident reader per broker (`base/residents`), run by the Web server, running as the `telemetry-listener` system principal. A tenant that denies it `base.telemetry.listen` stops its listening.
- Subscribes `spBv1.0/#`, then publishes itself online, retained. Its Will says offline.
- The only command it sends is `Node Control/Rebirth`: on connecting, for data it cannot read, and for a message still missing after `telemetry.reorder_timeout_ms` (default 2000).
- While it is not connected, machines show "No connection": their last state is not current.
- One message holds at most 8 MiB and 50,000 metrics. A larger one is ignored.
- Messages received while Bilibi is stopped are not replayed. Edge nodes that buffer while the primary host is offline send them marked historical, and they join the history.

## Limits

**The server's operator sets how much one tenant may keep, under System Settings, Machines.**

| Setting | Default | At the limit |
| --- | --- | --- |
| `telemetry.brokers_max`: brokers per tenant (at most 100) | 10 | Another broker is refused |
| `telemetry.broker_machines_max`: edge nodes and devices per broker | 10,000 | New machines are left out |
| `telemetry.broker_values_max`: metrics per broker | 100,000 | New metrics are left out |
| `telemetry.history_readings_max`: history rows per tenant | 100,000,000 | The oldest readings are deleted |

- A broker at a limit shows **Limit reached**. Machines and values already kept go on updating. The listener remembers up to twice the machine and value limits, so new names that arrive first do not crowd them out.
- A changed limit reconnects the listeners within a heartbeat (10 seconds).
- History is shared out as brokers need it. When it is full, the broker holding the most gives way, oldest readings first, down to no less than an equal share.

## Use it from code

**Read through the `Telemetry` facade (`bilibi_telemetry::SERVICE`).**

| Call | Answers |
| --- | --- |
| `machines`, `machine` | Edge nodes and devices with their status |
| `metrics`, `metric` | Latest values |
| `readings`, `last_day` | History |
| `brokers`, `broker`, `create`, `update`, `remove` | Broker settings |

AI agents use `base.telemetry.broker.*` (except `base.telemetry.broker.delete`, which deletes machines and history permanently and requires a person to type `"permanently delete <name>"` on the Brokers tab), `base.telemetry.machine.list`, `base.telemetry.machine.get` and `base.telemetry.reading.list`.

| Capability | Allows |
| --- | --- |
| `base.telemetry.view` | See machines, values and brokers |
| `base.telemetry.manage` | Add, change and delete brokers |

## Proof

`examples/telemetry-walkthrough.rs` plays the broker and the edge nodes on a loopback port and checks the listener against a disposable database (`scripts/run-walkthroughs.sh telemetry`).
