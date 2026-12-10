# Security

## Defaults

Out of the box CactusDB listens on **loopback only**, requires a **user name and password**, and
refuses to start without a user. It will not listen on a non-loopback address with plain text unless
you either enable TLS (`tls.mode = "required"`) or say so explicitly
(`server.allow_plaintext_remote = true`). Authentication can only be turned off on loopback.

## TLS

```toml
[tls]
mode = "required"                 # "disabled", "optional" or "required"
cert_file = "/etc/cactusdb/server.pem"   # PEM chain
key_file = "/etc/cactusdb/server.key"
min_version = "1.3"               # default "1.2"
```

### Post-quantum TLS

With TLS 1.3 the server and the Rust client negotiate a hybrid post-quantum key exchange (X25519
with ML-KEM-768) by default, which protects recorded traffic against a future quantum computer.
Whether a given Bolt driver offers one depends on the driver and its TLS library, so the default
still lets classical clients connect. Three options tighten this (all off by default):

```toml
[tls]
post_quantum = "require"      # only hybrid post-quantum key exchange, and only TLS 1.3
cipher_suites = "aes-256-gcm" # only AES-256-GCM
self_signed = true
self_signed_algorithm = "ml-dsa-87"   # a post-quantum certificate: "ml-dsa-65" or "ml-dsa-87"
```

* `post_quantum = "require"` refuses clients that have no post-quantum key exchange. TLS 1.2 has
  none, so this implies TLS 1.3.
* An ML-DSA certificate makes the server's *authentication* post-quantum as well. With the default
  ECDSA certificate the key exchange is post-quantum but the signature is not. `self_signed_algorithm`
  applies to the generated certificate; you can also supply an ML-DSA certificate and key in
  `cert_file` and `key_file`. The client must support ML-DSA certificates in TLS 1.3: the shell and the
  Rust client do; check your driver. A different algorithm means a new fingerprint to pin.
* Passwords are stored with Argon2id and sent inside TLS, so with `require` the logon travels over a
  post-quantum channel.

What is not covered: serving a classical and an ML-DSA certificate side by side, SHA-384 pins, and
encryption at rest (there is none yet).

`optional` serves TLS and plain Bolt on one port (the first byte of the connection tells them apart);
use it only while migrating clients. Drivers connect with `bolt+s://host:7687` (certificate signed by
a trusted CA) or `bolt+ssc://` (any certificate; not recommended).

### Mutual TLS

```toml
[tls]
client_auth = "required"          # or "optional"
client_ca_file = "/etc/cactusdb/clients-ca.pem"
```

Clients without a certificate signed by that CA cannot connect. The certificate admits the
*connection*; the user still logs on with a name and password, and the role comes from the user.

### Rotating certificates

Replace the files and the server picks them up within `tls.reload_interval_secs` (default 30). You
can also send `SIGHUP` or call `POST /admin/reload`. New connections use the new certificate; open
sessions keep running. If the new files are unreadable or the key does not match, the old
certificate stays in force and the error is logged and counted
(`cactusdb_tls_reloads_total{result="error"}`). Replace the key and certificate together, writing each
to a temporary file and renaming it.

## Users and roles

```sh
cactusdb user add alice --role read-write        # prompts for a password (or --password-stdin)
cactusdb user set-role alice read-only
cactusdb user passwd alice
cactusdb user list
cactusdb user remove alice
```

| Role | May |
|---|---|
| `read-only` | run read statements; writes fail with `Forbidden` |
| `read-write` | read and write data (not the schema) |
| `admin` | read and write, change the schema (`CREATE`/`DROP` of indexes and constraints), and call the administration endpoints |

Passwords are stored as Argon2id hashes in `users.json` (mode 0600). Five failed logons for a name
lock that name for a minute (`auth.max_failed_attempts`, `auth.lockout_secs`). The last administrator
cannot be removed or demoted. A running server notices changes to the file within a few seconds.

Roles are deliberately coarse in this early release. There are no per-label or per-property privileges and
no external identity providers.

## What is not protected

* Data at rest is not encrypted by CactusDB (use disk encryption).
* The operations endpoint (`/metrics`, `/healthz`) is unauthenticated and plain HTTP; it listens on
  loopback by default. If you expose it, put it behind a network policy or a reverse proxy with TLS.
  `/admin/*` requires an `admin` password but sends it over that plain HTTP connection: do not
  expose the endpoint without TLS in front.
* Statement text appears in logs only at `debug` level; passwords and parameters are never logged.

Report vulnerabilities as described in `SECURITY.md`.
