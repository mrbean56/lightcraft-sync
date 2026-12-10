# Release interfaces

Names that more than one piece of the 0.22.0-sync.1 release has to agree on. Each piece appends its
own section; nothing here is a private note.

## Hub web UI + admin auth

The admin UI is a second listener on the hub process, separate from the sync WebSocket listener. It
is plain HTTP and never speaks the sync protocol.

- **Config key** (library): `lightcraft_sync::Config::admin: Option<AdminConfig>` with `listen`,
  `secure_cookies`, `session_ttl`, `gc_grace`, `initial_password`. `None` disables the UI.
- **Default**: `127.0.0.1:7990` in the `lightcraft-sync serve` command; the library default is an
  ephemeral loopback port so tests and embedders do not fight over 7990.
- **Environment**: `LCS_ADMIN_LISTEN` (an address or `off`), `LCS_ADMIN_SECURE_COOKIES`
  (`1`/`true`/`yes`/`on`), `LCS_ADMIN_PASSWORD` (read only on first run, while `admin.json` does not
  exist).
- **CLI**: `--admin-listen ADDR|off`, `--admin-secure-cookies`. The setup token is printed on stdout
  and in the log at first start.
- **Files**: `admin.json` (0600) in the hub data directory holds the administrator password hash and
  the optional TOTP secret. Sessions, the pending setup token and the TOTP enrollment secret are in
  memory only.
- **Reverse proxy / tunnel**: forward the original `Host` header — the pairing page builds the
  `lcsync://` URI (sync port, certificate fingerprint) from it — and start the hub with
  `--admin-secure-cookies` when the browser reaches it over HTTPS. The UI sets no HSTS of its own;
  it is plain HTTP unless a proxy fronts it, so 7990 must not be published directly.
- **Packaging**: the `serve` command binds 7990 by default; a unit that must not expose it can pass
  `--admin-listen off`, and one that publishes it behind a proxy should use `--admin-secure-cookies`.
- **No new wire messages**: the UI calls `HubState::admin_simple` (`status`, `devices`, `revoke`,
  `rename`, `lease-release`, `pair-qr`) and `HubState::start_pin`, exactly like the admin unix
  socket. Revoking cuts a device off at the protocol level through the existing revoke path.
