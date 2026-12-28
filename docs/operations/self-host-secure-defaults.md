# Self-Host Secure Defaults

## Purpose

Describe the secure defaults that are active out-of-the-box for a self-host deployment of AI Sidekicks: what is on without the person configuring anything, how to verify each default is actually active, what the override path is, and the one-line reason the default is what it is. This doc is the hands-on companion to [Spec-023](../specs/023-self-host-secure-defaults.md); it does not state requirements — it describes the deployment's behavior in declarative form.

If a row in the table below does not match what your deployment is doing, treat that as a deviation worth investigating — the first-run banner (row 9) should agree with this doc on every fresh boot.

## The Ten Defaults

| # | What is on by default | How to verify it is active | How to opt out / override | Reason the default is what it is |
| --- | --- | --- | --- | --- |
| 1 | **Relay traffic over TLS via Caddy.** The person declares `DEPLOY_MODE=public` (default) or `DEPLOY_MODE=lan`. `DEPLOY_MODE=public` uses ACME — DNS-01 preferred when a DNS provider plugin is configured, HTTP-01 otherwise; renewals follow RFC 9773 ARI windows (exempt from Let's Encrypt rate limits). `DEPLOY_MODE=lan` uses Caddy's internal CA (`tls internal`) directly, prints SPKI-SHA256 + SSH-style fingerprints, and persists them at `./data/trust/fingerprint.txt`. Caddy does NOT silently fall back from a failed public-ACME issuance to an internal CA (caddyserver/caddy#4735); a mismatched mode/hostname combination is refused at parse time. | `curl -vk https://<host>/` shows `TLS 1.3` with issuer `Let's Encrypt` (`DEPLOY_MODE=public`) or `Caddy Local Authority` (`DEPLOY_MODE=lan`). `cat ./data/trust/fingerprint.txt` shows both SPKI-SHA256 and SSH-style hashes under `DEPLOY_MODE=lan`. | Mismatch refusal: `DEPLOY_MODE=public` with `.localhost` / `.local` / `.home.arpa` / `.internal` / RFC1918 hostname, OR `DEPLOY_MODE=lan` with a public DNS hostname, exits non-zero at parse time. `--relay-no-tls` permitted only when bind is loopback; non-loopback + no-TLS refused at parse time. | DNS-01 reaches private hosts HTTP-01 cannot; ARI-coordinated renewals don't get rate-limited. The person's declared intent beats runtime auto-detect on a security-critical branch. |
| 2 | **Refuse-to-start without encryption on non-loopback binds.** The relay, in the Compose deployment, and the daemon, on each of the person's machines, each check `<bind> + <TLS mode>` for every network listener at config-parse time; the process exits non-zero with the offending option named. | Set a non-loopback `RELAY_BIND` with neither TLS nor a trusted TLS-terminating proxy in front of it → expect a non-zero exit at config-parse time naming the option. | `--insecure` (or `INSECURE=1`) starts the relay anyway, with its `WARNING:` line on the start banner every boot. The daemon has no insecure mode. | A docs-only "don't do this" warning (Supabase-style) has been shown to fail in the field; the check lives in the code. |
| 3 | **All secrets auto-generated on first run.** Each machine's service makes its identity key at its first start and keeps it, and its channel key, each as its own item in the operating system's credential store ([Desktop App Implementation Notes §Native Keystore](../architecture/desktop-implementation-notes.md#native-keystore)). None of these is a file in this folder. The relay prints public key information and writes the same information in a header comment in each generated key file. | `ls -la ./data` → no `*.key` file; `./data/trust/first-run.complete` is the sentinel. Startup banner (row 9) prints the fingerprints. | No override. Secrets cannot be pre-seeded via env vars or `.env.example`. Sentinel file `./data/trust/first-run.complete` records that generation ran; if it is missing while the relay's secrets are present, the relay refuses to start with a message naming the sentinel and the secrets it found, so regenerating them is the person's explicit act. | Supabase's experimental `generate-keys.sh` has shipped with bugs (issue #42562 — writes a non-existent env var). The spec ships generation, not an optional helper. |
| 4 | **No network address for the daemon's clients.** On each machine the daemon's local IPC is a Unix domain socket or a named pipe with no network address. In the Compose deployment, the relay's `RELAY_BIND=0.0.0.0:8787` is container-internal. The TLS front routes the relay hostname to Caddy and passes a shared port's TLS connection to its computer. | On a machine, the listening TCP sockets (`ss -ltn` on Linux) show no daemon listener off loopback. Check that the internal HTTP listener and Caddy's internal port are unreachable from outside. | No override gives the daemon a network address for its clients. | Localhost-first closes the entire class of "daemon on public Wi-Fi by accident" incidents. |
| 5 | **No database listener.** The Compose deployment runs no database service: the relay opens the account's SQLite file itself, on the server's disk, so there is no database port, role or password. | `docker compose ps` lists the relay and Caddy only; on the Compose host, `netstat -ltn` shows no database port. | No override — there is no database connection to configure. | A database reached over the network is one more listener and one more secret; a file the one relay process opens has neither. |
| 6 | **Backups, off until the person turns them on.** Nothing is backed up until the person turns on `Back up automatically` under `Backups` on Settings › Runtime. The folder is `<home>/.ai-sidekicks/backups` by default, at mode `0700`; on Windows it is the Windows home's `.ai-sidekicks\backups`, beside the store, so the backups outlive any WSL distribution. Once on, the service copies its database whole once a day and after every `Delete old data`, keeps 7 daily and 4 weekly copies, and keeps the machine's settings file, the conversation files, chat workspaces, checkpoint copies and the agent memory folder as one mirror. The service never uploads a backup. | `Backups` on Settings › Runtime shows the last run, and the folder holds the database copies. | `Back up to` with `Choose…` picks another folder, an external drive or a synced folder included; `Back up now` runs one at once; `Restore…` restores, and `sidekicks data restore <backup>` does the same on a machine with no app. [Spec-013 §Backup Policy](../specs/013-persistence-and-recovery.md#backup-policy) owns how a backup runs. | Whether and where copies of the person's sessions are kept is the person's choice, and only a folder on another drive protects against losing the disk. |
| 7a | **Update checks.** The desktop checks for one release covering the app and its bundled service in Settings › General. `sidekicks daemon update --check` reports availability without downloading an installer or replacing files. The service runs no checks of its own and MUST NOT replace its binary while IPC is live. | `--check` exits 0 when current, 100 when an update is available and 1 when the check fails. | General controls scheduled app checks. | A running service holds sockets and file locks. |
| 7b | **Explicit installation.** `sidekicks daemon update` follows the installation owner. On a Mac where the app owns the service, it stages the verified app update and asks the person to restart the app. A package-managed installation names its manager's command. For a standalone service the CLI checks the program against the platform SHA-256 in the release manifest, refuses a mismatch, waits for work to finish and replaces the stopped service before restarting it. | Verify the reported installation owner and release. | A package manager keeps control of its files. Verification is mandatory. | No update replaces a live service. |
| 8 | **TLS 1.3 minimum everywhere TLS is used.** Caddy terminates the relay's TLS connection with `tls { protocols tls1.3 }`. The computer serving a shared port terminates that port's TLS connection. | `openssl s_client -connect <host>:443 -tls1_2` → handshake fails. `-tls1_3` → succeeds. | `--legacy-tls12` or `LEGACY_TLS12=1`, with its `WARNING:` line on the start banner. | TLS 1.2 is not formally deprecated (RFC 8996 deprecates only 1.1 and earlier), but 1.3-only is feasible (>92% cross-browser support) and closes the downgrade-attack surface. |
| 9 | **Loud first-run banner on every relay start.** Single-screen printout enumerating: TLS mode, the internal CA fingerprint when applicable, all bind addresses and each active override on its own `WARNING:` line. The daemon prints no banner. | Restart the relay → expect the banner on stdout. A `BANNER_FORMAT=json` mode emits the same payload as one JSON line (for structured-log environments). | No opt-out. `BANNER_FORMAT=json` is a format switch, not a suppression. | A person who ran `docker compose up` on a borrowed laptop without ever reading docs MUST still be told what security posture they got. |

## Native Relay Settings

The native `sidekicks-control-plane` program uses the `self-host` feature and the same bundled passkey verifier as the service. Its current request gates only admit the development environment with explicit bootstrap authorization. Running `first-run` creates keys and leaves these gates unchanged.

Use the same working directory, persistent volume and operating system account for initialization, serving and recovery. The relay takes an exclusive lock in `./data/trust`. Keep this folder private to that account. On Unix, use mode `0700` for the folder and `0600` for its files.

- `first-run` writes `token-signing-key.paserk`, `token-encryption-key.paserk` and `vapid-private-key.pem`, then `first-run.complete`. Rerunning it leaves an initialized set alone. If a key or the completion file is missing from an existing set, recover the original set together.
- For Apple notifications, keep Apple's PKCS#8 PEM key in `apns-private-key.p8` in that folder. Set `APNS_KEY_ID` and `APPLE_APP_IDENTIFIER` (prefix and bundle ID). Supply `APNS_TEAM_ID` if the signing team differs from the prefix.
- `RELAY_HOSTNAME` is the bare DNS name on which people sign in. `DEPLOY_MODE` selects `public` or `lan`. For LAN, point `CADDY_CERT_PATH` at a public PEM leaf in an existing shared directory. Keep Caddy's private key out of this directory. Publish the complete certificate by rename. The relay allows five minutes for its arrival and checks the host, validity and permitted uses before serving account requests.
- `TRUSTED_TLS_PROXY` is Caddy's exact IP address. Keep `RELAY_BIND` private to the proxy. `CADDY_TLS_TARGET` defaults to the proxy's address on port 8443. Accept PROXY v1 there only from the TLS front. Caddy must replace incoming forwarding headers, provide the original source address and set `X-Forwarded-Proto` to `https`. Have Caddy generate its own request ID or strip the incoming one.
- `SNI_BIND` and `STUN_BIND` default to the relay's bind address on TCP 443 and UDP 3478 respectively. For delegated DNS, supply the relay's public addresses in `RELAY_PUBLIC_IPV4`, `RELAY_PUBLIC_IPV6` or both. The banner lists the actual listeners, including TCP and UDP 53 when serving delegated DNS. A legacy TLS setting here declares the override for the banner. Apply the corresponding protocol policy at Caddy itself.

## Relay Account Backup and Recovery

The relay account database has a separate backup from the desktop's session backups in row 6.

1. Request a backup from the running relay with `SIGUSR1` on Unix or Ctrl+Break in its Windows console. Wait for the log entry `Account backup complete`. The relay uses SQLite's online backup API to update `./data/trust/account-backup.sqlite`. Leave the live `account.sqlite` and its journal files in place.
2. Protect the completed backup and the matching keys and sentinel as private account data. Keep a separate copy before the next backup replaces it.
3. For recovery, stop the relay. Use an empty recovery directory with the saved private files and backup in `./data/trust`. The `restore` command checks the database, requires an absent live destination and refuses leftover journals. It ends saved sign-ins and pending approvals, clears push addresses and leaves Remote Control off.
4. Sign in again. The saved passkeys, device list and signed history reflect the time of the backup. Check for later removals or revocations and repeat them before enabling access.

## Operational Events To Expect

These are facts about the deployment's behavior that will affect the person running the deployment over the V1 lifecycle. They are not requirements — they are heads-up notes.

- **Let's Encrypt is shortening certificate lifetimes.** Its opt-in `tlsserver` profile issues 45-day certificates; its default `classic` profile moves to 64-day certificates on 2027-02-10 and to 45-day certificates on 2028-02-16 ([announcement](https://letsencrypt.org/2025/12/02/from-90-to-45)). The deployed ACME client is ARI-driven (RFC 9773) and handles each of these lifetimes without code changes, so the change is transparent to the person — but expect shorter cert validity periods in dashboards and monitoring after each step.
- **Let's Encrypt short-lived certificates (`shortlived`, 160 hours) are an opt-in.** The Compose relay's Caddy takes `ACME_PROFILE`, empty by default, which leaves Caddy's own profile; `ACME_PROFILE=shortlived` requests the short-lived certificates. Let's Encrypt: "Short-lived certificates are opt-in and we have no plan to make them the default at this time." The relay's key is pinned only when its certificate is not publicly trusted, so a short-lived certificate never trips the pin.

## Verifying A Deployment Against This Doc

If you are auditing or triaging a self-host deployment and want a single pass:

1. Restart the relay. Capture its first-run banner (row 9).
2. Compare the banner against the table above, column by column.
3. For any `WARNING:` line the banner shows, check the reason — overrides are legitimate when explicitly chosen; they are not legitimate when the person did not set them.
4. Confirm `./data/trust/first-run.complete` exists. In LAN mode, confirm `./data/trust/fingerprint.txt` contains both the SPKI-SHA256 pin and the SSH-style hash.
5. Try a deliberate violation: set a non-loopback `RELAY_BIND` with neither TLS nor a trusted TLS-terminating proxy in front of it. Expect the relay to exit non-zero at config-parse time, naming the option (row 2). If it starts, it is not on the shipped code path and MUST be investigated.

## Related Architecture Docs

- [deployment-topology.md](../architecture/deployment-topology.md) — the self-host topology this doc configures.
- [security-architecture.md](../architecture/security-architecture.md) — trust boundaries and secret custody.

## Related Specs

- [Spec-023 — Self-Host Secure Defaults](../specs/023-self-host-secure-defaults.md) — the spec this doc puts into practice.
- [Spec-006 — Local IPC and Daemon Control](../specs/006-local-ipc-and-daemon-control.md) — daemon lifecycle.
- [Spec-021 — Desktop App and Renderer](../specs/021-desktop-app-and-renderer.md) — secret custody internals: the credential store row 3 references.

## Related Plans

- [Plan-005 — Local IPC and Daemon Control](../plans/005-local-ipc-and-daemon-control.md) — owns rows 2, 3, 4, 7a, 7b (daemon side) and 8 (daemon).
- [Plan-025 — Remote Control](../plans/025-remote-control.md) — owns the relay-side half, rows 1, 2, 3, 4, 5, 8 and 9, including the relay's banner (Phase 8).
- [Plan-020 — Desktop App And Renderer](../plans/020-desktop-app-and-renderer.md) — owns the backup rows on Settings › Runtime (row 6) and main's update check (row 7a); Plan-005 builds the backup job and `sidekicks data restore`, and [Spec-013 §Backup Policy](../specs/013-persistence-and-recovery.md#backup-policy) owns backup internals.

## Related Operations Runbooks

- [local-daemon-runbook.md](./local-daemon-runbook.md) — recover-and-restart flows for the service on each machine.
- [local-persistence-repair-and-restore.md](./local-persistence-repair-and-restore.md) — backup restore flows that depend on row 6 output.
