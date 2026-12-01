# Build pipeline

`build.rs` turns the lexicon JSON and the sidecar files into
generated Rust types and registry constants. Before producing
anything, it checks that they all agree. Every failure stops the
build with a diagnostic that names the NSIDs involved.

## Steps

```
lexicons/**/*.json ─┐
kryphocron-manifest.json ─┼─► parse ─► stage records ─► proto-blue-codegen ─► generated Rust
.kryphocron-manifest.lock ─┤                                                     │
version.json ─┘                                                                   ▼
                    three-way NSID check ─► manifest kinds ─► lockfile ─► audience rule
                                                                                  │
                                                                                  ▼
                              codegen hash ─► registry.rs, codegen-entry.rs, lexicon_jsons.rs
```

1. **Read the inputs.** The build reads every `*.json` under
   `lexicons/`, the manifest, the lockfile and `version.json`. Each
   input is registered with `cargo:rerun-if-changed`.
2. **Parse the lexicons** as `LexiconDoc`s with `proto-blue-lexicon`.
   Two files with the same NSID fail the build.
3. **Stage the codegen input.** Every lexicon whose `main` def is not
   a procedure is copied into `OUT_DIR/codegen-input/`, keeping its
   relative path. Procedures are left out (see below).
4. **Produce the codegen output.** `OUT_DIR/codegen-output/` is
   cleared, then filled from the shipped output if it matches the
   staged input, or else by running
   `proto-blue-codegen --lexicons <staged> --output <out>` (see
   [Shipped output](#shipped-output)). Clearing first means a lexicon
   removed since the last build cannot leave stale generated files
   behind.
5. **Run the three-way consistency check** (below).
6. **Check manifest kinds** (see
   [manifest-and-lockfile.md](manifest-and-lockfile.md)).
7. **Validate the lockfile:** tier immutability, monotonic
   deprecation and successor fields, and freshness.
8. **Check the private-tier audience rule.**
9. **Hash the codegen output.** The hash is SHA-256 over each
   generated file's relative path and contents, in path order.
10. **Emit the artifacts** (below).

## Codegen

The lexicon-to-Rust step is `proto-blue-codegen`, which the substrate
already uses for its other ATProto lexicons. One generator keeps the
generated types consistent across all of them. It emits validated
newtypes for formatted strings (`did`, `at-uri`, `datetime` and so
on) and tagged enums for unions, so wire data is type-checked before
it reaches any authorization decision.

`proto-blue-codegen` 0.3.x ships only as a binary. When the build
has to run it, the build script finds it on `PATH` and runs it as a
subprocess. A missing binary fails the build with the install
command:

```bash
cargo install proto-blue-codegen --version '~0.3.1'
```

The published crate ships its generated code, so downstream builds
never run the binary. It is needed to build from a git checkout, or
after changing a lexicon. If `proto-blue-codegen` later exposes a
library API, calling it in-process is a contained change to one
function.

### Shipped output

The generated code is not tracked in git. A release exports it to
`generated/`, which the package includes:

- `generated/codegen-output/` is the generator's output tree.
- `generated/stamp.json` records two digests: `inputs_sha256` over the
  staged codegen input, and `output_sha256` over the output.

Both digests use the codegen-hash scheme below, over `.json` and
`.rs` files respectively.

The build picks its source like this:

1. With `KRYPHOCRON_EXPORT_GENERATED=1`, it runs codegen and rewrites
   `generated/` from the result. A release runs this.
2. Otherwise, if `generated/stamp.json` exists and its
   `inputs_sha256` equals the digest of the current staged input, it
   copies the shipped output. The copy must hash to `output_sha256`,
   or the build fails with `ShippedCodegenModified`.
3. Otherwise it runs codegen. In a checkout, editing a lexicon makes
   the shipped output stale, and the build regenerates.

`KRYPHOCRON_REQUIRE_SHIPPED=1` turns step 3 into a failure
(`ShippedCodegenUnusable`). A release sets it for `cargo publish`, so
the packaged crate is proven to build without the binary.

The input digest decides between steps 2 and 3, so a shipped tree
is used only for the exact lexicons it was generated from. Everything
after codegen, from the consistency check onward, runs the same way
on either path.

The proto-blue dependencies are pinned to `~0.3.1` (patch updates
only). The registry and the consistency check depend on the
generator's output layout, with one module per NSID at a path derived
from the NSID. A minor release of the generator has to be
re-evaluated before it is adopted. The pin forces that step; Cargo
does not.

### Procedures get no codegen

For a procedure lexicon, `proto-blue-codegen` generates an XRPC
client, which needs `proto-blue-xrpc` and with it an HTTP stack.
kryphocron uses this crate as a build dependency, and no Rust
consumer needs a generated client: a host implements these endpoints
itself. Procedures therefore ship as JSON only. They are part of the
manifest and the consistency check, and they load through
`lexicons()`.

## Three-way consistency

The build compares three NSID sets:

1. the lexicon files under `lexicons/`;
2. the manifest entries;
3. the modules in the codegen output. The NSID comes from each
   module's path.

The lexicon set must equal the manifest set. The codegen set must
equal the set of lexicons handed to codegen, which is every lexicon
except the procedures. A mismatch in any direction fails the build,
and the message lists each NSID under the difference it falls in:

```
NSID set mismatch (three-way consistency)

Lexicons present but missing from manifest:
  tools.kryphocron.feed.quotePrivate

Resolution: update kryphocron-manifest.json to match the
lexicons/ directory, then regenerate.
```

The check compares sets only. It does not check that a lexicon's
schema matches its tier. A record classified `private` with a public
shape passes it. The private-tier audience rule closes the most
important form of that gap; anything else is left to review.

The NSID sets are computed by the build script itself, not collected
at runtime through linker tricks such as `inventory` or `linkme`.
Such tricks do not work on WASM, and dead-code elimination can drop
their registrations silently. The trade-off is that a bug in the
build script that reads NSIDs from the codegen output wrongly could
agree with itself. The script is short, and the version pin limits
how far the output layout can drift.

## Generated artifacts

All three are written to `OUT_DIR` and pulled in with `include!`:

- **`codegen-entry.rs`** mounts the codegen output at `crate::tools`
  with a `#[path]` module, so the generated
  `crate::tools::kryphocron::…` paths resolve.
- **`registry.rs`** defines `KRYPHOCRON_CODEGEN_HASH`,
  `KRYPHOCRON_LEXICON_REGISTRY` (one entry per record NSID, sorted)
  and `impl Tier { pub fn from_nsid }`. `from_nsid` is a `match`
  with one arm per registry entry, so adding a lexicon adds an arm.
  Procedures are not in the registry.
- **`lexicon_jsons.rs`** pairs each NSID, sorted, with the verbatim
  JSON. On first call, `lexicons()` builds a `Lexicons` collection
  from it and caches the result in a `OnceLock`. Malformed embedded
  JSON panics, because that would mean the crate itself is broken.

## The codegen hash

`KRYPHOCRON_CODEGEN_HASH` publishes a digest of the generated code,
so two builds can be compared. Relative paths use `/` on every
platform, so the digest does not depend on the build host.

The shipped output is checked against the same digest: its
`output_sha256` must equal the hash of the files copied into
`OUT_DIR`, so an edit to the shipped code fails the build. The export
writes the stamp, so no hand-maintained hash file goes stale. Output
generated during the build is not checked against anything; it was
just produced from the lexicons. To extend a generated type, add
trait impls in a separate module; never edit the generated source.

## Failure modes

| Error | Cause |
| --- | --- |
| `CodegenBinaryMissing` | Codegen has to run (no matching shipped output) and `proto-blue-codegen` is not on `PATH`. |
| `ShippedCodegenModified` | The shipped output does not hash to the `output_sha256` in its stamp. |
| `ShippedCodegenUnusable` | `KRYPHOCRON_REQUIRE_SHIPPED=1` is set and the shipped output is missing or was generated from other lexicons. |
| `CodegenFailed` | The generator exited non-zero. |
| `LexiconParse`, `DuplicateLexicon` | A lexicon file does not parse, or two share an NSID. |
| `ManifestSchemaVersion`, `LockfileSchemaVersion` | An unrecognized `manifest_version` or `lock_version`. Only `1.0.0` is accepted, and the build never guesses at another schema. |
| `NsidSetMismatch` | The three-way check failed. |
| `KindMismatch`, `RecordMissingTier`, `ProcedureCarriesTierFields` | A manifest `kind` disagrees with the lexicon, a record has no tier, or a procedure has tier fields. |
| `TierImmutableViolated` | A record's tier changed against the lockfile. |
| `DeprecationMonotonicityViolated`, `SuccessorMonotonicityViolated` | A locked `deprecated_in` or `successor` value changed or was cleared. |
| `StaleLockfile` | The committed lockfile differs from the one regenerated from the manifest. |
| `PrivateLexiconMissingAudienceRef` | A non-exempt private record has no `audienceList` AT-URI field. |
| `MissingExemptionReason`, `AudienceMechanismMustBeExempt` | An exemption without a reason, or `policy.audience` not marked exempt. |
| `UnknownTier` | A tier other than `public` or `private`. |

The tests in `tests/lexicon_invariants.rs` pin the resulting state:
the registry contents, `from_nsid`, the audience rule, and the
procedures staying out of the registry. They do not drive the failure
paths, because doing so needs a deliberately broken manifest
committed to the tree. Those paths are checked by breaking a scratch
copy of the repository and building it.
