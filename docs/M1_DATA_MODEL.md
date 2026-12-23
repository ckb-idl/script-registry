# M1 Publication-Core Data Model

For the current lifecycle (required executable, optional deployments, and
post-publication deployment registration), see the
[M2 publication lifecycle plan](M2_PUBLICATION_LIFECYCLE.md). This document
describes the current forward-migrated schema.

This document defines the PostgreSQL model for issue #7. M1 records
authenticated publisher declarations and immutable release bytes. It does not
infer chain truth, interface binding, source verification, or security quality.

## Identity and relationships

```text
publisher --< publisher_identity
publisher --< namespace_membership >-- namespace --< package --< release
publisher ----------------------------------------------^ publishes
release --< release_artifact >-- artifact
release --< deployment_reference >-- network
release --< verification_claim
```

- A publisher is registry identity; `publisher_identity` currently links the
  publisher to GitHub OAuth and leaves room for future identity providers.
- A namespace has exactly one owner and may have additional publishers.
- A package belongs to one namespace. Its public coordinate is
  `namespace/package`.
- A release belongs to one package, has one normalized version, and is
  immutable once committed.
- Artifacts are global exact-byte objects addressed by their SHA-256 digest.
  `release_artifacts` attaches those bytes to releases without duplication.
- A deployment reference is the publisher's declared CKB outpoint and selector,
  scoped to a known network. It is not chain evidence.
- A verification claim is an append-only statement about a release declaration.
  Its issuer and evidence determine the claim's meaning; a release is never
  marked generically "verified".

## Canonical identifiers and ownership

Namespace and package identifiers use the same canonical form:

```text
^[a-z][a-z0-9_]{0,63}$
```

Only lowercase ASCII letters, digits, and underscores are allowed. The service
also rejects reserved words and validates names before inserting them. Database
uniqueness prevents two packages with the same normalized name in one
namespace, while namespace names are globally unique.

`namespace_memberships` has one current row per publisher/namespace pair. A
deferred database constraint requires exactly one `owner` at transaction commit.
The publication service must create a namespace and its owner membership in the
same transaction.

## Release and artifact lifecycle

| Entity | Identity | Mutable fields | Lifecycle rule |
| --- | --- | --- | --- |
| Publisher | UUID | display name, status | May be disabled, not deleted. |
| Namespace | UUID and normalized name | title, description | Canonical name is immutable; must retain one owner. |
| Package | UUID and namespace/name | title, description, archive time | Public coordinate is immutable; may be archived, not deleted. |
| Release | UUID and package/version | None | Immutable after publication. |
| Artifact | SHA-256 of exact bytes | None | Content-addressed and immutable. |
| Release artifact | UUID | None | Immutable attachment to a release. |
| Deployment reference | UUID and release/outpoint | None | Immutable publisher declaration. |
| Verification claim | UUID | None | Append-only evidence record. |
| Audit event | UUID | None | Append-only operational history. |

The API publishes a release, its optional deployment reference(s), and its
artifact attachments in one transaction. A deferred constraint requires exactly
one executable attachment and permits a release with no deployment reference.
Deployment references can also be registered after publication through
`POST /namespaces/{namespace}/packages/{package}/releases/{version}/deployments`;
exact replays are idempotent.

## IDL, manifest, and no-IDL releases

`artifacts.sha256` is the SHA-256 digest of the exact stored bytes.

- A canonical IDL attached with `release_artifacts.role = idl` therefore has an
  `idl_sha256` equal to its artifact key.
- A binding manifest is a different artifact attached with role
  `binding_manifest`; it has its own content digest.
- Each release may have at most one `idl` attachment and at most one
  `binding_manifest` attachment.
- A release may have neither. Packages and releases without IDL are valid M1
  records and must be returned by public read APIs.

The release API may project the linked IDL artifact digest as `idl_sha256` for
convenience, but `releases` never duplicates it as mutable data.

## Evidence boundary

`deployment_references` store publication declarations. `verification_claims`
store evidence separately:

| Claim type | Required relationship | Permitted issuer | Meaning |
| --- | --- | --- | --- |
| `deployment_inclusion` | deployment reference | registry | Observed transaction/output inclusion. |
| `deployment_identity` | deployment reference | registry | Observed code identity for that outpoint. |
| `deployment_liveness` | deployment reference | registry | Observed live or spent state at a time. |
| `idl_binding` | deployment reference and IDL artifact | registry | Trailer/manifest evidence links exact IDL bytes to code data. |
| `legacy_interface_attestation` | IDL artifact | publisher | Publisher attests an interface for legacy code; it is not a binding. |

The claim table is ready in M1, but M2 workers produce the registry claims.
M1 publication must not create `idl_binding` or deployment-verification claims
merely because a publisher uploaded matching-looking artifacts.

## Audit vocabulary

The schema uses PostgreSQL enums for closed security-relevant vocabularies:

- publisher status;
- namespace role;
- artifact role;
- CKB hash type;
- verification claim type, status, and issuer; and
- audit action, subject type, and outcome.

`audit_events.subject_ref` is text rather than UUID because resources use
different native identities: release UUIDs, artifact SHA-256 digests, and CKB
outpoints all need to be represented without lossy conversion.

## Migration, rollback, and recovery

`0002_m1_publication_core.sql` is forward-only. Production rollback is a new
forward migration; it must not rewrite published releases, artifacts,
deployment references, verification claims, or audit events.

Before deployment, run the migration against a fresh temporary PostgreSQL
database and verify:

1. duplicate namespace/package/version inserts fail;
2. foreign-key and hash-length violations fail;
3. a transaction without one namespace owner fails at commit;
4. a transaction publishing a release without an executable fails at commit;
5. a release with one executable and no deployment reference commits;
6. releases, artifacts, attachments, deployment references, claims, and audit
   events reject updates and deletes; and
7. a release without an IDL artifact succeeds.
