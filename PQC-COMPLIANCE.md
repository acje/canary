# Mandatory-minimum post-quantum cryptography (PQC) compliance assessment for canary

## Scope

This document is the mandatory-minimum post-quantum cryptography (PQC)
compliance assessment and cryptographic inventory (CBOM) for `canary` (`crate
canary`, version 0.50.0). It establishes, from the live repository state, that
canary uses no quantum-vulnerable cryptography and therefore carries no
PQC algorithm-migration obligation. It is a durable, auditable artefact, not a
code change.

## Governing standard & basis

The governing standard is **NIST IR 8547, *Transition to Post-Quantum
Cryptography Standards*** (Final, 2026-10-27), together with the Federal
Information Processing Standards it directs:

- **FIPS 203** (ML-KEM, Final 2024-08-13) — key establishment.
- **FIPS 204** (ML-DSA, Final 2024-08-13) — digital signatures.
- **FIPS 205** (SLH-DSA, Final 2024-08-13) — hash-based signatures.

These are the primary sources. Primary URLs:

- NIST IR 8547: <https://csrc.nist.gov/pubs/ir/8547/final>
- FIPS 203 (ML-KEM): <https://csrc.nist.gov/pubs/fips/203/final>
- FIPS 204 (ML-DSA): <https://csrc.nist.gov/pubs/fips/204/final>
- FIPS 205 (SLH-DSA): <https://csrc.nist.gov/pubs/fips/205/final>

The governing federal policy basis cross-referenced by IR 8547 is:

- **OMB M-23-02** — *Migrating to Post-Quantum Cryptography*.
- **NSM-10** — *Promoting United States Leadership in Quantum Computing While
  Mitigating Risks to Vulnerable Cryptographic Systems* (2022-05-04).
- **EO 14412** — establishes 2030 key-establishment and 2031 digital-signatures
  transition targets for federal high-value/high-impact systems.
- **ONCD-2024** — national cybersecurity strategic posture guidance.
- **CISA's inventory-first Post-Quantum Cryptography Initiative** — inventory
  of cryptographic assets before migration planning.

### Two-tier reading

IR 8547 and the federal directives set a **mandatory minimum** of: (1) a
cryptographic inventory (CBOM), (2) a risk assessment, and (3) a transition
roadmap. **Algorithm-migration obligations attach only to systems that actually
use quantum-vulnerable cryptography.** Architectural guidance (ML-KEM / ML-DSA
/ SLH-DSA adoption, and the 2030 / 2031 federal target dates) applies to those
systems and to the deployment of new cryptographic capabilities. No authority
requires a zero-cryptography service to introduce PQC.

## Cryptographic inventory (CBOM)

The canary normal dependency graph is exactly the following six packages
(verified by `cargo tree -e normal --prefix none --format '{p}'`):

| Package | Kind | Cryptographic? | Notes |
|---|---|---|---|
| canary | direct (this crate) | **no** | HTTP/1.1 liveness service; no crypto primitives, key exchange, signatures, secrets, or certificates in source. |
| errno | transitive | **no** | POSIX error-number surface; not a cryptographic library. |
| libc | direct | **no** | C standard-library FFI bindings; not a cryptographic library. |
| mio | direct | **no** | Non-blocking I/O event loop; not a cryptographic / primitives library. |
| signal-hook | direct | **no** | Signal handling; not a cryptographic library. |
| signal-hook-registry | transitive | **no** | Signal registry backing `signal-hook`; not a cryptographic library. |

None of the six packages is a cryptographic, primitives, key-exchange, or
certificate library.

### Source-level crypto surface

The direct source tree (`src/`, `tests/`) and `Cargo.toml` contain **no**
cryptographic constructs. A case-insensitive search for the crypto token set
(`TLS`, `SSL`, `crypto`, `openssl`, `rustls`, `signature`, `sha2*`, `aes`,
`rsa`, `ecdsa`, `ed25519`, `x25519`, `key-exchange`, `secrets`, `encrypt`,
`fips`, `pqc`, `quantum`, `ml-kem`, `ml-dsa`, `slh-dsa`, `certificate`, `pkcs`,
`digest`, `hmac`, `chacha`, `argon`) returns only substring false positives —
`ssl` inside the clippy lint name `cast_lossless` and `rsa` inside the word
`traversal` (HTTP request-target classification). There is no TLS/SSL
implementation, no cipher, no hash used for security, no key material, and no
certificate handling.

On 2026-12-08, `cargo tree -e normal --prefix none --format '{p}'` produced
exactly the six-package set above. The `libc` line appearing multiple times is
a single shared dependency referenced repeatedly in the output — it is both a
direct dependency (`Cargo.toml`) and a transitive dependency of the other
packages — so the distinct set is the six packages listed.

## Gap analysis / PQC-readiness

Potential post-quantum concern | Present in canary? | Why none applies
--- | --- | ---
Use of quantum-vulnerable key exchange (RSA, DH/ECDH) | **No** | No key exchange; no TLS/SSL handshake.
Use of quantum-vulnerable signatures (RSA, ECDSA, EdDSA) | **No** | No signing; no certificates.
Use of symmetrical/hash primitives for security | **No** | No cipher, MAC, or hash-for-security code.
Secrets / key material / credential handling | **No** | No tokens, keys, certs, or secret stores.
Certificates / PKI trust anchors | **No** | No certificate/CA handling.

The network boundary is acknowledged explicitly: canary serves a single
**plaintext, unauthenticated** `HTTP/1.1` liveness endpoint (`GET /` →
`Canary <version> is alive!`) and provides **no confidentiality, integrity, or
authentication cryptography** to protect. There is therefore no quantum-vulnerable
cryptographic asset to inventory beyond zero.

## Boundary responsibility

Transport/security cryptographic requirements — for example, if a deployment
needs confidentiality or authenticity for the health-check endpoint — belong to
the **deployment layer** (a TLS terminator or reverse proxy terminating the
connection, or an authorizing gateway), **not** to canary source. canary is
crypto-free by design; network-boundary transport/security crypto is the
deployment's responsibility.

## Position statement / verdict

canary is **not subject to PQC algorithm-migration obligations**, because it
does not use quantum-vulnerable cryptography. **No source-code change is
required** for mandatory-minimum PQC compliance. The compliant posture is this
documented cryptographic inventory + risk assessment. Any responsibility to
migrate algorithms in the future rests with any layer that introduces
cryptography, not with canary source.

## Trigger for re-evaluation

Re-run this inventory and assessment if either of the following occurs:

- Any **new dependency that introduces TLS, cryptography, or authentication**
  is added to canary (`Cargo.toml`).
- The `normal` dependency graph changes in any way.

Such an introduction would be flagged by canary's existing controls: the strict
six-package CI dependency-graph gate (`.github/workflows/ci.yml`, *Dependency
graph*) fails on any added or dropped package, and `cargo deny check`
(`deny.toml`, CI *Deny* step) runs advisory (yanked / unsound / unmaintained),
ban, source, and license checks over the dependency tree.

## Traceability

- Evidence bead: `bd-8nn` / `canary-8nn` — NIST IR 8547 / FIPS 203/204/205
  grounding and the canary zero-crypto / six-package verification.
- Mission: `canary-pqc-compliance-doc` (epic `canary-9zc`).
