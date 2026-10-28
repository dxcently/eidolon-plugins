# browser

A real browser for eidolon: one headless Chromium, shared by every session on
the machine, driven through six tools, plus `browser_state` — the read a watch's workflow cannot do — and the `page_walk` / `page_watch` workflows.

| tool | does |
|---|---|
| `browser_open` | go to a URL; with `confine`, lock the browser to a list of origins |
| `browser_snapshot` | the page as an accessibility tree, each element with a `[ref=eN]` |
| `browser_click` | click a ref from the latest snapshot |
| `browser_type` | type into a ref, optionally pressing Enter |
| `browser_read` | the page's visible text |
| `browser_back` | back one history entry |

```
eidolon ──tools/*.rn──api_request──▶ eidolon-browser (127.0.0.1:8090) ──CDP──▶ Chromium
                                     token: ~/.config/eidolon/browser.token
```

A ref is only good until the page changes: any click, type, open or back
invalidates them, and a stale ref is refused by name. `confine` routes the
browser through a proxy inside the service that refuses any other origin
before a connection is made, and that covers redirects, popups, iframes and
page scripts.

## Prerequisites

- Linux or WSL.
- eidolon with `api_request` (upstream since `a618ef1`, 2026-09-21) **and the
  plugin runtime** — the tools are installed as a plugin directory, so an older
  eidolon can't compile them and **Verify** shows fewer than 6.
- One of:
  - **Nix** with flakes, or
  - **Rust** 1.85+ (`cargo`) and a **Chromium** or Chrome binary.

## Install

1. The service, either way:

   ```bash
   # Nix: builds it with Chromium included
   nix profile install github:dxcently/eidolon-plugins#browser
   ```

   ```bash
   # Cargo: from a clone of this repo; Chromium comes from PATH or EIDOLON_BROWSER_CHROME
   cargo install --path browser/service
   ```

2. The plugin — this directory *is* the plugin directory:

   ```bash
   mkdir -p ~/.config/eidolon/plugins
   cp -r browser ~/.config/eidolon/plugins/browser
   ```

   (A symlink keeps one copy: `ln -s "$PWD/browser" ~/.config/eidolon/plugins/browser`.
   From a Nix-only install without a clone: `git clone https://github.com/dxcently/eidolon-plugins` first.)

   Then vouch its verbs — that is what stops the gate asking on every call — and
   grant the token file each verb reads, so the credential is a recorded
   permission instead of a side effect of the copy:

   ```bash
   eidolon plugins trust browser
   for v in open snapshot click type read back; do
     eidolon plugins grant browser_$v file:~/.config/eidolon/browser.token
   done
   ```

   With a person at the console the first call of each verb asks instead, once
   per verb, and the answer is written to the same store. Headless there is
   nobody to answer, so grant them here.

   Coming from the flat install (the commit before this one)? Remove the old
   copies first — `rm -f ~/.config/eidolon/tools/browser_*.rn` — or the plugin's
   verbs collide with the operator's own and the plugin's are refused by name.

3. Start the service. It makes the token file on first run.

   The manifest declares the daemon, so the harness drives it — and the
   operator's yes is recorded against the declaration itself:

   ```bash
   eidolon plugins service approve browser   # the yes, bound to the declaration's hash
   eidolon plugins service start browser     # spawns it detached, waits for /health, reports the pid
   eidolon plugins service status browser    # probes the port; never trusts a record
   ```

   A plugin copied in by hand — this README's own step 2 — is listed as
   `unmanaged`, and `eidolon plugins update`/`sync` cannot see it: the record
   they read is `plugins.toml`, which `install` writes and a copy does not.

   `start` refuses until the declaration is approved, and asks again if the
   `service:` block changes — an update cannot inherit the right to run a
   process. The child outlives the CLI and its output appends to
   `<cache>/eidolon/services/browser.log`; `stop` signals the recorded pid
   only after `/proc` agrees it is that process.

   On a machine that should always have it, a systemd user unit is still the
   better tool for that job:

   ```bash
   mkdir -p ~/.config/systemd/user
   cat > ~/.config/systemd/user/eidolon-browser.service <<'EOF'
   [Unit]
   Description=eidolon browser service

   [Service]
   ExecStart=%h/.nix-profile/bin/eidolon-browser
   Restart=on-failure

   [Install]
   WantedBy=default.target
   EOF
   systemctl --user daemon-reload && systemctl --user enable --now eidolon-browser
   ```

   With a Cargo install, `ExecStart=%h/.cargo/bin/eidolon-browser`.

## Verify

```bash
curl -s http://127.0.0.1:8090/health
# {"chromium_installed":true,"status":"ok"}
eidolon plugins | grep -A8 '^browser '     # the verbs and workflows, and whether each is vouched
eidolon tools | grep -c '"name": "browser_'
# 7
```

A tool called while the service is down answers with the command that starts
it — `eidolon plugins service start browser` — rather than a bare connection
refusal; there is no lazy start behind the tools, and the check for that is
`tests/browser/run.sh`.

`chromium_installed: false` means no Chromium was found: set
`EIDOLON_BROWSER_CHROME` to its path.

## Uninstall

```bash
systemctl --user disable --now eidolon-browser 2>/dev/null
rm -f ~/.config/systemd/user/eidolon-browser.service
rm -rf ~/.config/eidolon/plugins/browser ~/.config/eidolon/browser.token
nix profile remove browser 2>/dev/null || cargo uninstall eidolon-browser
```

The vouch and grant rows stay behind in `~/.config/eidolon/policy.permits.rn`:
`eidolon plugins untrust browser` drops the vouches, and
`eidolon plugins revoke browser_open file:~/.config/eidolon/browser.token` drops
one grant (once per verb). They are inert once the directory is gone, but the
store is the record and it should say what is true.

## Settings

All optional, read by the service at start.

| variable | default | |
|---|---|---|
| `EIDOLON_SERVICE_PORT` | `8090` | change `base_url` in every `tools/browser_*.rn` to match |
| `EIDOLON_BROWSER_TOKEN_FILE` | `~/.config/eidolon/browser.token` | change `token_file` in the tools to match |
| `EIDOLON_BROWSER_CHROME` | `chromium`, then `google-chrome` on PATH | the Nix package sets it |
| `EIDOLON_BROWSER_NO_SANDBOX` | unset | `1` turns Chromium's sandbox off; set it only if Chromium can't start its sandbox (some containers). Any other value keeps it on |

## How it works

`service/` is the Rust crate. `src/main.rs` is the HTTP side (`/health`,
`/call`, auth). `src/browser.rs` is the browser and the six methods.
`src/snapshot.rs` prints Chrome's accessibility tree, `src/filter.rs` does
`roles`/`within`/`section`, `src/proxy.rs` handles `confine`, and
`src/sweep.rs` cleans up profile directories left by a crash.

Tests: `cargo test` runs the unit tests. With `EIDOLON_BROWSER_CHROME` set
(it is in `nix develop`), it also runs `tests/real_browser.rs`, which drives
real Chromium against two local test sites and checks, among other things,
that a confined page never reaches the other site.

## Pool: several browsers at once

One browser cannot show two pages, so two agents cannot look at two sites. Every `browser_*`
tool that calls the service takes an optional `instance`, and the service carries a second
mode — `eidolon-browser --pool` — that starts instances when they are asked for and holds the
machine's memory line.

| instance | port | token file | |
|---|---|---|---|
| 1 (default) | 8090 | `browser.token` | the plugin's declared service, unchanged |
| n >= 2 | 8093+n | `browser.token` | own Chromium, profile, cookies, page — 2 is 8095 |
| supervisor | 8094 | `browser-pool.token` | `eidolon-browser --pool` |

There is no fifth instance to run out of: the port is a formula, and a tool call naming
`instance: 12` gets one. Two things make that cheap — every instance answers to the **same**
token file, so a new instance number needs no new token and no new grant, and the tool asks
the supervisor (`POST /ensure`) before it dials, so an instance nobody started yet is started
by the call that wants it.

```bash
./pool.sh start             # the supervisor; no instances until something asks
./pool.sh start --count 4   # ... and instances 2-5 now, warm
./pool.sh status            # per-instance port, pid, calls, idle, RSS, and the headroom left
./pool.sh stop              # release every instance; the supervisor stays up
./pool.sh stop --all        # ... and stop the supervisor
```

The supervisor never touches instance 1: `eidolon plugins service start browser` is the harness
browser's own command, and a tool call against a dead instance says which port it dialled and
which command serves it.

### Optional cap, and the guard that is not optional

Unbounded is the default — `EIDOLON_POOL_MAX=0` — and the ceiling is the machine's, enforced
before every spawn:

| variable | default | |
|---|---|---|
| `EIDOLON_POOL_MAX` | `0` | instances at once; `0` is no cap |
| `EIDOLON_POOL_MEM_PCT` | `70` | the pool's process trees may not exceed this share of MemTotal |
| `EIDOLON_POOL_RESERVE_MB` | `2048` | nothing is spawned that leaves less than this available |
| `EIDOLON_POOL_IDLE_S` | `900` | an instance with no calls for this long is reaped |
| `EIDOLON_POOL_SPAWN_PER_MIN` | `6` | spawning is rate-limited, so a loop cannot make a hundred |
| `EIDOLON_POOL_LEDGER` | `~/.cache/eidolon/browser-pool/usage.jsonl` | spawn/reap rows with the calls and uptime each instance cost |
| `EIDOLON_POOL_PORT` | `8094` | change the `base_url` in `tools/browser_*.rn` to match |

The estimate a spawn is judged by is the largest live instance, not a constant: Chromium's
own footprint is what it is on the page you asked for, and the supervisor reads it from `/proc`
each time. A refusal is the answer, not a retry loop:

```json
{"ok":false,"error":"memory guard: the pool holds 12480 MB, one more instance is ~1500 MB, and EIDOLON_POOL_MEM_PCT is 70% of 15736 MB"}
```

That text is what the tool reports, so a model reading it knows the difference between "the
machine is full" and "start the supervisor". Usage is a record rather than a reputation: the
supervisor writes a ledger row on every spawn, idle reap, release and exit — instance, port,
pid, uptime, calls — and `GET /usage` says the same for what is live right now.

`pool.sh` resolves the binary the way the package installed it — `$EIDOLON_BROWSER_BIN`, then
`eidolon-browser` on `PATH`, then `~/.nix-profile/bin`, then the exe of an instance already
running — so the pool inherits the *packaged* browser. Under Nix that matters: the wrapper sets
`--set-default EIDOLON_BROWSER_CHROME <nixpkgs chromium>`, and launching around the wrapper
would fall back to whatever chromium happens to be on `PATH`. The supervisor then starts
instances from **its own** binary (`current_exe`), so a pool can never mix builds.

On a machine whose service is a systemd unit (as instance 1 usually is), one unit drives the
pool — it reuses `pool.sh`'s resolver, so no store path is pinned and a plugin update does not
leave a unit pointing at a deleted binary:

```bash
cat > ~/.config/systemd/user/eidolon-browser-pool.service <<'EOF'
[Unit]
Description=eidolon browser pool supervisor
After=eidolon-browser.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=%h/.config/eidolon/plugins/browser/pool.sh start
ExecStop=%h/.config/eidolon/plugins/browser/pool.sh stop --all

[Install]
WantedBy=default.target
EOF
systemctl --user daemon-reload && systemctl --user enable --now eidolon-browser-pool
```

The two token files are the ones the tools read, so they are the two the gate needs granted
(`plugin.rn` claims both):

```bash
eidolon plugins grant --plugin browser file:~/.config/eidolon/browser.token
eidolon plugins grant --plugin browser file:~/.config/eidolon/browser-pool.token
```

`browser-2.token` … `browser-5.token` from the first cut of the pool are unused now and can be
deleted; so can the grants that named them.

Ports 8091-8093 belong to other plugin services; do not reuse them. Measured on one machine:
five instances up, three concurrent `open` calls to three different sites in 3.55 s, an
instance on `example.com` sharing no cookie jar with instance 1, and ~1.5 GB of RSS per live
instance — which is why the guard, not the cap, is what bounds this.

Editing a tool script changes its hash, so its vouch lapses and the gate asks again —
`eidolon plugins trust browser` re-vouches. `eidolon plugins update --force` overwrites local
edits; this patch is meant to go upstream instead.
