# Artifact Storage Policy

This document defines the M1 storage contract for issue #8. It applies before
an artifact can be attached to a release. Publication authorization, public
download endpoints, and CKB deployment verification are separate concerns.

## Exact-byte identity

An artifact's identity is the raw SHA-256 digest of its exact submitted bytes.

```text
digest algorithm: SHA-256
database identity: 32 raw digest bytes
API rendering: 0x followed by lowercase hexadecimal
```

The registry never rewrites uploaded bytes before hashing or storing them.
For canonical JSON artifacts, canonicalization is an in-memory validation step:
the submitted bytes must already be canonical or the upload is rejected.

The server derives the storage path from the digest. A client-provided filename,
namespace, package, release, or media type never affects an object path.

```text
sha256/ab/cd/abcdef...full-lowercase-hex-digest
```

An artifact path is immutable. An existing digest path is never overwritten.

## Artifact kinds and media types

| Kind | Required media type | Canonicalization | Purpose |
| --- | --- | --- | --- |
| `idl` | `application/vnd.ckb-idl+json` | RFC 8785 | Exact CKB IDL document. |
| `binding_manifest` | `application/vnd.ckb-idl-binding-manifest+json` | RFC 8785 | Exact binding manifest. |
| `executable` | `application/octet-stream` | none | Bound or clean executable bytes. |
| `source_archive` | `application/zstd` | none | Source archive; never extracted or executed by M1. |
| `documentation` | `text/markdown` | none | Human-readable release documentation. |
| `other` | `application/octet-stream` | none | Explicitly permitted opaque artifact. |

The storage service validates the declared kind and media type together. It does
not infer file type from a filename or execute, unpack, render, or inspect an
archive or executable.

## Initial operational limits

These are registry operational limits, not changes to the IDL wire protocol.
They are fixed M1 limits; the server does not load them from configuration.

| Input | Maximum bytes |
| --- | ---: |
| Canonical IDL | 20,480 |
| Binding manifest | 65,536 |
| Documentation | 262,144 |
| `other` artifact | 1,048,576 |
| Source archive | 10,485,760 |
| Executable | 16,777,216 |
| Whole upload request | 20,971,520 |

The canonical-IDL maximum matches the provisional CKB IDL resource limit.
Per-kind limits are checked before proportional parsing or persistence. The
whole-request limit applies to bytes already in memory; a future upload endpoint
must reject oversized request bodies before buffering them.

## Storage and database consistency

The artifact service follows this sequence:

```text
validate exact bytes and limit
        ↓
compute SHA-256 and compare an optional declared digest
        ↓
derive server-owned storage key
        ↓
create object if absent; never overwrite
        ↓
insert or fetch the immutable artifact database record
        ↓
compare existing metadata for an idempotent duplicate
```

An exact duplicate with the same digest, kind, media type, canonicalization, and
byte length succeeds idempotently. A duplicate digest with conflicting immutable
metadata fails.

The database must never reference an object that was not stored successfully.
If object storage succeeds but the database transaction fails, an unreferenced
object may remain; later reconciliation can identify it. The service must not
delete it opportunistically because another concurrent request may have adopted
the same content-addressed object.

## Relationship to releases and verification

An artifact exists independently of a release. Issue #10 attaches it through
`release_artifacts`; issue #8 does not publish a package or release.

For an `idl` artifact, its artifact digest is the `idl_sha256` exposed by a
release API. A binding manifest is a separate content-addressed artifact with
its own digest. Storing both does not establish a CKB binding.

Only M2 verification can create an `idl_binding` claim after comparing the
exact IDL bytes with deployed code-cell data and Binding Trailer 1. A legacy
publisher attestation remains distinct from that claim.

## Failure behavior

The storage service must reject:

- an unknown artifact kind or media-type pairing;
- an over-limit input;
- a supplied digest that does not match exact input bytes;
- noncanonical or unsupported IDL/manifest bytes;
- a user-controlled object path or filename path traversal attempt;
- an attempted overwrite; and
- a storage/database metadata conflict for an existing digest.

Interrupted or failed writes must not leave a final digest path or a database
artifact record. A database row whose digest object is missing is reported as
storage corruption or not-found; it is never silently replaced.
