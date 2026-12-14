# Architecture

How gp-tray turns a tray click into a running GlobalProtect tunnel, and why
the privileged part is a systemd unit rather than a process the tray spawns
itself. Written for someone who has not read the code; the closing section
links to the source.

## Vocabulary

| Term | Meaning |
|---|---|
| Portal | The GlobalProtect entry server for a company VPN. One portal fronts one or more gateways. |
| Gateway | The server that actually terminates the VPN tunnel. A portal can offer several (per region, for example). |
| SAML | The single sign-on flow the portal uses. It happens in a web browser and ends with a short-lived authentication result, called the cookie here. |
| `gpclient` / `gpauth` | The open-source GlobalProtect client ([GlobalProtect-openconnect](https://github.com/yuezk/GlobalProtect-openconnect)). `gpauth` performs the browser SAML step; `gpclient` establishes the tunnel and needs root. |
| tun device | The virtual network interface the tunnel traffic flows through. gp-tray's tunnel always names it `gp0`. |
| polkit | The system service that decides whether an unprivileged user may perform a privileged action, based on installed rules. |
| systemd credential | A file systemd reads at service start and exposes to that service privately, so the service does not fetch secrets itself. |

## Components and privilege boundary

Everything above the line runs as the logged-in user. Only the tunnel runs as
root, and it is started through systemd, never by the tray directly.

```mermaid
flowchart TD
    subgraph user ["User session (unprivileged)"]
        tray["Tray applet<br/>(gp-tray.service, systemd user unit)"]
        auth["gpauth<br/>SAML in the user's browser"]
        browser["Web browser"]
    end
    subgraph root ["System (root)"]
        pid1["systemd (pid 1)"]
        unit["gp-tray-tunnel@portal.service<br/>runs gpclient, owns the gp0 interface"]
        polkitd["polkit<br/>shipped rule authorizes exactly this unit"]
    end
    tray -->|"spawns"| auth
    auth -->|"opens"| browser
    tray -->|"start / stop request"| pid1
    pid1 -.->|"may this user do that?"| polkitd
    pid1 -->|"supervises"| unit
    style user fill:#DEEBFF,stroke:#4C9AFF,color:#172B4D
    style root fill:#FFF0B3,stroke:#FFC400,color:#172B4D
```

The tray never holds privileges. It asks systemd to start or stop one
specific, statically installed service template, and a polkit rule shipped
with gp-tray answers yes for active local users. This is the same trust model
NetworkManager uses for letting desktop users bring connections up and down.

## Connecting, step by step

```mermaid
sequenceDiagram
    actor U as User
    participant T as Tray (user)
    participant A as gpauth (user)
    participant S as systemd (root)
    participant G as gpclient (root, in the unit)
    U->>T: Connect, portal + gateway choice
    T->>A: authenticate against the portal
    A->>A: SAML in the browser
    A-->>T: single-use cookie
    T->>T: write cookie and gateway<br/>to the handoff directory
    T->>S: start the tunnel unit for this portal
    S->>S: polkit rule: allowed, no prompt
    S->>G: start, with cookie and gateway<br/>as private credentials
    S->>S: delete the handoff files
    G->>G: bring up tun device gp0
    T-->>U: icon turns green, notification
```

Details that matter:

1. The cookie is written to a handoff directory under `/run`, as a file only
   its owner can read, and it is deleted by the unit the moment the service
   has started. It exists on disk for well under a second in normal
   operation, and `/run` is memory-backed, so it never touches persistent
   storage. Because the D-Bus start call returns as soon as the job is
   *queued*, the tray waits for the job to finish before removing its own
   copy — otherwise the credential could vanish before systemd read it.
2. The gateway choice travels the same way in a second file. An empty value
   means `--auto-gateway`: gpclient tries the portal's gateways in priority
   order and keeps the first that accepts the session.
3. The service command line is fixed in the installed unit file. The only
   inputs that cross the privilege boundary are the portal name (as the unit
   instance) and the two handoff files, and the root-side helper validates
   both before passing them to `gpclient`: the portal must look like a
   hostname, the gateway must not look like a command-line option. A crafted
   name cannot smuggle extra options to the privileged client.

## Disconnecting and switching

Disconnect is a stop request for any gp-tray tunnel unit. systemd delivers
the interrupt signal, which `gpclient` treats as "log out and restore
routes and DNS", with a 15 second deadline before a hard kill.

Switching portal, or switching gateway on the same portal, is a disconnect
followed by a fresh connect. A new SAML round-trip is unavoidable because
the cookie is single-use and scoped to one portal.

## Fetching the gateway list

gpclient never reports which gateways a portal offers, so *Fetch gateways…*
asks the portal itself, entirely as the user: `gpauth` signs in, then
`openconnect --protocol=gp --authenticate` reads the portal configuration
with that cookie (`--usergroup=portal:prelogin-cookie`, secret on stdin) and
logs every gateway as `Label (address) [priority N]`. No tunnel is created
and the running one is untouched. openconnect's stdout, which carries a
gateway session cookie, is discarded; its progress output goes to the
connect log.

The tray stores the list in `~/.cache/gp-tray/gateways` and connects to a
picked gateway by **address**, which always passes the root helper's
validation where some labels (`Australia West (Perth)**`) would not.

Suspend is treated as a disconnect too (`Conflicts=sleep.target` +
`Before=sleep.target` on the tunnel unit): a GlobalProtect session does not
survive sleep, and leaving the unit running would keep `gp0`, the default
route and the VPN DNS pointing into a dead tunnel — no internet after
resume. Stopping before sleep lets `gpclient` restore routing and DNS, so
the machine wakes up with working networking and the tray simply shows
Disconnected.

## How the tray knows the state

Three sources push information into one state machine; nothing is polled:

| Source | What it reports | How |
|---|---|---|
| systemd | `ActiveState` of every `gp-tray-tunnel@*.service` | `Subscribe()` plus the `UnitNew`, `UnitRemoved` and `PropertiesChanged` signals on `org.freedesktop.systemd1` |
| the kernel | whether `gp0` exists and is up | netlink link events (`RTNLGRP_LINK`) |
| `gpauth` | the browser SAML step is in progress | the child process exiting |

Which yields:

| Tunnel unit | `gp0` interface | Shown state |
|---|---|---|
| — (SAML running) | any | Connecting |
| active | up | Connected |
| active | absent | Connecting |
| inactive | up | Connected (tunnel started outside the tray) |
| inactive | absent | Disconnected |

The icon, the title, the menu labels, the menu sensitivity and the
notifications are all derived from that one state, so they cannot disagree.

The two facts that are not pushed — the full unit list and the link list —
are read once at startup and again only when the D-Bus connection is
re-established or a signal cannot be attributed: a resync, not a poll. Since
the tunnel is a systemd service and not a child of the tray, the tray can
crash or restart without dropping the VPN; on startup the same resync
recovers the truth.

Checking the interface by its fixed name is deliberate: matching "any tun
device" would misreport other VPNs, such as Tailscale, as GlobalProtect
state.

One consequence of listening instead of polling is that systemd's own
sub-second flapping (a unit reports `inactive` for a moment while its start
job is queued) is visible. Failures are therefore reported only once the
disconnect has settled for a second, and only once per attempt.

## Why not pkexec

Earlier versions ran the client through `pkexec`, which meant a password
prompt on every connect and disconnect, and a root process tied to the
desktop session. The current design keeps authentication in the user's
browser, confines root to a supervised service with a fixed command line,
and reduces the authorization question to "may this user start or stop this
one unit", answered once by an auditable rule instead of a prompt each time.

## What gets installed where

| Piece | Path (package install) |
|---|---|
| Tray applet | `/usr/bin/gp-tray` |
| Tray user unit | `/usr/lib/systemd/user/gp-tray.service` |
| Tunnel system unit | `/usr/lib/systemd/system/gp-tray-tunnel@.service` |
| Root-side helper | `/usr/lib/gp-tray/gp-tray-tunnel` |
| polkit rule | `/usr/share/polkit-1/rules.d/50-gp-tray.rules` |
| Handoff directory setup | `/usr/lib/tmpfiles.d/gp-tray.conf` |
| State icons | `/usr/share/icons/hicolor/scalable/status/` |

Per-user state lives in `~/.config/gp-tray/` (portals) and
`~/.cache/gp-tray/` (log, active portal, recent gateway choices, fetched
gateway lists).
Tunnel logs go to the system journal: `journalctl -u 'gp-tray-tunnel@*'`.

## Where the code lives

The tray is a Rust crate; each module owns one concern:

| Module | Responsibility |
|---|---|
| [`src/engine.rs`](../src/engine.rs) | Event sources (systemd D-Bus signals, netlink link events, `gpauth` exit) merged into one `VpnState` stream |
| [`src/tray.rs`](../src/tray.rs) | StatusNotifierItem icon, title and menu, rendered from that state |
| [`src/actions.rs`](../src/actions.rs) | Connect (SAML, cookie handoff, `StartUnit`), disconnect, switch |
| [`src/auth.rs`](../src/auth.rs) | Runs `gpauth` for a connect or a gateway fetch |
| [`src/gateways.rs`](../src/gateways.rs) | *Fetch gateways…*: the openconnect listing, its parsing and the stored lists |
| [`src/notify.rs`](../src/notify.rs) | Desktop notifications, suppression rules, the connect log and its error extraction |
| [`src/systemd.rs`](../src/systemd.rs) | systemd manager client: units, jobs, failure properties, unit-name escaping |
| [`src/config.rs`](../src/config.rs), [`src/state_files.rs`](../src/state_files.rs), [`src/paths.rs`](../src/paths.rs) | `portals.conf`, recent gateways, XDG locations |

Everything else:

- Tunnel unit template: [`systemd/gp-tray-tunnel@.service.in`](../systemd/gp-tray-tunnel@.service.in)
- Root-side helper: [`libexec/gp-tray-tunnel`](../libexec/gp-tray-tunnel)
- polkit rule: [`polkit/50-gp-tray.rules`](../polkit/50-gp-tray.rules)
- Handoff directory: [`tmpfiles.d/gp-tray.conf`](../tmpfiles.d/gp-tray.conf)
- Packaging and release automation: [`packaging/arch/`](../packaging/arch/), [`RELEASING.md`](../RELEASING.md)
